use crate::{
    backup_settings::{BackupEvent, BackupPane, BackupProvider, CloudConfig},
    settings::{
        Effects, Preferences, SettingsAction, SettingsContext, SettingsEvent, SettingsPane,
    },
    sftp_pane::SftpPane,
    terminal_pane::{PaneExited, TerminalPane},
    tunnel_pane::{SaveTunnelRules, TunnelPane},
};
use anyhow::{bail, ensure, Context as _, Result};
use gpui::{prelude::*, *};
use gpui_component::{
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    radio::Radio,
    ActiveTheme, Disableable, IconName, Selectable, Sizable,
};
use std::{
    collections::BTreeMap,
    io::Read,
    path::PathBuf,
    time::{Duration, Instant},
};
use syncssh_core::{Credential, S3Provider, ServerProfile, VaultData, VaultStore};
use syncssh_session::{
    connect_ssh_with_progress, local_shell, with_zmodem, HostKey, KnownHosts, SessionError,
    SessionMonitor, SessionStatus, SftpHandle, SshAuth, SshConfig, TerminalIo, TunnelHandle,
};
use zeroize::Zeroizing;

mod backup;
mod forms;
mod sessions;
mod sidebar;
mod vault_tasks;
mod workspace;
use backup::{BackupResult, PendingRestore};
mod connection;
mod connection_view;
mod workspace_layout;
use connection_view::{AttemptState, ConnectionAttempt};
use gpui_component::resizable::{resizable_panel, ResizablePanelGroup, ResizableState};
use workspace_layout::{LayoutNode, SplitDirection, Workspace, MAX_PANES};

actions!(
    syncssh,
    [
        Quit,
        NewTab,
        SplitHorizontal,
        SplitVertical,
        ClosePane,
        OpenSettings,
        ToggleSidebar,
        LockVault,
        ModalNext,
        ModalPrevious,
        ModalClose
    ]
);
const BG: u32 = 0x0a101c;
const PANEL: u32 = 0x101927;
const LINE: u32 = 0x223047;
const MUTED: u32 = 0x8291aa;
const MINT: u32 = 0x6ce5c3;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Endpoint {
    host: String,
    port: u16,
    username: String,
}

impl Endpoint {
    fn matches(&self, profile: &ServerProfile) -> bool {
        self.port == profile.port && self.host == profile.host && self.username == profile.username
    }
}

impl From<&ServerProfile> for Endpoint {
    fn from(p: &ServerProfile) -> Self {
        Self {
            host: p.host.clone(),
            port: p.port,
            username: p.username.clone(),
        }
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "{}@[{}]:{}", self.username, self.host, self.port)
        } else {
            write!(f, "{}@{}:{}", self.username, self.host, self.port)
        }
    }
}

struct Tab {
    id: u64,
    title: String,
    remote: bool,
    profile_id: Option<String>,
    connection_identity: Option<Endpoint>,
    reconnect_cancel: Option<flume::Sender<()>>,
    content: TabContent,
    sftp: Option<SftpHandle>,
    files: Option<Entity<SftpPane>>,
    files_visible: bool,
    tunnel_handle: Option<TunnelHandle>,
    tunnel_pane: Option<Entity<TunnelPane>>,
    _tunnel_subscription: Option<Subscription>,
    tunnels_visible: bool,
    monitor: Option<SessionMonitor>,
    session_state: Option<SessionStatus>,
    reconnecting: bool,
    generation: u64,
    retry_count: u32,
    retry_at: Option<Instant>,
    reconnect_notice: Option<String>,
    auto_reconnect: bool,
}

enum TabContent {
    Connection(ConnectionAttempt),
    Terminal {
        pane: Entity<TerminalPane>,
        _subscription: Subscription,
    },
}

impl Tab {
    fn new(id: u64, title: String, profile_id: Option<String>, content: TabContent) -> Self {
        Self {
            id,
            title,
            remote: profile_id.is_some(),
            profile_id,
            content,
            connection_identity: None,
            reconnect_cancel: None,
            sftp: None,
            files: None,
            files_visible: false,
            tunnel_handle: None,
            tunnel_pane: None,
            _tunnel_subscription: None,
            tunnels_visible: false,
            monitor: None,
            session_state: None,
            reconnecting: false,
            generation: 0,
            retry_count: 0,
            retry_at: None,
            reconnect_notice: None,
            auto_reconnect: false,
        }
    }

