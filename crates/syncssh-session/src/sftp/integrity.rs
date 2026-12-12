//! File contents and source metadata are checked on the same open handles
//! before publication. A second, independent read catches in-place changes
//! even when the server reports only a whole-second mtime.
use super::*;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferStage {
    VerifyPrefix,
    RebuildPrefix,
    Transfer,
    Continue,
    VerifySource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferProgress {
    /// Logical position in the destination, including a retained prefix.
    pub transferred: u64,
    pub total: Option<u64>,
    pub stage: TransferStage,
    pub stage_bytes: u64,
    pub stage_total: Option<u64>,
    /// SFTP file payload in both directions for this attempt, excluding framing.
    pub payload_bytes: u64,
}

pub(super) struct Meter {
    callback: Mutex<Progress>,
    value: TransferProgress,
    digest: Sha256,
}

impl Meter {
    pub(super) fn new(callback: Progress, total: Option<u64>) -> Self {
        Self {
            callback: Mutex::new(callback),
            value: TransferProgress {
                transferred: 0,
                total,
                stage: TransferStage::Transfer,
                stage_bytes: 0,
                stage_total: total,
                payload_bytes: 0,
            },
            digest: Sha256::new(),
        }
    }

    fn notify(&self) {
        if let Ok(callback) = self.callback.lock() {
            callback(self.value);
        }
    }

    pub(super) fn begin(&mut self, stage: TransferStage, prefix: u64) {
        self.value.stage = stage;
        self.value.stage_bytes = 0;
        self.value.transferred = prefix;
        self.value.stage_total = match stage {
            TransferStage::VerifyPrefix | TransferStage::RebuildPrefix => Some(prefix),
            TransferStage::Continue => self.value.total.map(|n| n.saturating_sub(prefix)),
            TransferStage::Transfer => self.value.total,
            TransferStage::VerifySource => Some(prefix),
        };
        self.notify();
    }

    pub(super) fn start_transfer(&mut self, prefix: u64) {
        let stage = if prefix > 0 {
            TransferStage::Continue
        } else {
            TransferStage::Transfer
        };
        self.begin(stage, prefix);
    }

    /// Count each payload once. A verified download prefix participates in the
    /// file digest. For uploads the rebuilt bytes, not the old prefix, count.
    pub(super) fn record(&mut self, bytes: &[u8], in_digest: bool) {
        if in_digest {
            self.digest.update(bytes);
        }
        let len = bytes.len() as u64;
        if matches!(
            self.value.stage,
            TransferStage::Transfer | TransferStage::Continue
        ) {
            self.value.transferred += len;
        }
        self.value.stage_bytes += len;
        self.value.payload_bytes += len;
        self.notify();
    }

    pub(super) async fn verify_local(
        &mut self,
        source: &mut tokio::fs::File,
        path: &Path,
        original: &std::fs::Metadata,
        control: &Control<'_>,
    ) -> Result<(), SftpError> {
        use tokio::io::AsyncSeekExt;
        let size = original.len();
        self.begin(TransferStage::VerifySource, size);
        control
            .run(async {
                source
                    .seek(std::io::SeekFrom::Start(0))
                    .await
                    .map_err(local_error)
            })
            .await?;
        let mut hash = Sha256::new();
        let mut buf = vec![0; CHUNK];
        while self.value.stage_bytes < size {
            let length = (size - self.value.stage_bytes).min(CHUNK as u64) as usize;
            let n = control
                .run(async { source.read(&mut buf[..length]).await.map_err(local_error) })
                .await?;
            if n == 0 {
                return Err(SftpError::FileChanged);
            }
            hash.update(&buf[..n]);
            self.value.stage_bytes += n as u64;
            self.notify();
        }
        if self.digest.finalize_reset() != hash.finalize() {
            return Err(SftpError::FileChanged);
        }
        let current = control
            .run(async { source.metadata().await.map_err(local_error) })
            .await?;
        if current.len() != size || current.modified().ok() != original.modified().ok() {
            return Err(SftpError::FileChanged);
        }
        let path = path.to_owned();
        control
            .run(async {
                let file = source
                    .try_clone()
                    .await
                    .map_err(local_error)?
                    .into_std()
                    .await;
                tokio::task::spawn_blocking(move || {
                    let meta = std::fs::symlink_metadata(&path).map_err(local_error)?;
                    let opened = same_file::Handle::from_file(file).map_err(local_error)?;
                    let named = same_file::Handle::from_path(&path).map_err(local_error)?;
                    if !meta.is_file() || opened != named {
                        return Err(SftpError::FileChanged);
                    }
                    Ok(())
                })
                .await
                .map_err(|_| SftpError::LocalIo)?
            })
            .await
    }

    pub(super) async fn verify_remote(
        &mut self,
        session: &RawSftpSession,
        handle: &str,
        path: &str,
        original: &FileAttributes,
        control: &Control<'_>,
    ) -> Result<(), SftpError> {
        let size = self.value.transferred;
        self.begin(TransferStage::VerifySource, size);
        let mut hash = Sha256::new();
        loop {
            let offset = self.value.stage_bytes;
            let bytes = control
                .run(async {
                    match session.read(handle, offset, CHUNK as u32).await {
                        Err(ProtocolError::Status(s)) if s.status_code == StatusCode::Eof => {
                            Ok(None)
                        }
                        Err(error) => Err(protocol_error(error)),
                        Ok(data) if data.data.is_empty() || data.data.len() > CHUNK => {
                            Err(SftpError::Protocol)
                        }
                        Ok(data) => Ok(Some(data.data)),
                    }
                })
                .await?;
            let Some(bytes) = bytes else { break };
            if bytes.len() as u64 > size - offset {
                return Err(SftpError::FileChanged);
            }
            hash.update(&bytes);
            self.record(&bytes, false);
        }
        if self.value.stage_bytes != size || self.digest.finalize_reset() != hash.finalize() {
            return Err(SftpError::FileChanged);
        }
        let current = control
            .run(async { session.fstat(handle).await.map_err(protocol_error) })
            .await?
            .attrs;
        let named = control
            .run(async { session.lstat(path).await.map_err(protocol_error) })
            .await?
            .attrs;
        for attrs in [current, named] {
            if kind(&attrs) != RemoteEntryKind::File
                || attrs.size.is_some_and(|n| n != size)
                || attrs
                    .mtime
                    .zip(original.mtime)
                    .is_some_and(|(now, then)| now != then)
            {
                return Err(SftpError::FileChanged);
            }
        }
        Ok(())
    }
}
