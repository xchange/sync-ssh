//! File management and bounded transfer queues on the authenticated SSH connection.
use gpui::{prelude::*, *};
use gpui_component::{
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    tooltip::Tooltip,
    Disableable, Sizable,
};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use syncssh_session::{
    BatchProgress, BatchReport, RemoteDirectory, RemoteEntry, RemoteEntryKind, ResumeStore,
    SftpError, SftpHandle, SftpOperation, TransferJob, TransferProgress, TransferStage,
};

const PANEL: u32 = 0x101927;
const LINE: u32 = 0x223047;
const MUTED: u32 = 0x8291aa;
const MINT: u32 = 0x6ce5c3;
#[derive(Clone)]
enum Form {
    Directory,
    Rename(RemoteEntry),
    Permissions(RemoteEntry),
    Delete(Vec<RemoteEntry>),
}
enum WorkerEvent {
    Progress(BatchProgress),
    Finished {
        results: OperationResults,
        retryable: Vec<TransferJob>,
        refresh: bool,
    },
}
impl WorkerEvent {
    fn finished(report: BatchReport) -> Self {
        let refresh = report.results.iter().any(|item| {
            (matches!(item.job, TransferJob::Upload { .. }) && item.result.is_ok())
                || item.result == Err(SftpError::OutcomeUnknown)
        });
        let retryable = report.retryable_jobs();
        let payload = report
            .results
            .iter()
            .map(|item| item.payload_bytes)
            .fold(0u64, u64::saturating_add);
        // Formatting tens of thousands of paths belongs on the worker.
        let results = OperationResults::new(
            "传输",
            report
                .results
                .into_iter()
                .map(|r| (r.job.description(), r.result)),
            Some(payload),
        );
        Self::Finished {
            results,
            retryable,
            refresh,
        }
    }
}

/// A draft address never authorizes a mutation. A failed refresh also
/// invalidates the old snapshot, even when the address itself is unchanged.
#[derive(Default)]
struct DirectoryState {
    path: Option<String>,
    entries: Vec<RemoteEntry>,
    selected: BTreeSet<usize>,
    valid: bool,
}
impl DirectoryState {
    fn confirmed(&self, draft: &str) -> bool {
        self.valid && self.path.as_deref() == Some(draft)
    }
    fn invalidate(&mut self) {
        self.valid = false;
        self.selected.clear();
    }
    fn apply(&mut self, result: Result<RemoteDirectory, SftpError>) -> Result<String, SftpError> {
        self.invalidate();
        let RemoteDirectory { path, entries } = result?;
        self.path = Some(path.clone());
        self.entries = entries;
        self.valid = true;
        Ok(path)
    }
}

#[derive(Default)]
struct OperationResults {
    summary: String,
    lines: Vec<(String, bool)>,
}
impl OperationResults {
    fn new(
        kind: &str,
        results: impl IntoIterator<Item = (String, Result<(), SftpError>)>,
        payload: Option<u64>,
    ) -> Self {
        let mut failures = Vec::new();
        let mut completed = Vec::new();
        let mut unknown = 0;
        for (name, result) in results {
            match result {
                Ok(()) => completed.push((name, true)),
                Err(error) => {
                    unknown += usize::from(error == SftpError::OutcomeUnknown);
                    failures.push((format!("{error} · {name}"), false));
                }
            }
        }
        let mut summary = format!(
            "{kind} · 成功 {} · 未完成 {}",
            completed.len(),
            failures.len() - unknown
        );
        if unknown > 0 {
            summary.push_str(&format!(" · 待核对 {unknown}"));
        }
        if let Some(bytes) = payload {
            summary.push_str(&format!(" · 收发数据 {}", format_bytes(bytes)));
        }
        failures.extend(completed);
        Self {
            summary,
            lines: failures,
        }
    }
}