    fn stop_retry(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.reconnect_cancel = None;
        self.reconnecting = false;
        self.retry_at = None;
    }

    fn endpoint(&self) -> String {
        self.connection_identity
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| self.title.clone())
    }

    fn terminal(&self) -> Option<&Entity<TerminalPane>> {
        match &self.content {
            TabContent::Terminal { pane, .. } => Some(pane),
            TabContent::Connection(_) => None,
        }
    }

    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.content {
            TabContent::Terminal { pane, .. } => pane.focus_handle(cx),
            TabContent::Connection(attempt) => attempt.focus.clone(),
        }
    }

    fn icon(&self) -> &'static str {
        match &self.content {
            TabContent::Connection(attempt) => match attempt.state {
                AttemptState::Connecting => "…",
                AttemptState::Verify(_) => "?",
                AttemptState::Failed(_) => "!",
            },
            _ if self.reconnecting => "↻",
            _ if !self.remote => "⌘",
            _ if self.session_state == Some(SessionStatus::Connected) => "↗",
            _ => "○",
        }
    }
}

#[derive(Clone, PartialEq)]
enum Panel {
    Settings,
    Unlock,
    Server,
    ChangePassword,
    Delete,
}
struct Field {
    key: &'static str,
    label: &'static str,
    state: Entity<InputState>,
}
fn automatic_backup_targets(data: &VaultData) -> Vec<CloudConfig> {
    let mut targets = Vec::new();
    for provider in S3Provider::ALL {
        if data.object_storage_automatic(provider) {
            if let Some(config) = data.object_storage(provider) {
                targets.push(CloudConfig::S3(config.clone()));
            }
        }
    }
    if data.webdav_backup_on_save {
        if let Some(config) = &data.webdav {
            targets.push(CloudConfig::WebDav(config.clone()));
        }
    }
    targets
}

// Report each destination independently; a partial failure must never skip another backup.
fn upload_results(
    targets: &[CloudConfig],
    mut upload: impl FnMut(&CloudConfig) -> Result<String>,
) -> (bool, Vec<String>) {
    let mut failed = false;
    let messages = targets
        .iter()
        .map(|target| {
            let provider = target.provider().label();
            match upload(target) {
                Ok(key) => format!("{provider} 备份成功 · {key}"),
                Err(_) => {
                    failed = true;
                    format!("{provider} 备份失败，请手动重试")
                }
            }
        })
        .collect();
    (failed, messages)
}

enum Outcome {
    Unlocked(VaultData, Zeroizing<String>),
    Saved(VaultData, Option<Result<Vec<u8>>>),
    BackupSaved(VaultData, BackupProvider, BackupResult),
    Snapshots(BackupProvider, Vec<syncssh_core::backup::BackupObject>),
    PasswordChanged(VaultData, Zeroizing<String>),
    LocalShell(TerminalIo),
    RestoreReady(PendingRestore),
    Restored(VaultData, Zeroizing<String>, Option<VaultStore>),
    LocalMoved(VaultStore),
}

