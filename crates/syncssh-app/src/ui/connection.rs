use super::*;
use syncssh_session::{connect_ssh_with_progress, SshConnectStage};

enum ConnectionUpdate {
    Stage(SshConnectStage),
    Finished(ConnectionResult),
}

enum ConnectionResult {
    Verify(HostKey),
    Ready(TerminalIo),
    Failed(String),
}

impl SyncSSH {
    pub(super) fn connect(
        &mut self,
        profile_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_ssh_tab(profile_id, None, window, cx);
    }

    pub(super) fn open_ssh_tab(
        &mut self,
        profile_id: &str,
        split: Option<(u64, SplitDirection)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.panel.is_some() || self.master.is_none() {
            return;
        }
        let Some(profile) = self.data.servers.iter().find(|p| p.id == profile_id) else {
            return;
        };
        let id = self.next_tab_id;
        let tab = Tab::new(
            id,
            profile.name.clone(),
            Some(profile.id.clone()),
            TabContent::Connection(ConnectionAttempt {
                endpoint: format!("{}@{}:{}", profile.username, profile.host, profile.port),
                focus: cx.focus_handle(),
                stages: Vec::new(),
                state: AttemptState::Connecting,
                cancel: None,
            }),
        );
        if let Err(error) = self.insert_tab(tab, split, cx) {
            self.error = Some(error.to_string());
            cx.notify();
            return;
        }
        self.start_connection(id, None, window, cx);
    }

    pub(super) fn retry_connection(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.iter().any(|tab| tab.id == id && matches!(
            &tab.content, TabContent::Connection(a) if matches!(a.state, AttemptState::Failed(_))
        )) {
            self.start_connection(id, None, window, cx);
        }
    }

    pub(super) fn accept_host_key(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(TabContent::Connection(attempt)) =
            self.tabs.iter().find(|t| t.id == id).map(|t| &t.content)
        {
            if let AttemptState::Verify(key) = &attempt.state {
                self.start_connection(id, Some(key.clone()), window, cx);
            }
        }
    }

    pub(super) fn reject_host_key(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(TabContent::Connection(attempt)) = self
            .tabs
            .iter_mut()
            .find(|t| t.id == id)
            .map(|t| &mut t.content)
        {
            if matches!(attempt.state, AttemptState::Verify(_)) {
                attempt.state = AttemptState::Failed("已取消连接，未信任服务器主机密钥。".into());
                cx.notify();
            }
        }
    }