pub struct SftpPane {
    handle: SftpHandle,
    endpoint: String,
    focus: FocusHandle,
    directory_input: Entity<InputState>,
    local_input: Entity<InputState>,
    remote_name: Entity<InputState>,
    form_input: Entity<InputState>,
    _directory_events: Subscription,
    _form_events: Subscription,
    directory: DirectoryState,
    list_scroll: UniformListScrollHandle,
    result_scroll: UniformListScrollHandle,
    upload_open: bool,
    upload_paths: Vec<PathBuf>,
    form: Option<Form>,
    listing: bool,
    transferring: bool,
    managing: bool,
    choosing_path: bool,
    generation: u64,
    cancellation: Arc<AtomicBool>,
    status: String,
    error: Option<String>,
    progress: String,
    results: OperationResults,
    failed: Vec<TransferJob>,
    retry_directory: Option<String>,
    checkpoints: ResumeStore,
    retain_partial: bool,
    refresh_after_batch: bool,
}
impl SftpPane {
    pub fn new(
        handle: SftpHandle,
        endpoint: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let directory_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("远端目录");
            s.set_value(".", window, cx);
            s
        });
        let local_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("本地文件或目录绝对路径"));
        let remote_name =
            cx.new(|cx| InputState::new(window, cx).placeholder("单项上传可改名；留空保留名称"));
        let form_input = cx.new(|cx| InputState::new(window, cx));
        let events = cx.subscribe_in(
            &directory_input,
            window,
            |this, _, event: &InputEvent, w, cx| match event {
                InputEvent::PressEnter { .. } => this.go_to_input(w, cx),
                InputEvent::Change => {
                    this.directory.selected.clear();
                    this.form = None;
                    cx.notify();
                }
                _ => {}
            },
        );
        let form_events =
            cx.subscribe_in(&form_input, window, |this, _, event: &InputEvent, w, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && !matches!(this.form, Some(Form::Delete(_)))
                {
                    this.submit_form(w, cx);
                }
            });
        Self {
            handle,
            endpoint,
            focus: cx.focus_handle(),
            directory_input,
            local_input,
            remote_name,
            form_input,
            _directory_events: events,
            _form_events: form_events,
            directory: DirectoryState::default(),
            list_scroll: UniformListScrollHandle::new(),
            result_scroll: UniformListScrollHandle::new(),
            upload_open: false,
            upload_paths: vec![],
            form: None,
            listing: false,
            transferring: false,
            managing: false,
            choosing_path: false,
            generation: 0,
            cancellation: Arc::new(AtomicBool::new(false)),
            status: "正在打开 SFTP…".into(),
            error: None,
            progress: String::new(),
            results: OperationResults::default(),
            failed: vec![],
            retry_directory: None,
            checkpoints: ResumeStore::default(),
            retain_partial: false,
            refresh_after_batch: false,
        }
    }
    pub fn has_active_transfer(&self) -> bool {
        self.transferring
    }
    fn confirmed(&self, cx: &App) -> bool {
        self.directory
            .confirmed(self.directory_input.read(cx).value().as_ref())
    }
    fn ready_for_files(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.ready(cx) {
            return false;
        }
        if !self.confirmed(cx) {
            self.error = Some("请先按回车或点击前往，确认远端目录。".into());
            cx.notify();
            return false;
        }
        true
    }
    /// Reconnecting preserves pending/failed jobs and user paths in this pane.
    pub fn rebind_handle(
        &mut self,
        handle: SftpHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancellation.store(true, Ordering::Release);
        self.handle = handle;
        self.directory.invalidate();
        self.listing = false;
        self.choosing_path = false;
        if self.transferring {
            // Let the old worker settle and deliver its final failed-job list.
            // Its checkpoint remains shared; no new transfer starts automatically.
            self.refresh_after_batch = true;
            self.status = "连接已恢复，正在收尾旧队列；可随后手动重试".into();
            cx.notify();
        } else {
            self.generation = self.generation.wrapping_add(1);
            self.refresh(window, cx);
        }
    }
    pub fn refresh(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.load_directory(
            self.directory.path.clone().unwrap_or_else(|| ".".into()),
            w,
            cx,
        );
    }
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        self.cancellation.store(true, Ordering::Release);
        self.status = if self.listing {
            "正在取消目录读取…"
        } else if self.managing {
            "正在停止后续操作；已提交的请求等待服务器确认"
        } else if self.retain_partial {
            "正在暂停，将在重试前核对断点内容"
        } else {
            "正在取消，已完成项目会保留"
        }
        .into();
        cx.notify();
    }
    fn busy(&self) -> bool {
        self.listing || self.transferring || self.choosing_path
    }
    fn ready(&mut self, cx: &mut Context<Self>) -> bool {
        if self.busy() {
            return false;
        }
        if self.handle.is_closed() {
            self.error = Some("SSH 连接已关闭，请重新连接。".into());
            cx.notify();
            return false;
        }
        true
    }
    fn begin(&mut self) -> (u64, Arc<AtomicBool>) {
        self.generation = self.generation.wrapping_add(1);
        self.cancellation = Arc::new(AtomicBool::new(false));
        self.error = None;
        (self.generation, self.cancellation.clone())
    }
    fn go_to_input(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let path = self.directory_input.read(cx).value().to_string();
        self.load_directory(path, w, cx);
    }
    fn load_directory(&mut self, path: String, w: &mut Window, cx: &mut Context<Self>) {
        if !self.ready(cx) {
            return;
        }
        let (generation, cancel) = self.begin();
        self.listing = true;
        self.directory.invalidate();
        self.upload_open = false;
        self.form = None;
        self.status = "正在读取目录…".into();
        let handle = self.handle.clone();
        let (tx, rx) = flume::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send(handle.list_with_cancel(path, cancel));
        });
        cx.spawn_in(w, async move |this, cx| {
            if let Ok(result) = rx.recv_async().await {
                let _ = this.update_in(cx, |this, w, cx| {
                    if this.generation != generation {
                        return;
                    }
                    this.listing = false;
                    match this.directory.apply(result) {
                        Ok(path) => {
                            this.directory_input
                                .update(cx, |s, cx| s.set_value(path, w, cx));
                            this.list_scroll
                                .scroll_to_item_strict(0, ScrollStrategy::Top);
                            this.status =
                                format!("{} 项 · 勾选文件或进入目录", this.directory.entries.len());
                        }
                        Err(e) => {
                            this.error = Some(format!("{e}。请重新前往或刷新后再操作。"));
                            this.status = "目录未更新".into();
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }
    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.ready_for_files(cx) {
            return;
        }
        if !self.directory.selected.remove(&index) {
            self.directory.selected.insert(index);
        }
        self.form = None;
        self.status = format!("已选择 {} 项", self.directory.selected.len());
        cx.notify();
    }
    fn chosen(&self) -> Vec<RemoteEntry> {
        self.directory
            .selected
            .iter()
            .filter_map(|i| self.directory.entries.get(*i).cloned())
            .collect()
    }
    fn choose_upload(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.ready_for_files(cx) {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.choosing_path = true;
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: Some("选择文件或目录，可多选".into()),
        });
        cx.spawn_in(w, async move |this, cx| {
            let result = prompt.await;
            let _ = this.update_in(cx, |this, w, cx| {
                if this.generation != generation || !this.choosing_path {
                    return;
                }
                this.choosing_path = false;
                match result {
                    Ok(Ok(Some(paths))) => {
                        this.upload_paths = paths;
                        let text = if this.upload_paths.len() == 1 {
                            this.upload_paths[0].display().to_string()
                        } else {
                            format!("已选择 {} 项", this.upload_paths.len())
                        };
                        this.local_input
                            .update(cx, |s, cx| s.set_value(text, w, cx));
                    }
                    Ok(Err(e)) => this.error = Some(e.to_string()),
                    Err(e) => this.error = Some(e.to_string()),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn upload(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.ready_for_files(cx) {
            return;
        }
        let Some(dir) = self.directory.path.clone() else {
            return;
        };
        let input = self.local_input.read(cx).value().to_string();
        let paths = if self.upload_paths.len() > 1
            && input == format!("已选择 {} 项", self.upload_paths.len())
        {
            self.upload_paths.clone()
        } else {
            vec![PathBuf::from(input)]
        };
        let name = self.remote_name.read(cx).value().to_string();
        let mut jobs = Vec::new();
        for path in &paths {
            let source_name = path.file_name().and_then(|s| s.to_str());
            let target = if paths.len() == 1 && !name.is_empty() {
                Some(name.as_str())
            } else {
                source_name
            };
            let Some(remote) = target.and_then(|n| remote_child(&dir, n)) else {
                self.error = Some("请输入安全文件名。".into());
                cx.notify();
                return;
            };
            if !path.is_absolute() {
                self.error = Some("本地路径必须是绝对路径。".into());
                cx.notify();
                return;
            }
            jobs.push(TransferJob::Upload {
                local: path.clone(),
                remote,
            });
        }
        self.start_batch(jobs, w, cx);
    }
    fn choose_download(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.ready_for_files(cx) {
            return;
        }
        let entries = self.chosen();
        if entries.is_empty() {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.choosing_path = true;
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择下载目标目录".into()),
        });
        cx.spawn_in(w, async move |this, cx| {
            let result = prompt.await;
            let _ = this.update_in(cx, |this, w, cx| {
                if this.generation != generation || !this.choosing_path {
                    return;
                }
                this.choosing_path = false;
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(base) = paths.into_iter().next() {
                            this.start_batch(
                                entries
                                    .into_iter()
                                    .map(|e| TransferJob::Download {
                                        remote: e.path,
                                        local: base.join(e.name),
                                    })
                                    .collect(),
                                w,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => this.error = Some(e.to_string()),
                    Err(e) => this.error = Some(e.to_string()),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn start_batch(&mut self, jobs: Vec<TransferJob>, w: &mut Window, cx: &mut Context<Self>) {
        if jobs.is_empty() || !self.ready_for_files(cx) {
            return;
        }
        let (generation, cancel) = self.begin();
        self.transferring = true;
        self.managing = false;
        self.results = OperationResults::default();
        self.upload_open = false;
        self.failed.clear();
        self.retry_directory = self.directory.path.clone();
        self.status = "正在处理传输队列…".into();
        self.form = None;
        let handle = self.handle.clone();
        let (tx, rx) = flume::bounded(16);
        let checkpoints = self.checkpoints.clone();
        let retain_partial = self.retain_partial;
        std::thread::spawn(move || {
            let progress = tx.clone();
            let update = move |p| {
                let _ = progress.try_send(WorkerEvent::Progress(p));
            };
            let report = if retain_partial {
                handle.transfer_batch_resumable(jobs, cancel, checkpoints, update)
            } else {
                handle.transfer_batch(jobs, cancel, update)
            };
            let _ = tx.send(WorkerEvent::finished(report));
        });
        cx.spawn_in(w, async move |this, cx| {
            while let Ok(event) = rx.recv_async().await {
                let done = matches!(event, WorkerEvent::Finished { .. });
                if this
                    .update_in(cx, |this, w, cx| {
                        if this.generation != generation {
                            return;
                        }
                        match event {
                            WorkerEvent::Progress(BatchProgress::Started { index, job }) => {
                                this.status = format!("第 {} 项：{}", index + 1, job.description());
                                this.progress.clear();
                            }
                            WorkerEvent::Progress(BatchProgress::Progress { progress, .. }) => {
                                this.progress = progress_label(progress);
                            }
                            WorkerEvent::Progress(BatchProgress::Finished(_)) => {}
                            WorkerEvent::Finished {
                                results,
                                retryable,
                                refresh,
                            } => {
                                this.transferring = false;
                                let refresh = refresh || this.refresh_after_batch;
                                this.failed = retryable;
                                this.results = results;
                                this.result_scroll
                                    .scroll_to_item_strict(0, ScrollStrategy::Top);
                                this.status = "队列已结束".into();
                                this.progress.clear();
                                this.refresh_after_batch = false;
                                if refresh {
                                    this.refresh(w, cx);
                                }
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                    || done
                {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }
    fn open_form(&mut self, kind: u8, w: &mut Window, cx: &mut Context<Self>) {
        if !self.ready_for_files(cx) {
            return;
        }
        let entries = self.chosen();
        let form = match kind {
            0 => Some(Form::Directory),
            1 if entries.len() == 1 => Some(Form::Rename(entries[0].clone())),
            2 if entries.len() == 1 => Some(Form::Permissions(entries[0].clone())),
            3 if !entries.is_empty() => Some(Form::Delete(entries)),
            _ => None,
        };
        let value = match &form {
            Some(Form::Rename(e)) => e.name.clone(),
            Some(Form::Permissions(e)) => {
                format!("{:04o}", e.permissions.unwrap_or(0o644) & 0o7777)
            }
            _ => String::new(),
        };
        self.form_input
            .update(cx, |s, cx| s.set_value(value, w, cx));
        self.upload_open = false;
        self.form = form;
        if self.form.is_some() && !matches!(self.form, Some(Form::Delete(_))) {
            self.form_input.update(cx, |s, cx| s.focus(w, cx));
        }
        self.error = None;
        cx.notify();
    }
    fn submit_form(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.ready_for_files(cx) {
            return;
        }
        let Some(form) = self.form.clone() else {
            return;
        };
        let Some(dir) = self.directory.path.clone() else {
            return;
        };
        let value = self.form_input.read(cx).value().to_string();
        let mut operations = Vec::new();
        match form {
            Form::Directory => {
                let Some(path) = remote_child(&dir, &value) else {
                    self.error = Some("请输入不含分隔符的目录名。".into());
                    cx.notify();
                    return;
                };
                operations.push(SftpOperation::CreateDirectory { path });
            }
            Form::Rename(entry) => {
                let Some(destination) = remote_child(&dir, &value) else {
                    self.error = Some("请输入安全的新名称。".into());
                    cx.notify();
                    return;
                };
                operations.push(SftpOperation::Rename {
                    source: entry.path,
                    destination,
                });
            }
            Form::Permissions(entry) => {
                let Ok(permissions) = u32::from_str_radix(&value, 8) else {
                    self.error = Some("请输入八进制权限，例如 0644。".into());
                    cx.notify();
                    return;
                };
                if value.len() > 4 || permissions > 0o7777 {
                    self.error = Some("权限范围为 0000–7777。".into());
                    cx.notify();
                    return;
                }
                operations.push(SftpOperation::Chmod {
                    path: entry.path,
                    permissions,
                });
            }
            // Only the explicit confirmation button invokes this branch. Directories must be empty.
            Form::Delete(entries) => {
                for entry in entries {
                    operations.push(if entry.kind == RemoteEntryKind::Directory {
                        SftpOperation::RemoveEmptyDirectory { path: entry.path }
                    } else {
                        SftpOperation::RemoveFile { path: entry.path }
                    });
                }
            }
        }
        let (generation, cancel) = self.begin();
        self.transferring = true;
        self.managing = true;
        self.form = None;
        self.status = "正在执行文件操作…".into();
        let handle = self.handle.clone();
        let (tx, rx) = flume::bounded(1);
        std::thread::spawn(move || {
            let results: Vec<_> = operations
                .into_iter()
                .map(|op| {
                    let name = operation_label(&op);
                    (name, handle.manage(op, cancel.clone()))
                })
                .collect();
            let _ = tx.send(OperationResults::new("文件操作", results, None));
        });
        cx.spawn_in(w, async move |this, cx| {
            if let Ok(results) = rx.recv_async().await {
                let _ = this.update_in(cx, |this, w, cx| {
                    if this.generation != generation {
                        return;
                    }
                    this.transferring = false;
                    this.managing = false;
                    this.refresh_after_batch = false;
                    this.results = results;
                    this.result_scroll
                        .scroll_to_item_strict(0, ScrollStrategy::Top);
                    this.refresh(w, cx);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }
}
impl Drop for SftpPane {
    fn drop(&mut self) {
        self.cancellation.store(true, Ordering::Release);
    }
}
impl Focusable for SftpPane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl SftpPane {
    fn file_row(&self, index: usize, disabled: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let palette = crate::appearance::palette(cx);
        let entry = &self.directory.entries[index];
        let selected = self.directory.selected.contains(&index);
        let is_dir = entry.kind == RemoteEntryKind::Directory;
        let path = entry.path.clone();
        div()
            .h(px(44.))
            .overflow_hidden()
            .id(ElementId::Name(format!("sftp-entry-{index}").into()))
            .tooltip({
                let path = entry.path.clone();
                move |w, cx| Tooltip::new(path.clone()).build(w, cx)
            })
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(palette.color(if selected { 0x21364a } else { PANEL }))
            .child(
                Button::new(ElementId::Name(format!("sftp-select-{index}").into()))
                    .small()
                    .ghost()
                    .label(if selected { "☑" } else { "☐" })
                    .disabled(disabled)
                    .on_click(cx.listener(move |this, _, _, cx| this.select(index, cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        palette
                            .text(
                                entry.name.clone(),
                                if is_dir { MINT } else { 0xd5deee },
                                12.,
                            )
                            .truncate(),
                    )
                    .child(palette.text(
                        match entry.kind {
                            RemoteEntryKind::File => {
                                entry.size.map(format_bytes).unwrap_or_default()
                            }
                            RemoteEntryKind::Directory => "目录".into(),
                            RemoteEntryKind::Symlink => "符号链接（不跟随）".into(),
                            RemoteEntryKind::Other => "特殊文件".into(),
                        },
                        MUTED,
                        10.,
                    )),
            )
            .when(is_dir, |d| {
                d.child(
                    Button::new(ElementId::Name(format!("sftp-enter-{index}").into()))
                        .small()
                        .ghost()
                        .label("进入")
                        .disabled(disabled)
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.load_directory(path.clone(), w, cx)
                        })),
                )
            })
    }
    fn upload_form(&self, disabled: bool, cx: &mut Context<Self>) -> Div {
        let palette = crate::appearance::palette(cx);
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(Input::new(&self.local_input).small().disabled(disabled)),
                    )
                    .child(
                        Button::new("sftp-select-upload")
                            .small()
                            .ghost()
                            .label("多选…")
                            .disabled(disabled)
                            .on_click(cx.listener(|this, _, w, cx| this.choose_upload(w, cx))),
                    ),
            )
            .child(Input::new(&self.remote_name).small().disabled(disabled))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("sftp-upload")
                            .small()
                            .primary()
                            .label("开始上传")
                            .disabled(disabled)
                            .on_click(cx.listener(|this, _, w, cx| this.upload(w, cx))),
                    )
                    .child(palette.text("文件不覆盖 · 链接不跟随", MUTED, 11.)),
            )
    }
    fn form_view(&self, disabled: bool, cx: &mut Context<Self>) -> Div {
        let palette = crate::appearance::palette(cx);
        let mut form = div().flex().flex_col().gap_2();
        if let Some(action) = &self.form {
            let (title, delete) = match action {
                Form::Directory => ("新建目录".into(), false),
                Form::Rename(e) => (format!("重命名 {}", e.path), false),
                Form::Permissions(e) => (format!("权限 {}（八进制）", e.path), false),
                Form::Delete(entries) => (
                    format!(
                        "确认从 {} 永久删除 {} 项？仅删除文件和空目录。",
                        self.endpoint,
                        entries.len()
                    ),
                    true,
                ),
            };
            form = form
                .p_2()
                .bg(palette.color(0x1b2b3f))
                .child(palette.text(title, if delete { 0xffb2bd } else { MINT }, 12.))
                .when(delete, |d| {
                    let count = self.directory.selected.len();
                    d.child(
                        uniform_list(
                            "sftp-delete-paths",
                            count,
                            cx.processor(move |this, range: std::ops::Range<usize>, _, _| {
                                let Some(Form::Delete(entries)) = this.form.as_ref() else {
                                    return Vec::new();
                                };
                                range
                                    .filter_map(|ix| {
                                        let path = entries.get(ix)?.path.clone();
                                        Some(
                                            palette
                                                .text(path.clone(), 0xd5deee, 12.)
                                                .id(("delete-path", ix))
                                                .truncate()
                                                .h(px(21.))
                                                .tooltip(move |w, cx| {
                                                    Tooltip::new(path.clone()).build(w, cx)
                                                }),
                                        )
                                    })
                                    .collect()
                            }),
                        )
                        .w_full()
                        .h(px(21. * count.min(4) as f32)),
                    )
                })
                .when(!delete, |d| {
                    d.child(Input::new(&self.form_input).small().disabled(disabled))
                })
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("sftp-confirm-form")
                                .when(delete, |b| b.danger())
                                .small()
                                .label(if delete { "确认删除" } else { "应用" })
                                .disabled(disabled)
                                .on_click(cx.listener(|this, _, w, cx| this.submit_form(w, cx))),
                        )
                        .child(
                            Button::new("sftp-dismiss-form")
                                .small()
                                .ghost()
                                .label("取消")
                                .disabled(disabled)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.form = None;
                                    cx.notify();
                                })),
                        ),
                );
        }

        form
    }
}
impl Render for SftpPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = crate::appearance::palette(cx);
        let busy = self.busy() || self.handle.is_closed();
        let disabled = busy || !self.confirmed(cx);
        let count = self.directory.selected.len();
        let editing = self.upload_open || self.form.is_some();
        let list = if self.directory.entries.is_empty() {
            let label = if self.listing {
                "正在读取…"
            } else if self.directory.valid {
                "此目录为空"
            } else {
                "尚无目录内容"
            };
            palette.text(label, MUTED, 12.).p_3().into_any_element()
        } else {
            uniform_list(
                "sftp-files",
                self.directory.entries.len(),
                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                    range
                        .map(|index| this.file_row(index, disabled, cx))
                        .collect()
                }),
            )
            .size_full()
            .track_scroll(self.list_scroll.clone())
            .into_any_element()
        };
        div()
            .track_focus(&self.focus)
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(palette.color(PANEL))
            .border_l_1()
            .border_color(palette.color(LINE))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .border_b_1()
                    .border_color(palette.color(LINE))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.directory_input).small().disabled(busy),
                                ),
                            )
                            .child(
                                Button::new("sftp-go")
                                    .small()
                                    .label("前往")
                                    .disabled(busy)
                                    .on_click(
                                        cx.listener(|this, _, w, cx| this.go_to_input(w, cx)),
                                    ),
                            ),
                    )
                    .when(!self.listing && !self.confirmed(cx), |d| {
                        let message = match &self.directory.path {
                            Some(path) => format!("地址未确认 · 上次读取 {path} · 请点击前往"),
                            None => "尚未读取远端目录，文件操作已暂停".into(),
                        };
                        d.child(palette.text(message, 0xffd59c, 12.).truncate())
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .child(
                                Button::new("sftp-parent")
                                    .small()
                                    .ghost()
                                    .label("↑ 上级")
                                    .disabled(disabled || self.directory.path.is_none())
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        if let Some(p) = &this.directory.path {
                                            this.load_directory(parent_directory(p), w, cx);
                                        }
                                    })),
                            )
                            .child(
                                Button::new("sftp-refresh")
                                    .small()
                                    .ghost()
                                    .label("刷新")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, w, cx| this.refresh(w, cx))),
                            )
                            .child(
                                Button::new("sftp-all")
                                    .small()
                                    .ghost()
                                    .label(if count > 0 && count == self.directory.entries.len() {
                                        "取消全选"
                                    } else {
                                        "全选"
                                    })
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !this.ready_for_files(cx) {
                                            return;
                                        }
                                        if this.directory.selected.len()
                                            == this.directory.entries.len()
                                        {
                                            this.directory.selected.clear();
                                        } else {
                                            this.directory.selected =
                                                (0..this.directory.entries.len()).collect();
                                        }
                                        this.form = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("sftp-download")
                                    .small()
                                    .label(format!("下载 {count} 项"))
                                    .tooltip("下载会再次读取远端源文件，核对 SHA-256 后保存，不覆盖已有文件。")
                                    .disabled(disabled || count == 0)
                                    .on_click(
                                        cx.listener(|this, _, w, cx| this.choose_download(w, cx)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .flex_wrap()
                            .child(
                                Button::new("sftp-mkdir")
                                    .small()
                                    .ghost()
                                    .label("新建目录")
                                    .disabled(disabled || self.directory.path.is_none())
                                    .on_click(
                                        cx.listener(|this, _, w, cx| this.open_form(0, w, cx)),
                                    ),
                            )
                            .child(
                                Button::new("sftp-rename")
                                    .small()
                                    .ghost()
                                    .label("重命名")
                                    .disabled(disabled || count != 1)
                                    .on_click(
                                        cx.listener(|this, _, w, cx| this.open_form(1, w, cx)),
                                    ),
                            )
                            .child(
                                Button::new("sftp-chmod")
                                    .small()
                                    .ghost()
                                    .label("权限")
                                    .disabled(disabled || count != 1)
                                    .on_click(
                                        cx.listener(|this, _, w, cx| this.open_form(2, w, cx)),
                                    ),
                            )
                            .child(
                                Button::new("sftp-delete")
                                    .small()
                                    .ghost()
                                    .label("删除…")
                                    .disabled(disabled || count == 0)
                                    .on_click(
                                        cx.listener(|this, _, w, cx| this.open_form(3, w, cx)),
                                    ),
                            ),
                    )
                    ,
            )
            .child(if self.form.is_some() || self.upload_open {
                div().id("sftp-form-scroll").flex_1().min_h_0().overflow_y_scroll()
                    .child(if self.upload_open {
                        self.upload_form(disabled, cx)
                    } else {
                        self.form_view(disabled, cx)
                    }).into_any_element()
            } else {
                div().flex_1().min_h_0().overflow_hidden().px_1().child(list).into_any_element()
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .border_t_1()
                    .border_color(palette.color(LINE))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .justify_between()
                            .child(
                                Button::new("sftp-toggle-upload")
                                    .small()
                                    .label(if self.upload_open {
                                        "收起上传"
                                    } else {
                                        "上传文件或目录…"
                                    })
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.upload_open = !this.upload_open;
                                        this.form = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("sftp-retain-partial")
                                    .small()
                                    .ghost()
                                    .label(if self.retain_partial {
                                        "☑ 保留断点"
                                    } else {
                                        "☐ 保留断点"
                                    })
                                    .tooltip(
                                        "当前标签内校验续传。远端 .part 文件需续传或手动删除。",
                                    )
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.retain_partial = !this.retain_partial;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when(self.retain_partial, |d| {
                        d.child(palette.text(
                            "断点仅限当前标签。续传会校验旧内容，上传会重建前缀。",
                            MUTED,
                            11.,
                        ))
                    })
,
            )
            .child(
                div()
                    .id("sftp-status")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .max_h(px(120.))
                    .overflow_y_scroll()
                    .border_t_1()
                    .border_color(palette.color(LINE))
                    .child(
                        palette
                            .text(
                                if self.handle.is_closed() {
                                    "SSH 连接已关闭，请重新连接。".to_owned()
                                } else {
                                    self.error.clone().unwrap_or_else(|| self.status.clone())
                                },
                                if self.error.is_some() {
                                    0xffb2bd
                                } else {
                                    MUTED
                                },
                                12.,
                            )
                            .truncate()
                            .id("sftp-status-text")
                            .tooltip({
                                let text =
                                    self.error.clone().unwrap_or_else(|| self.status.clone());
                                move |w, cx| Tooltip::new(text.clone()).build(w, cx)
                            }),
                    )
                    .when(self.listing || self.transferring, |d| {
                        d.child(
                            div()
                                .flex()
                                .justify_between()
                                .child(
                                    palette
                                        .text(self.progress.clone(), MINT, 12.)
                                        .min_w_0()
                                        .flex_1(),
                                )
                                .child(
                                    Button::new("sftp-cancel")
                                        .small()
                                        .ghost()
                                        .label(
                                            if self.retain_partial
                                                && !self.managing
                                                && self.transferring
                                            {
                                                "暂停"
                                            } else {
                                                "取消"
                                            },
                                        )
                                        .disabled(self.cancellation.load(Ordering::Acquire))
                                        .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                                ),
                        )
                    })
                    .when(!editing && !self.failed.is_empty(), |d| {
                        if self.directory.path != self.retry_directory {
                            return d.child(palette.text(
                                format!("返回 {} 可重试 {} 项", self.retry_directory.as_deref().unwrap_or("/"), self.failed.len()),
                                MUTED, 12.,
                            ).truncate());
                        }
                        d.child(
                            Button::new("sftp-retry")
                                .small()
                                .label(format!("重试 {} 项", self.failed.len()))
                                .disabled(disabled)
                                .on_click(cx.listener(|this, _, w, cx| {
                                    if this.directory.path == this.retry_directory {
                                        this.start_batch(this.failed.clone(), w, cx);
                                    }
                                })),
                        )
                    })
                    .when(!editing && !self.results.lines.is_empty(), |d| {
                        d.child(palette.text(self.results.summary.clone(), 0xd5deee, 12.))
                            .child(
                                uniform_list(
                                    "sftp-result-items",
                                    self.results.lines.len(),
                                    cx.processor(
                                        move |this, range: std::ops::Range<usize>, _, _| {
                                            range
                                                .filter_map(|ix| {
                                                    let (line, ok) = this.results.lines.get(ix)?;
                                                    let line = line.clone();
                                                    Some(
                                                        palette
                                                            .text(
                                                                line.clone(),
                                                                if *ok { MUTED } else { 0xffb2bd },
                                                                12.,
                                                            )
                                                            .id(("result", ix))
                                                            .truncate()
                                                            .h(px(21.))
                                                            .tooltip(move |w, cx| {
                                                                Tooltip::new(line.clone())
                                                                    .build(w, cx)
                                                            }),
                                                    )
                                                })
                                                .collect()
                                        },
                                    ),
                                )
                                .w_full()
                                .flex_shrink_0()
                                .h(px(21. * self.results.lines.len().min(3) as f32))
                                .track_scroll(self.result_scroll.clone()),
                            )
                    }),
            )
    }
}
fn progress_label(progress: TransferProgress) -> String {
    let stage = match progress.stage {
        TransferStage::VerifyPrefix => "校验断点",
        TransferStage::RebuildPrefix => "重建前缀",
        TransferStage::Transfer => "传输",
        TransferStage::Continue => "继续传输",
        TransferStage::VerifySource => "复核源文件",
    };
    let done = format_bytes(progress.stage_bytes);
    let total = progress
        .stage_total
        .map(|n| format!(" / {}", format_bytes(n)))
        .unwrap_or_default();
    format!(
        "{stage} {done}{total} · 收发数据 {}",
        format_bytes(progress.payload_bytes)
    )
}
fn operation_label(operation: &SftpOperation) -> String {
    match operation {
        SftpOperation::CreateDirectory { path } => format!("新建目录 {path}"),
        SftpOperation::Rename {
            source,
            destination,
        } => format!("重命名 {source} → {destination}"),
        SftpOperation::RemoveFile { path } => format!("删除文件 {path}"),
        SftpOperation::RemoveEmptyDirectory { path } => format!("删除空目录 {path}"),
        SftpOperation::Chmod { path, permissions } => format!("权限 {permissions:04o} · {path}"),
    }
}
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
}
fn remote_child(dir: &str, name: &str) -> Option<String> {
    safe_name(name).then(|| format!("{}/{}", dir.trim_end_matches('/'), name))
}
fn parent_directory(dir: &str) -> String {
    dir.trim_end_matches('/')
        .rsplit_once('/')
        .map(|(p, _)| if p.is_empty() { "/" } else { p })
        .unwrap_or("/")
        .into()
}
fn format_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KiB", n as f64 / 1024.)
    } else {
        format!("{:.1} MiB", n as f64 / (1024. * 1024.))
    }
}
#[cfg(test)]
mod tests {
    use super::{
        parent_directory, remote_child, BatchReport, DirectoryState, PathBuf, RemoteDirectory,
        RemoteEntry, RemoteEntryKind, SftpError, TransferJob, WorkerEvent,
    };

    fn directory(path: &str) -> RemoteDirectory {
        RemoteDirectory {
            path: path.into(),
            entries: vec![RemoteEntry {
                name: "same.txt".into(),
                path: format!("{path}/same.txt"),
                kind: RemoteEntryKind::File,
                size: Some(1),
                permissions: None,
                modified: None,
            }],
        }
    }

    #[test]
    fn unconfirmed_directory_cannot_authorize_mutations_on_the_previous_listing() {
        let mut state = DirectoryState::default();
        assert!(!state.confirmed("."));
        for error in [SftpError::NotFound, SftpError::Cancelled] {
            state.apply(Ok(directory("/A"))).unwrap();
            state.selected.insert(0);
            assert!(state.confirmed("/A"));
            assert!(!state.confirmed("/B"));
            state.invalidate();
            assert!(state.selected.is_empty());
            assert_eq!(state.apply(Err(error.clone())), Err(error));
            assert_eq!(state.path.as_deref(), Some("/A"));
            assert!(!state.confirmed("/A"));
            assert!(!state.confirmed("/B"));
        }
        let confirmed = state.apply(Ok(directory("/B"))).unwrap();
        assert!(state.confirmed(&confirmed));
        assert_eq!(state.entries[0].path, "/B/same.txt");
        assert!(state.selected.is_empty());
    }

    #[test]
    fn early_failure_remains_visible_after_a_large_batch_and_directory_refresh() {
        let report = BatchReport {
            results: (0..100)
                .map(|index| syncssh_session::JobResult {
                    index,
                    job: TransferJob::Upload {
                        local: PathBuf::from("file"),
                        remote: format!("/item-{index}"),
                    },
                    result: if index == 0 {
                        Err(SftpError::PermissionDenied)
                    } else {
                        Ok(())
                    },
                    payload_bytes: 10,
                })
                .collect(),
            cancelled: false,
        };
        let WorkerEvent::Finished {
            results,
            retryable,
            refresh,
        } = WorkerEvent::finished(report)
        else {
            unreachable!()
        };
        assert!(refresh);
        assert_eq!(retryable.len(), 1);
        assert_eq!(results.lines.len(), 100);
        assert!(!results.lines[0].1);
        assert!(results.lines[0].0.contains("/item-0"));
        assert!(results.summary.contains("成功 99 · 未完成 1"));
        assert!(results.summary.contains("1000 B"));
    }

    #[test]
    fn unacknowledged_publication_requires_refresh_before_any_new_attempt() {
        let report = BatchReport {
            results: vec![syncssh_session::JobResult {
                index: 0,
                job: TransferJob::Upload {
                    local: PathBuf::from("file"),
                    remote: "/file".into(),
                },
                result: Err(SftpError::OutcomeUnknown),
                payload_bytes: 1,
            }],
            cancelled: false,
        };
        let WorkerEvent::Finished {
            results,
            retryable,
            refresh,
        } = WorkerEvent::finished(report)
        else {
            unreachable!()
        };
        assert!(refresh);
        assert!(retryable.is_empty());
        assert!(results.summary.contains("待核对 1"));
    }

    #[test]
    fn resume_phase_progress_is_distinct_from_actual_file_payload() {
        use super::{progress_label, TransferProgress, TransferStage};
        let p = TransferProgress {
            transferred: 80,
            total: Some(100),
            stage: TransferStage::RebuildPrefix,
            stage_bytes: 15,
            stage_total: Some(80),
            payload_bytes: 95,
        };
        assert_eq!(progress_label(p), "重建前缀 15 B / 80 B · 收发数据 95 B");
    }

    #[test]
    fn names_stay_in_directory() {
        for n in ["", ".", "..", "../x", "a/b", "a\\b", "a\nx"] {
            assert!(remote_child("/home", n).is_none());
        }
        assert_eq!(remote_child("/", "中文.txt").as_deref(), Some("/中文.txt"));
    }
    #[test]
    fn parent_preserves_root() {
        assert_eq!(parent_directory("/"), "/");
        assert_eq!(parent_directory("/home/user/"), "/home");
    }
}