pub struct SyncSSH {
    directory: PathBuf,
    vault: VaultStore,
    master: Option<Zeroizing<String>>,
    data: VaultData,
    tabs: Vec<Tab>,
    workspaces: Vec<Workspace>,
    split_states: BTreeMap<u64, Entity<ResizableState>>,
    side_dock: Entity<ResizableState>,
    bottom_dock: Entity<ResizableState>,
    pending_split: Option<(u64, SplitDirection)>,
    next_tab_id: u64,
    _connection_tick: Task<()>,
    active: usize,
    panel: Option<Panel>,
    fields: Vec<Field>,
    search: Entity<InputState>,
    server_focus: FocusHandle,
    selected_server: Option<String>,
    modal_focus: FocusHandle,
    modal_end: FocusHandle,
    field_error: Option<(&'static str, String)>,
    edit_id: Option<String>,
    auth: usize,
    clear_passphrase: bool,
    clear_certificate: bool,
    busy: bool,
    epoch: u64,
    save_seq: u64,
    upload_guard: flume::Sender<()>,
    upload_cancel: flume::Receiver<()>,
    status: String,
    status_warning: bool,
    error: Option<String>,
    preferences: Preferences,
    preferences_from_disk: bool,
    settings_pane: Option<Entity<SettingsPane>>,
    _settings_subscription: Option<Subscription>,
    backup_pane: Option<Entity<BackupPane>>,
    _backup_subscription: Option<Subscription>,
    restore: Option<PendingRestore>,
}

impl SyncSSH {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let directory = std::env::args()
            .skip(1)
            .collect::<Vec<_>>()
            .windows(2)
            .find(|pair| pair[0] == "--data-dir")
            .map(|pair| PathBuf::from(&pair[1]))
            .unwrap_or_else(|| {
                directories::ProjectDirs::from("dev", "SyncSSH", "SyncSSH")
                    .map(|p| p.data_local_dir().to_owned())
                    .unwrap_or_else(|| PathBuf::from(".sync-ssh"))
            });
        let preferences_from_disk = directory.join("preferences.json").exists();
        let (preferences, settings_error) = match Preferences::load(&directory) {
            Ok(value) => (value, None),
            Err(error) => (
                Preferences::default(),
                Some(format!("个性化设置未能载入，已使用默认值：{error}")),
            ),
        };
        let (vault, location_error) = match crate::local_vault::load(&directory) {
            Ok(vault) => (vault, None),
            Err(error) => (
                VaultStore::open_existing(directory.join("credentials.vault")),
                Some(format!(
                    "凭据库位置未能载入：{error}。请在备份设置中重新选择文件。"
                )),
            ),
        };
        let settings_error = settings_error.or(location_error);
        crate::appearance::apply(preferences.theme, window, cx);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索名称、主机或分组"));
        cx.subscribe_in(
            &search,
            window,
            |this, search, event: &InputEvent, window, cx| {
                if this.panel.is_some() || this.master.is_none() {
                    return;
                }
                match event {
                    InputEvent::Change => {
                        this.selected_server = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { secondary: false } => {
                        let query = search.read(cx).value().to_lowercase();
                        let mut matching = this
                            .data
                            .servers
                            .iter()
                            .filter(|s| sidebar::matches_server(s, &query));
                        if let Some(id) = matching.next().map(|p| p.id.clone()) {
                            if matching.next().is_none() {
                                this.connect(&id, window, cx);
                            }
                        }
                    }
                    _ => {}
                }
            },
        )
        .detach();
        let connection_tick = cx.spawn_in(window, async move |this, cx| loop {
            Timer::after(Duration::from_millis(500)).await;
            if this
                .update_in(cx, |this, window, cx| this.poll_connections(window, cx))
                .is_err()
            {
                break;
            }
        });
        let (upload_guard, upload_cancel) = flume::bounded(1);
        let mut app = Self {
            upload_guard,
            upload_cancel,
            epoch: 0,
            save_seq: 0,
            vault,
            directory,
            master: None,
            data: VaultData::default(),
            tabs: Vec::new(),
            workspaces: Vec::new(),
            split_states: BTreeMap::new(),
            side_dock: cx.new(|_| ResizableState::default()),
            bottom_dock: cx.new(|_| ResizableState::default()),
            pending_split: None,
            next_tab_id: 1,
            _connection_tick: connection_tick,
            active: 0,
            panel: None,
            fields: Vec::new(),
            search,
            server_focus: cx.focus_handle(),
            selected_server: None,
            edit_id: None,
            modal_focus: cx.focus_handle(),
            modal_end: cx.focus_handle(),
            field_error: None,
            auth: 0,
            clear_passphrase: false,
            clear_certificate: false,
            busy: false,
            status: "本地终端 · 凭据库已锁定".into(),
            status_warning: false,
            error: None,
            preferences,
            preferences_from_disk,
            settings_pane: None,
            _settings_subscription: None,
            backup_pane: None,
            _backup_subscription: None,
            restore: None,
        };
        app.open_panel(Panel::Unlock, window, cx);
        app.new_local(window, cx);
        app.error = settings_error;
        app
    }

