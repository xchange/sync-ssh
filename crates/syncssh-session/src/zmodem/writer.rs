//! A dedicated transport writer keeps OS-level PTY writes off both GPUI and the
//! protocol worker. Requests are bounded and carry an epoch so cancellation can
//! discard stale data before it reaches the shell.
use super::{Shared, ZmodemHandle, ABORT, CHUNK, TICK};
use flume::{Receiver, Sender};
use std::{
    io::{self, Write},
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tokio::sync::OwnedSemaphorePermit;
use zeroize::Zeroizing;

pub(super) enum WriteKind {
    Protocol(Sender<io::Result<()>>),
    // Keep the full reservation until the bytes have been written or discarded.
    Input { _permit: OwnedSemaphorePermit },
}

pub(super) struct WriteRequest {
    pub epoch: u64,
    pub bytes: Zeroizing<Vec<u8>>,
    pub kind: WriteKind,
}

pub(super) struct AbortRequest {
    pub done: Sender<io::Result<()>>,
}

pub(super) struct GateWriter(pub Arc<Shared>);

impl Write for GateWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Snapshot before checking ownership. If a transfer starts between the
        // two loads, the old epoch prevents this input from being replayed later.
        let epoch = self.0.epoch.load(Ordering::Acquire);
        if self.0.closed.load(Ordering::Acquire) || self.0.write_failed.load(Ordering::Acquire) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if self.0.active.load(Ordering::Acquire) != 0 {
            // Never queue keystrokes, mouse reports or VT replies to replay into
            // the shell after the transfer. The GUI separately disables input.
            return Err(io::ErrorKind::WouldBlock.into());
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        // A single clipboard commit (including both bracket markers) is one
        // queue item. Never let Write::write_all enqueue only its prefix.
        if bytes.len() > ZmodemHandle::MAX_INPUT_BYTES {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let permit = self
            .0
            .input_budget
            .clone()
            .try_acquire_many_owned(bytes.len() as u32)
            .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
        self.0
            .writes
            .try_send(WriteRequest {
                epoch,
                bytes: Zeroizing::new(bytes.to_vec()),
                kind: WriteKind::Input { _permit: permit },
            })
            .map_err(|error| match error {
                flume::TrySendError::Full(_) => io::Error::from(io::ErrorKind::WouldBlock),
                flume::TrySendError::Disconnected(_) => io::Error::from(io::ErrorKind::BrokenPipe),
            })?;
        // Closing can race the reservation. A request admitted after the
        // worker's final drain has no completion notification of its own.
        if self.0.write_failed.load(Ordering::Acquire) {
            self.0
                .input_status
                .send_modify(|s| s.failures = s.failures.saturating_add(1));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // Like SSH's ChannelWriter, foreground success means accepted by a
        // bounded queue. The worker actually flushes every packet. Protocol
        // writes additionally await an acknowledgment of write AND flush.
        if self.0.closed.load(Ordering::Acquire) || self.0.write_failed.load(Ordering::Acquire) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
}

fn request_valid(shared: &Shared, request: &WriteRequest) -> bool {
    if shared.closed.load(Ordering::Acquire) {
        return false;
    }
    if matches!(request.kind, WriteKind::Protocol(_)) {
        shared.active.load(Ordering::Acquire) == request.epoch
            && shared.cancelled.load(Ordering::Acquire) != request.epoch
    } else {
        shared.active.load(Ordering::Acquire) == 0
            && shared.epoch.load(Ordering::Acquire) == request.epoch
    }
}

pub(super) fn run(
    mut writer: Box<dyn Write + Send>,
    shared: Arc<Shared>,
    writes: Receiver<WriteRequest>,
    aborts: Receiver<AbortRequest>,
) {
    let mut discarded = false;
    while !shared.closed.load(Ordering::Acquire) {
        if let Ok(abort) = aborts.try_recv() {
            if !send_abort(&mut *writer, &shared, abort) {
                break;
            }
            continue;
        }
        let request = match writes.recv_timeout(TICK) {
            Ok(request) => request,
            Err(flume::RecvTimeoutError::Timeout) => continue,
            Err(flume::RecvTimeoutError::Disconnected) => break,
        };
        // An abort arriving while recv was waiting still precedes queued data.
        if let Ok(abort) = aborts.try_recv() {
            if !send_abort(&mut *writer, &shared, abort) {
                discarded = matches!(request.kind, WriteKind::Input { .. });
                break;
            }
        }
        let total = request.bytes.len();
        let report = matches!(request.kind, WriteKind::Input { .. }) && total > CHUNK;
        let result = write_packet(
            &mut *writer,
            &request.bytes,
            || request_valid(&shared, &request),
            |offset| {
                if report {
                    shared
                        .input_status
                        .send_modify(|s| s.progress = Some((offset, total)));
                }
            },
        );
        let mut fatal = fatal_write(&result);
        match request.kind {
            WriteKind::Protocol(done) => {
                let _ = done.send(result);
            }
            WriteKind::Input { .. } => {
                // An interrupted epoch may resume after ZMODEM. A stalled or
                // broken transport must not receive later commands out of order.
                fatal |= result
                    .as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::TimedOut);
                if report || result.is_err() {
                    shared.input_status.send_modify(|status| {
                        status.progress = None;
                        if result.is_err() {
                            status.failures = status.failures.saturating_add(1);
                        }
                    });
                }
            }
        }
        if fatal {
            shared.write_failed.store(true, Ordering::Release);
            break;
        }
    }
    // Flume retains queued items while a sender exists, even after the last
    // receiver exits. Discard unsent input promptly and surface its uncertainty.
    shared.write_failed.store(true, Ordering::Release);
    while let Ok(request) = writes.try_recv() {
        discarded |= matches!(request.kind, WriteKind::Input { .. });
    }
    if discarded {
        shared
            .input_status
            .send_modify(|s| s.failures = s.failures.saturating_add(1));
    }
}

fn send_abort(writer: &mut dyn Write, shared: &Shared, abort: AbortRequest) -> bool {
    let result = write_packet(
        writer,
        ABORT,
        || !shared.closed.load(Ordering::Acquire),
        |_| {},
    );
    let fatal = fatal_write(&result);
    let _ = abort.done.send(result);
    if fatal {
        shared.write_failed.store(true, Ordering::Release);
    }
    !fatal
}

fn fatal_write(result: &io::Result<()>) -> bool {
    result.as_ref().is_err_and(|error| {
        !matches!(
            error.kind(),
            io::ErrorKind::Interrupted | io::ErrorKind::TimedOut
        )
    })
}

fn write_packet(
    writer: &mut dyn Write,
    bytes: &[u8],
    valid: impl Fn() -> bool,
    mut progress: impl FnMut(usize),
) -> io::Result<()> {
    const STALL_TIMEOUT: Duration = Duration::from_secs(20);
    let mut deadline = Instant::now() + STALL_TIMEOUT;
    let mut offset = 0;
    progress(offset);
    loop {
        if !valid() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let result = if offset < bytes.len() {
            writer
                .write(&bytes[offset..(offset + CHUNK).min(bytes.len())])
                .and_then(|n| {
                    if n == 0 {
                        return Err(io::ErrorKind::WriteZero.into());
                    }
                    let previous = offset;
                    offset += n;
                    deadline = Instant::now() + STALL_TIMEOUT;
                    if offset / CHUNK != previous / CHUNK {
                        progress(offset);
                    }
                    Ok(false)
                })
        } else {
            writer.flush().map(|()| true)
        };
        match result {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zmodem::{InputStatus, Wire};
    use std::sync::{
        atomic::{AtomicBool, AtomicU64},
        Mutex,
    };

    struct BlockedWriter {
        entered: Sender<()>,
        release: Receiver<()>,
        captured: Arc<Mutex<Vec<u8>>>,
        first: bool,
    }

    impl Write for BlockedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.first {
                self.first = false;
                self.entered.send(()).unwrap();
                self.release.recv().unwrap();
                // Simulate an OS write that made only partial progress when it
                // eventually returned. Its remainder must not be replayed.
                self.captured.lock().unwrap().push(bytes[0]);
                return Ok(1);
            }
            self.captured.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn channels(capacity: usize) -> (Arc<Shared>, Receiver<WriteRequest>, Receiver<AbortRequest>) {
        let (writes, write_rx) = flume::bounded(capacity);
        let (aborts, abort_rx) = flume::bounded(1);
        let shared = Arc::new(Shared {
            writes,
            input_budget: Arc::new(tokio::sync::Semaphore::new(ZmodemHandle::MAX_INPUT_BYTES)),
            input_status: tokio::sync::watch::channel(InputStatus::default()).0,
            aborts,
            active: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            write_failed: AtomicBool::new(false),
        });
        (shared, write_rx, abort_rx)
    }

    #[test]
    fn whole_paste_reserved_before_sending_and_queue_pressure_leaks_no_prefix() {
        let (shared, writes, aborts) = channels(1);
        let mut gate = GateWriter(shared.clone());
        let (entered, started) = flume::bounded(1);
        let (release, unblock) = flume::bounded(1);
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer = BlockedWriter {
            entered,
            release: unblock,
            captured: captured.clone(),
            first: true,
        };
        let actor_shared = shared.clone();
        let actor = std::thread::spawn(move || run(Box::new(writer), actor_shared, writes, aborts));
        let paste = format!("\x1b[200~{}\x1b[201~", "a".repeat(256 * 1024));
        gate.write_all(paste.as_bytes()).unwrap();
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            shared.input_status.borrow().progress,
            Some((0, paste.len()))
        );
        let budget = ZmodemHandle::MAX_INPUT_BYTES;
        assert_eq!(
            shared.input_budget.available_permits(),
            budget - paste.len()
        );
        assert_eq!(
            gate.write_all(&vec![b'x'; budget + 1]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            gate.write_all(&vec![b'x'; budget - paste.len() + 1])
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        gate.write_all("中文".as_bytes()).unwrap();
        assert_eq!(
            gate.write_all(paste.as_bytes()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            shared.input_budget.available_permits(),
            budget - paste.len() - "中文".len()
        );
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while shared.input_budget.available_permits() != budget && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        shared.closed.store(true, Ordering::Release);
        actor.join().unwrap();
        assert_eq!(shared.input_budget.available_permits(), budget);
        assert_eq!(*shared.input_status.borrow(), InputStatus::default());
        assert_eq!(*captured.lock().unwrap(), format!("{paste}中文").as_bytes());
    }

    #[test]
    fn stalled_input_reports_uncertain_delivery_and_discards_following_keys() {
        struct StalledWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for StalledWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert!(bytes.len() <= CHUNK);
                let mut written = self.0.lock().unwrap();
                if !written.is_empty() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                written.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (shared, writes, aborts) = channels(2);
        let mut gate = GateWriter(shared.clone());
        let status = shared.input_status.subscribe();
        gate.write_all(&vec![b'x'; CHUNK * 2]).unwrap();
        gate.write_all(b"following keys").unwrap();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        run(
            Box::new(StalledWriter(bytes.clone())),
            shared.clone(),
            writes,
            aborts,
        );
        assert!(status.has_changed().unwrap());
        assert!(status.borrow().failures > 0);
        assert!(status.borrow().progress.is_none());
        assert_eq!(*bytes.lock().unwrap(), vec![b'x'; CHUNK]);
        assert_eq!(
            shared.input_budget.available_permits(),
            ZmodemHandle::MAX_INPUT_BYTES
        );
        assert_eq!(
            gate.write_all(b"new").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn blocked_os_write_does_not_block_cancel_and_abort_precedes_fresh_input() {
        let (shared, write_rx, abort_rx) = channels(4);
        shared.active.store(1, Ordering::Release);
        shared.epoch.store(1, Ordering::Release);
        let (entered, started) = flume::bounded(1);
        let (release, unblock) = flume::bounded(1);
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer = BlockedWriter {
            entered,
            release: unblock,
            captured: captured.clone(),
            first: true,
        };
        let actor_shared = shared.clone();
        let actor =
            std::thread::spawn(move || run(Box::new(writer), actor_shared, write_rx, abort_rx));
        let protocol_shared = shared.clone();
        let (done, completed) = flume::bounded(1);
        std::thread::spawn(move || {
            let (_raw_tx, raw) = flume::bounded(1);
            let (events, _event_rx) = flume::bounded(1);
            let wire = Wire {
                shared: &protocol_shared,
                raw: &raw,
                events: &events,
                id: 1,
                pending: Vec::new(),
                offset: 0,
                can_streak: 0,
                peer_cancelled: false,
            };
            done.send(wire.write(b"first packet remainder")).unwrap();
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        shared
            .writes
            .send(WriteRequest {
                epoch: 1,
                bytes: Zeroizing::new(b"obsolete queued data".to_vec()),
                kind: WriteKind::Protocol(flume::bounded(1).0),
            })
            .unwrap();
        shared.cancelled.store(1, Ordering::Release);
        assert!(completed
            .recv_timeout(Duration::from_millis(500))
            .unwrap()
            .is_err());
        let (abort_done, abort_ack) = flume::bounded(1);
        shared
            .aborts
            .send(AbortRequest { done: abort_done })
            .unwrap();
        shared.active.store(0, Ordering::Release);
        let before = Instant::now();
        GateWriter(shared.clone())
            .write_all(b"fresh input")
            .unwrap();
        assert!(before.elapsed() < Duration::from_millis(100));
        release.send(()).unwrap();
        abort_ack
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !captured.lock().unwrap().ends_with(b"fresh input") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            *captured.lock().unwrap(),
            [b"f".as_slice(), ABORT, b"fresh input"].concat()
        );
        shared.closed.store(true, Ordering::Release);
        actor.join().unwrap();
    }
}