    fn start_connection(
        &mut self,
        id: u64,
        trust: Option<HostKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.master.is_none() || self.panel.is_some() {
            return;
        }
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return;
        };
        let TabContent::Connection(attempt) = &mut tab.content else {
            return;
        };
        attempt.focus.focus(window);
        let profile = self
            .data
            .servers
            .iter()
            .find(|p| Some(&p.id) == tab.profile_id.as_ref());
        let Some(profile) = profile else {
            attempt.state = AttemptState::Failed("服务器配置已移除。".into());
            cx.notify();
            return;
        };
        tab.title = profile.name.clone();
        attempt.endpoint = format!("{}@{}:{}", profile.username, profile.host, profile.port);
        attempt.stages = vec![SshConnectStage::Preparing];
        let config = match ssh_config(profile) {
            Ok(config) => config,
            Err(error) => {
                attempt.state = AttemptState::Failed(format!("服务器配置无效：{error:#}"));
                cx.notify();
                return;
            }
        };
        if trust.as_ref().is_some_and(|key| {
            key.port != config.port
                || !key
                    .host
                    .eq_ignore_ascii_case(config.host.trim_end_matches('.'))
        }) {
            attempt.state = AttemptState::Failed("服务器地址已更改，请重新连接并核对指纹。".into());
            cx.notify();
            return;
        }
        let original = config.clone();
        let (cancel, cancelled) = flume::bounded(1);
        attempt.cancel = Some(cancel);
        attempt.state = AttemptState::Connecting;
        tab.generation = tab.generation.wrapping_add(1);
        let generation = tab.generation;
        let path = self.directory.join("known_hosts.json");
        let (tx, rx) = flume::unbounded();
        if let Err(error) = std::thread::Builder::new()
            .name("syncssh-connect".into())
            .spawn(move || {
                let result = establish(config, path, trust, cancelled, |stage| {
                    let _ = tx.send(ConnectionUpdate::Stage(stage));
                });
                let _ = tx.send(ConnectionUpdate::Finished(result));
            })
        {
            attempt.cancel = None;
            attempt.state = AttemptState::Failed(format!("无法启动 SSH 连接线程：{error}"));
            cx.notify();
            return;
        }
        cx.spawn_in(window, async move |this, cx| loop {
            let update = rx.recv_async().await.unwrap_or_else(|_| {
                ConnectionUpdate::Finished(ConnectionResult::Failed(
                    "SSH 连接线程意外退出。".into(),
                ))
            });
            let pending = this.update_in(cx, |this, window, cx| {
                this.update_connection(id, generation, &original, update, window, cx)
            });
            if !matches!(pending, Ok(true)) {
                break;
            }
        })
        .detach();
        cx.notify();
    }

    fn update_connection(
        &mut self,
        id: u64,
        generation: u64,
        original: &SshConfig,
        update: ConnectionUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self
            .tabs
            .iter()
            .position(|t| t.id == id && t.generation == generation)
        else {
            return false;
        };
        let tab = &mut self.tabs[index];
        let TabContent::Connection(attempt) = &mut tab.content else {
            return false;
        };
        cx.notify();
        let result = match update {
            ConnectionUpdate::Stage(stage) => {
                if attempt.stages.last() != Some(&stage) {
                    attempt.stages.push(stage);
                }
                return true;
            }
            ConnectionUpdate::Finished(result) => result,
        };
        attempt.cancel = None;
        if let ConnectionResult::Failed(reason) = result {
            attempt.state = AttemptState::Failed(reason);
            return false;
        }
        let profile = self
            .data
            .servers
            .iter()
            .find(|p| Some(&p.id) == tab.profile_id.as_ref());
        if profile.and_then(|p| ssh_config(p).ok()).as_ref() != Some(original) {
            attempt.state =
                AttemptState::Failed("服务器配置在连接期间发生变化，请重新连接。".into());
        } else if let ConnectionResult::Verify(key) = result {
            attempt.state = AttemptState::Verify(key);
        } else if let ConnectionResult::Ready(io) = result {
            let title = tab.title.clone();
            let profile_id = tab.profile_id.clone();
            if let Err(error) = self.install_connection(Some(id), io, title, profile_id, window, cx)
            {
                if let TabContent::Connection(attempt) = &mut self.tabs[index].content {
                    attempt.state = AttemptState::Failed(format!("终端初始化失败：{error:#}"));
                }
            }
        }
        false
    }
}

fn establish(
    config: SshConfig,
    path: PathBuf,
    trust: Option<HostKey>,
    cancel: flume::Receiver<()>,
    on_stage: impl FnMut(SshConnectStage),
) -> ConnectionResult {
    let mut known = match KnownHosts::load(path) {
        Ok(known) => known,
        Err(error) => return ConnectionResult::Failed(format!("读取已知主机记录失败：{error}")),
    };
    if let Some(key) = trust {
        if let Err(error) = known.trust(key) {
            return ConnectionResult::Failed(format!("保存主机指纹失败：{error}"));
        }
    }
    match connect_ssh_with_progress(config, known, 100, 30, cancel, on_stage) {
        Ok(io) => ConnectionResult::Ready(io),
        Err(error) => match error.source {
            SessionError::UnknownHostKey(key) => ConnectionResult::Verify(key),
            SessionError::Authentication => {
                ConnectionResult::Failed("SSH 服务器拒绝了此用户的登录凭据。".into())
            }
            SessionError::HostKeyChanged { expected, received } => {
                ConnectionResult::Failed(format!(
                    "服务器主机密钥已变更，连接已停止。\n已保存的指纹：{}\n本次收到的指纹：{}",
                    expected.fingerprint, received.fingerprint
                ))
            }
            SessionError::Timeout => ConnectionResult::Failed(format!(
                "{}时超过了 20 秒的连接时限。",
                error.stage.label()
            )),
            _ => ConnectionResult::Failed(error.to_string()),
        },
    }
}