    fn close_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.panel = None;
        self.settings_pane = None;
        self._settings_subscription = None;
        for pane in self.tabs.iter().filter_map(Tab::terminal) {
            pane.update(cx, |pane, cx| pane.set_input_enabled(true, cx));
        }
        self.field_error = None;
        self.fields.clear();
        self.backup_pane = None;
        self._backup_subscription = None;
        self.error = None;
        self.restore = None;
        self.focus_terminal(window, cx);
        cx.notify();
    }
    fn focus_terminal(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active) {
            window.focus(&tab.focus_handle(cx));
        }
    }
    fn select_pane(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.panel.is_some() {
            return;
        }
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
            self.active = index;
            if let Some(workspace) = self.workspaces.iter_mut().find(|w| w.root.contains(id)) {
                workspace.focused = id;
            }
            cx.notify();
        }
    }
    fn active_workspace(&self) -> Option<&Workspace> {
        let id = self.tabs.get(self.active)?.id;
        self.workspaces
            .iter()
            .find(|workspace| workspace.root.contains(id))
    }
    fn split_active(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.panel.is_some() {
            return;
        }
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        if self
            .active_workspace()
            .is_some_and(|w| w.root.panes().len() >= MAX_PANES)
        {
            self.error = Some(format!("每个工作区最多 {MAX_PANES} 个窗格，请新建标签。"));
            cx.notify();
            return;
        }
        let id = tab.id;
        let profile_id = tab.profile_id.clone();
        if tab.remote
            && (self.master.is_none()
                || !self
                    .data
                    .servers
                    .iter()
                    .any(|s| Some(&s.id) == profile_id.as_ref()))
        {
            self.error = Some("服务器配置不可用，无法创建新的分屏连接。".into());
            cx.notify();
            return;
        }
        if let Some(profile_id) = profile_id {
            if let Some(bound) = &tab.connection_identity {
                if !self
                    .data
                    .servers
                    .iter()
                    .any(|s| s.id == profile_id && bound.matches(s))
                {
                    self.error = Some("配置目标已更改。请从服务器列表选择新的分屏连接。".into());
                    cx.notify();
                    return;
                }
            }
            self.open_ssh_tab(&profile_id, Some((id, direction)), window, cx);
        } else {
            self.pending_split = Some((id, direction));
            self.spawn_local(window, cx);
        }
    }
    fn split_profile(
        &mut self,
        profile_id: &str,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.panel.is_some() || self.master.is_none() {
            return;
        }
        let Some(target) = self.tabs.get(self.active).map(|tab| tab.id) else {
            self.connect(profile_id, window, cx);
            return;
        };
        if self
            .active_workspace()
            .is_some_and(|w| w.root.panes().len() >= MAX_PANES)
        {
            self.error = Some(format!("每个工作区最多 {MAX_PANES} 个窗格，请新建标签。"));
            cx.notify();
            return;
        }
        self.open_ssh_tab(profile_id, Some((target, direction)), window, cx);
    }
    fn split_local(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.panel.is_some() {
            return;
        }
        let Some(target) = self.tabs.get(self.active).map(|tab| tab.id) else {
            self.new_local(window, cx);
            return;
        };
        if self
            .active_workspace()
            .is_some_and(|w| w.root.panes().len() >= MAX_PANES)
        {
            self.error = Some(format!("每个工作区最多 {MAX_PANES} 个窗格，请新建标签。"));
            cx.notify();
            return;
        }
        self.pending_split = Some((target, direction));
        self.spawn_local(window, cx);
    }
    fn prune_workspaces(&mut self) {
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        let ids = self.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>();
        self.workspaces = std::mem::take(&mut self.workspaces)
            .into_iter()
            .filter_map(|mut workspace| {
                workspace.root = workspace.root.retain(&|id| ids.contains(&id))?;
                if !workspace.root.contains(workspace.focused) {
                    workspace.focused = workspace.root.panes()[0];
                }
                Some(workspace)
            })
            .collect();
        let splits = self
            .workspaces
            .iter()
            .flat_map(|w| w.root.split_ids())
            .collect::<Vec<_>>();
        self.split_states.retain(|id, _| splits.contains(id));
        self.active = active_id
            .and_then(|id| self.tabs.iter().position(|t| t.id == id))
            .unwrap_or_else(|| self.active.min(self.tabs.len().saturating_sub(1)));
    }
    fn impact(&self, include: impl Fn(&Tab) -> bool, cx: &App) -> (usize, usize, usize) {
        let mut sessions = 0;
        let mut transfers = 0;
        let mut tunnels = 0;
        for tab in self.tabs.iter().filter(|t| include(t)) {
            sessions += 1;
            transfers += usize::from(
                tab.files
                    .as_ref()
                    .is_some_and(|f| f.read(cx).has_active_transfer()),
            );
            transfers += usize::from(tab.terminal().is_some_and(|f| f.read(cx).transferring()));
            tunnels += tab
                .tunnel_pane
                .as_ref()
                .map_or(0, |pane| pane.read(cx).running_count());
        }
        (sessions, transfers, tunnels)
    }

    fn impact_summary(&self, cx: &App) -> String {
        let (sessions, transfers, tunnels) = self.impact(|t| t.remote, cx);
        format!("将关闭 {sessions} 个远程会话、{tunnels} 个隧道，取消 {transfers} 项传输。")
    }

    fn close_panes(&mut self, ids: &[u64], window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.is_some() {
            return;
        }
        let (sessions, transfers, tunnels) = self.impact(|tab| ids.contains(&tab.id), cx);
        if sessions <= 1 && transfers == 0 && tunnels == 0 {
            self.finish_close_panes(ids, window, cx);
            return;
        }
        let prompt = window.prompt(
            PromptLevel::Warning,
            "关闭所选会话？",
            Some(&format!(
                "将结束 {sessions} 个会话、{tunnels} 个隧道，取消 {transfers} 项传输。"
            )),
            &["取消", "继续关闭"],
            cx,
        );
        let ids = ids.to_vec();
        let epoch = self.epoch;
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(1) = prompt.await {
                let _ = this.update_in(cx, |this, w, cx| {
                    if this.epoch == epoch {
                        this.finish_close_panes(&ids, w, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn finish_close_panes(&mut self, ids: &[u64], window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.is_some() {
            return;
        }
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        let workspace_id = self.active_workspace().map(|workspace| workspace.id);
        for tab in self.tabs.iter().filter(|tab| ids.contains(&tab.id)) {
            if let Some(files) = &tab.files {
                files.update(cx, |pane, cx| pane.cancel(cx));
            }
        }
        self.tabs.retain(|tab| !ids.contains(&tab.id));
        self.prune_workspaces();
        let focus = active_id.filter(|id| !ids.contains(id)).or_else(|| {
            self.workspaces
                .iter()
                .find(|w| Some(w.id) == workspace_id)
                .map(|w| w.focused)
        });
        if let Some(id) = focus {
            self.select_pane(id, cx);
        }
        self.focus_terminal(window, cx);
        cx.notify();
    }
    fn insert_tab(
        &mut self,
        tab: Tab,
        split: Option<(u64, SplitDirection)>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let id = tab.id;
        if let Some((target, direction)) = split {
            let workspace = self
                .workspaces
                .iter_mut()
                .find(|w| w.root.contains(target))
                .context("分屏目标已关闭，新的连接已取消。")?;
            ensure!(
                workspace.root.split(target, id, direction),
                "分屏布局已变化，请重试。"
            );
            workspace.focused = id;
            self.split_states
                .insert(id, cx.new(|_| ResizableState::default()));
        } else {
            self.workspaces.push(Workspace::new(id));
        }
        self.next_tab_id = self.next_tab_id.wrapping_add(1);
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        Ok(())
    }
    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.preferences.sidebar_collapsed && self.dock(window, cx).compact {
            // An automatically collapsed sidebar should expand on the first click.
            if let Some(tab) = self.tabs.get_mut(self.active) {
                tab.files_visible = false;
                tab.tunnels_visible = false;
            }
            self.focus_terminal(window, cx);
            cx.notify();
            return;
        }
        let mut preferences = self.preferences.clone();
        preferences.sidebar_collapsed = !preferences.sidebar_collapsed;
        if let Err(error) = preferences.save(&self.directory) {
            self.error = Some(error.to_string());
        } else {
            self.preferences = preferences;
            self.preferences_from_disk = true;
        }
        self.focus_terminal(window, cx);
        cx.notify();
    }
}

#[derive(Debug)]
struct DockLayout {
    compact: bool,
    bottom: bool,
    terminal_min: f32,
}

impl DockLayout {
    fn new(width: f32, height: f32, cell: f32, multiple: bool, tools: bool) -> Self {
        // Keep a readable prompt in each pane. Very short windows cannot stack the
        // file manager and terminal vertically, so reserve at least 356px for each.
        let terminal_min = (cell * if multiple { 76. } else { 54. } + 36.).max(356.);
        let compact = tools && width < 244. + 420. + terminal_min;
        let bottom = compact && height >= 740. && width < 48. + 420. + terminal_min;
        Self {
            compact,
            bottom,
            terminal_min,
        }
    }
}

fn ssh_auth(credential: &Credential) -> SshAuth {
    match credential {
        Credential::Password { password } => SshAuth::Password(password.clone()),
        Credential::PrivateKey {
            pem,
            passphrase,
            certificate,
        } => SshAuth::PrivateKey {
            pem: pem.clone(),
            passphrase: passphrase.clone(),
            certificate: certificate.clone(),
        },
        Credential::Agent => SshAuth::Agent,
    }
}
fn ssh_config(profile: &ServerProfile) -> Result<SshConfig> {
    profile.validate()?;
    Ok(SshConfig {
        host: profile.host.clone(),
        port: profile.port,
        username: profile.username.clone(),
        auth: ssh_auth(&profile.credential),
    })
}
fn reconnect_delay(attempt: u32) -> Duration {
    Duration::from_secs((2u64.saturating_pow(attempt.min(4))).max(1))
}
fn retryable_ssh_error(error: &SessionError) -> bool {
    matches!(
        error,
        SessionError::Timeout | SessionError::Transport(_) | SessionError::Io(_)
    )
}

fn row() -> Div {
    div().flex().items_center()
}
fn column() -> Div {
    div().flex().flex_col()
}
#[derive(Debug)]
struct InvalidFile(&'static str);

impl std::fmt::Display for InvalidFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0 == "certpath" {
            "证书文件不可用"
        } else {
            "私钥文件不可用"
        })
    }
}

fn validate_address(
    name: &str,
    host: &str,
    port: &str,
    user: &str,
    group: &str,
) -> std::result::Result<(), (&'static str, &'static str)> {
    if name.is_empty() || name.len() > 256 {
        return Err(("name", "请输入服务器名称，最多 256 字节"));
    }
    if group.len() > 256 {
        return Err(("group", "分组名称过长"));
    }
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('-')
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '@'))
    {
        return Err(("host", "请输入有效的主机地址，不含用户名或路径"));
    }
    if port.trim().parse::<u16>().unwrap_or(0) == 0 {
        return Err(("port", "请输入 1 到 65535 之间的端口号"));
    }
    if user.is_empty()
        || user.len() > 128
        || user.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(("user", "请输入有效的 SSH 用户名"));
    }
    Ok(())
}

fn save_snapshot(
    path: VaultStore,
    password: Zeroizing<String>,
    data: VaultData,
) -> Result<Outcome> {
    let store = path;
    store.save(&password, &data)?;
    // Capture the exact locally committed revision before accepting another save.
    let snapshot = if automatic_backup_targets(&data).is_empty() {
        None
    } else {
        Some(store.encrypted_blob())
    };
    Ok(Outcome::Saved(data, snapshot))
}

fn read_secret_file(path: &str) -> Result<String> {
    let path = std::path::Path::new(path);
    ensure!(path.is_absolute(), "请输入文件的绝对路径");
    let file = std::fs::File::open(path).context("无法读取所选密钥文件")?;
    let metadata = file.metadata().context("无法检查密钥文件")?;
    ensure!(
        metadata.is_file() && metadata.len() <= 1024 * 1024,
        "密钥文件必须是小于 1 MiB 的普通文件"
    );
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .context("无法读取密钥文件")?;
    ensure!(bytes.len() <= 1024 * 1024, "密钥文件超过 1 MiB");
    let text = std::str::from_utf8(&bytes).context("密钥文件需要 UTF-8 PEM / OpenSSH 格式")?;
    if text.is_empty() {
        bail!("密钥文件为空");
    }
    Ok(text.to_owned())
}

#[cfg(test)]
mod backup_tests {
    use super::{
        automatic_backup_targets, reconnect_delay, retryable_ssh_error, upload_results, CloudConfig,
    };
    use syncssh_core::{S3Config, S3Provider, VaultData, WebDavConfig};
    use syncssh_session::SessionError;

    #[test]
    fn reconnection_stops_on_identity_and_authentication_failures() {
        assert!(retryable_ssh_error(&SessionError::Timeout));
        assert!(retryable_ssh_error(&SessionError::Transport(
            "network closed".into()
        )));
        assert!(!retryable_ssh_error(&SessionError::Authentication));
        assert!(!retryable_ssh_error(&SessionError::KnownHosts(
            "changed".into()
        )));
        assert!(!retryable_ssh_error(&SessionError::InvalidConfig(
            "bad".into()
        )));
        let delays = (0..5)
            .map(|n| reconnect_delay(n).as_secs())
            .collect::<Vec<_>>();
        assert_eq!(delays, [1, 2, 4, 8, 16]);
        assert_eq!(reconnect_delay(u32::MAX).as_secs(), 16);
    }

    #[test]
    fn saving_one_provider_preserves_the_other_provider_and_automatic_setting() {
        let s3 = S3Config {
            provider: S3Provider::S3,
            bucket: "test-backups".into(),
            access_key: "s3-user".into(),
            secret_key: "s3-secret".into(),
            region: "us-east-1".into(),
            endpoint: None,
            session_token: None,
            prefix: "syncssh/backups".into(),
        };
        let webdav = WebDavConfig {
            endpoint: "https://dav.example.test/files/".into(),
            username: "dav-user".into(),
            password: "dav-secret".into(),
            prefix: "syncssh/backups".into(),
        };
        let mut data = VaultData::default();
        CloudConfig::S3(s3.clone()).apply(&mut data, true);
        CloudConfig::WebDav(webdav.clone()).apply(&mut data, true);
        assert_eq!(data.s3.as_ref(), Some(&s3));
        assert_eq!(data.webdav.as_ref(), Some(&webdav));
        assert!(data.backup_on_save && data.webdav_backup_on_save);
        assert_eq!(automatic_backup_targets(&data).len(), 2);

        CloudConfig::WebDav(webdav.clone()).apply(&mut data, false);
        assert!(data.backup_on_save);
        assert!(!data.webdav_backup_on_save);
        assert_eq!(data.s3.as_ref(), Some(&s3));
        assert_eq!(automatic_backup_targets(&data)[0].provider().label(), "S3");

        CloudConfig::WebDav(webdav.clone()).apply(&mut data, true);
        CloudConfig::S3(s3).apply(&mut data, false);
        assert_eq!(data.webdav.as_ref(), Some(&webdav));
        assert!(data.webdav_backup_on_save);
        assert!(!data.backup_on_save);
        assert_eq!(
            automatic_backup_targets(&data)[0].provider().label(),
            "WebDAV"
        );
    }

    #[test]
    fn a_failed_destination_does_not_skip_or_misreport_the_other_backup() {
        let targets = vec![
            CloudConfig::S3(S3Config::default()),
            CloudConfig::WebDav(WebDavConfig::default()),
        ];
        let mut attempted = Vec::new();
        let (failed, reports) = upload_results(&targets, |target| {
            attempted.push(target.provider().label());
            match target {
                CloudConfig::S3(_) => anyhow::bail!("sensitive server response"),
                CloudConfig::WebDav(_) => Ok("syncssh/backups/test.vault".into()),
            }
        });
        assert!(failed);
        assert_eq!(attempted, ["S3", "WebDAV"]);
        assert!(reports[0].contains("S3 备份失败"));
        assert!(reports[1].contains("WebDAV 备份成功"));
        assert!(reports[1].contains("test.vault"));
        assert!(!reports.join(" ").contains("sensitive"));
    }

    #[test]
    fn all_cloud_accounts_are_routed_and_one_failure_does_not_skip_later_accounts() {
        let mut data = VaultData::default();
        for provider in S3Provider::ALL {
            CloudConfig::S3(S3Config::for_provider(provider)).apply(&mut data, true);
        }
        CloudConfig::WebDav(WebDavConfig::default()).apply(&mut data, true);
        let targets = automatic_backup_targets(&data);
        let mut attempted = Vec::new();
        let (failed, reports) = upload_results(&targets, |target| {
            let label = target.provider().label();
            attempted.push(label);
            if label == "阿里云 OSS" {
                anyhow::bail!("test failure")
            }
            Ok("syncssh/backups/snapshot.vault".into())
        });
        assert!(failed);
        assert_eq!(
            attempted,
            [
                "S3",
                "阿里云 OSS",
                "华为云 OBS",
                "腾讯云 COS",
                "火山引擎 TOS",
                "WebDAV"
            ]
        );
        assert_eq!(
            reports
                .iter()
                .filter(|report| report.contains("成功"))
                .count(),
            5
        );
        assert!(reports[1].contains("阿里云 OSS 备份失败"));
    }
}

#[cfg(test)]
mod workspace_tests {
    use super::{validate_address, Credential, DockLayout, Endpoint, ServerProfile};
    #[test]
    fn reconnect_is_bound_to_host_port_and_account() {
        let profile = ServerProfile {
            id: "a".into(),
            name: "dev".into(),
            host: "host-a".into(),
            port: 22,
            username: "dev".into(),
            group: String::new(),
            credential: Credential::Agent,
            connection: Default::default(),
        };
        let bound = Endpoint::from(&profile);
        let mut edited = profile.clone();
        edited.name = "pretty name".into();
        assert!(bound.matches(&edited));
        edited.host = "host-b".into();
        assert!(!bound.matches(&edited));
        edited = profile.clone();
        edited.username = "test".into();
        assert!(!bound.matches(&edited));
        edited = profile;
        edited.port = 2222;
        assert!(!bound.matches(&edited));
    }

    #[test]
    fn dock_adapts_to_font_columns_and_available_height() {
        let phone = DockLayout::new(760., 520., 9., true, true);
        assert!(phone.compact && !phone.bottom);
        let narrow = DockLayout::new(760., 800., 9., false, true);
        assert!(narrow.compact && narrow.bottom);
        let middle = DockLayout::new(1024., 768., 9., false, true);
        assert!(middle.compact && !middle.bottom);
        assert!(DockLayout::new(1024., 768., 9., true, true).bottom);
        assert!(DockLayout::new(1024., 768., 15., false, true).bottom);
        assert!(!DockLayout::new(1320., 850., 9., false, true).compact);
        assert!(!DockLayout::new(760., 520., 9., true, false).compact);
    }

    #[test]
    fn validation_points_to_the_first_bad_field() {
        assert_eq!(validate_address("", "", "", "", "").unwrap_err().0, "name");
        assert_eq!(
            validate_address("dev", "user@host", "22", "a", "")
                .unwrap_err()
                .0,
            "host"
        );
        assert_eq!(
            validate_address("dev", "host", "0", "a", "").unwrap_err().0,
            "port"
        );
        assert_eq!(
            validate_address("dev", "host", "65536", "a", "")
                .unwrap_err()
                .0,
            "port"
        );
        assert_eq!(
            validate_address("dev", "host", "22", "", "").unwrap_err().0,
            "user"
        );
        assert!(validate_address("dev", "::1", "22", "dev", "").is_ok());
    }
}
