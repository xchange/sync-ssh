use super::*;

impl SyncSSH {
    pub(super) fn toggle_sftp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.is_some() {
            return;
        }
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let Some(handle) = tab.sftp.clone() else {
            return;
        };
        if tab.files.is_none() {
            let pane = cx.new(|cx| SftpPane::new(handle, tab.endpoint(), window, cx));
            pane.update(cx, |pane, cx| pane.refresh(window, cx));
            tab.files = Some(pane);
        }
        tab.files_visible = !tab.files_visible;
        if tab.files_visible {
            tab.tunnels_visible = false;
            if let Some(pane) = &tab.files {
                window.focus(&pane.focus_handle(cx));
            }
        } else {
            self.focus_terminal(window, cx);
        }
        cx.notify();
    }
    pub(super) fn toggle_tunnels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.is_some() {
            return;
        }
        if let Some(tab) = self.tabs.get_mut(self.active) {
            if tab.tunnel_pane.is_none() {
                return;
            }
            tab.tunnels_visible = !tab.tunnels_visible;
            if tab.tunnels_visible {
                tab.files_visible = false;
            }
        }
        self.focus_terminal(window, cx);
        cx.notify();
    }
    pub(super) fn install_connection(
        &mut self,
        replace: Option<u64>,
        io: TerminalIo,
        title: String,
        profile_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let split = if replace.is_none() {
            self.pending_split.take()
        } else {
            None
        };
        let previous_focus = window.focused(cx);
        let preserve_focus = replace
            .and_then(|id| self.tabs.iter().find(|tab| tab.id == id))
            .is_some_and(|tab| {
                let pane_focused = match &tab.content {
                    TabContent::Connection(attempt) => attempt.focus.contains_focused(window, cx),
                    TabContent::Terminal { pane, .. } => pane.read(cx).contains_focused(window, cx),
                };
                !pane_focused
                    && !tab
                        .tunnel_pane
                        .as_ref()
                        .is_some_and(|pane| pane.focus_handle(cx).contains_focused(window, cx))
            });
        let remote = profile_id.is_some();
        let connection_identity = profile_id
            .as_ref()
            .and_then(|id| self.data.servers.iter().find(|s| &s.id == id))
            .map(Endpoint::from);
        let options = profile_id
            .as_ref()
            .and_then(|id| self.data.servers.iter().find(|s| &s.id == id))
            .map(|s| s.connection.clone())
            .unwrap_or_default();
        let sftp = io.sftp.clone();
        let tunnel_handle = io.tunnels.clone();
        let monitor = io.status.clone();
        let (io, zmodem, events) = with_zmodem(io)?;
        let pane = cx.new(|cx| TerminalPane::new(io, zmodem, events, window, cx));
        let pane_subscription = cx.subscribe_in(&pane, window, |this, _, _: &PaneExited, w, cx| {
            this.poll_connections(w, cx);
            cx.notify();
        });
        pane.update(cx, |pane, cx| {
            pane.apply_preferences(&self.preferences, cx);
            pane.set_input_enabled(self.panel.is_none(), cx);
        });
        let mut tunnel_subscription = None;
        let tunnel_pane = tunnel_handle.as_ref().map(|handle| {
            let pane =
                cx.new(|cx| TunnelPane::new(handle.clone(), options.tunnels.clone(), window, cx));
            if let Some(profile_id) = profile_id.clone() {
                let endpoint = connection_identity.clone();
                tunnel_subscription = Some(cx.subscribe_in(
                    &pane,
                    window,
                    move |this, _, event: &SaveTunnelRules, w, cx| {
                        if this.busy || this.master.is_none() {
                            this.error = Some("请等待当前保存完成后再保存隧道规则。".into());
                            cx.notify();
                            return;
                        }
                        let mut data = this.data.clone();
                        if let Some(profile) = data.servers.iter_mut().find(|s| s.id == profile_id)
                        {
                            if !endpoint.as_ref().is_some_and(|e| e.matches(profile)) {
                                this.error =
                                    Some("配置已指向其他服务器，无法从此会话保存规则。".into());
                                cx.notify();
                                return;
                            }
                            let rules = match event.merge(&profile.connection.tunnels) {
                                Ok(rules) => rules,
                                Err(error) => {
                                    this.error = Some(error.to_string());
                                    cx.notify();
                                    return;
                                }
                            };
                            profile.connection.tunnels = rules;
                            if let Err(error) = profile.validate() {
                                this.error = Some(error.to_string());
                                cx.notify();
                                return;
                            }
                            this.save_data(data, w, cx);
                        } else {
                            this.error = Some("原连接配置已移除，隧道规则未保存。".into());
                            cx.notify();
                        }
                    },
                ));
            }
            pane
        });
        if let Some(tunnels) = &tunnel_pane {
            tunnels.update(cx, |pane, cx| pane.start_saved_rules(window, cx));
        }
        let mut tab = Tab {
            connection_identity,
            sftp,
            tunnel_handle,
            tunnel_pane,
            _tunnel_subscription: tunnel_subscription,
            monitor,
            session_state: remote.then_some(SessionStatus::Connected),
            auto_reconnect: options.auto_reconnect,
            ..Tab::new(
                replace.unwrap_or(self.next_tab_id),
                title,
                profile_id,
                TabContent::Terminal {
                    pane,
                    _subscription: pane_subscription,
                },
            )
        };
        if let Some(id) = replace {
            let Some(index) = self.tabs.iter().position(|t| t.id == id) else {
                return Ok(());
            };
            tab.generation = self.tabs[index].generation.wrapping_add(1);
            tab.tunnels_visible = self.tabs[index].tunnels_visible;
            tab.files_visible = self.tabs[index].files_visible;
            if let (Some(files), Some(handle)) = (
                self.tabs[index]
                    .files
                    .clone()
                    .filter(|_| self.tabs[index].connection_identity == tab.connection_identity),
                tab.sftp.clone(),
            ) {
                files.update(cx, |files, cx| files.rebind_handle(handle, window, cx));
                tab.files = Some(files);
            } else if tab.files_visible {
                if let Some(handle) = tab.sftp.clone() {
                    let files = cx.new(|cx| SftpPane::new(handle, tab.endpoint(), window, cx));
                    files.update(cx, |p, cx| p.refresh(window, cx));
                    tab.files = Some(files);
                }
            }
            self.tabs[index] = tab;
        } else {
            self.insert_tab(tab, split, cx)?;
        }
        if !self.busy {
            self.status = if remote {
                "SSH 会话已连接 · 主机身份已验证"
            } else {
                "本地会话已就绪"
            }
            .into();
        }
        if preserve_focus {
            if let Some(focus) = previous_focus {
                window.focus(&focus);
            }
        } else if self.panel.is_none() {
            self.focus_terminal(window, cx);
        } else if let Some(field) = self.fields.first() {
            field.state.update(cx, |state, cx| state.focus(window, cx));
        } else {
            window.focus(&self.modal_focus);
        }
        Ok(())
    }

    pub(super) fn poll_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;
        let mut reconnect = Vec::new();
        for tab in &mut self.tabs {
            if let Some(monitor) = &tab.monitor {
                let state = monitor.state();
                if state != SessionStatus::Connected {
                    tab.monitor = None;
                    tab.session_state = Some(state.clone());
                    if let Some(files) = &tab.files {
                        files.update(cx, |p, cx| p.cancel(cx));
                    }
                    if matches!(state, SessionStatus::Disconnected { .. }) && tab.auto_reconnect {
                        tab.retry_at = Some(Instant::now() + reconnect_delay(0));
                    }
                    changed = true;
                }
            }
            if tab
                .retry_at
                .is_some_and(|deadline| deadline <= Instant::now())
                && !tab.reconnecting
                && tab.auto_reconnect
                && !self.busy
                && self.panel.is_none()
            {
                reconnect.push(tab.id);
            }
        }
        for id in reconnect {
            self.reconnect_tab(id, true, window, cx);
        }
        if changed {
            cx.notify();
        }
    }
    pub(super) fn reconnect_tab(
        &mut self,
        id: u64,
        automatic: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.master.is_none() || self.panel.is_some() {
            return;
        }
        let Some(index) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        if self.tabs[index].reconnecting {
            return;
        }
        if automatic && (!self.tabs[index].auto_reconnect || self.tabs[index].retry_count >= 5) {
            self.tabs[index].retry_at = None;
            return;
        }
        let profile_id = self.tabs[index].profile_id.clone();
        let Some(profile) = profile_id
            .as_ref()
            .and_then(|id| self.data.servers.iter().find(|s| &s.id == id))
        else {
            self.tabs[index].retry_at = None;
            self.tabs[index].reconnect_notice = Some("服务器配置已移除，无法重新连接。".into());
            cx.notify();
            return;
        };
        let target = Endpoint::from(profile);
        if !self.tabs[index]
            .connection_identity
            .as_ref()
            .is_some_and(|e| e.matches(profile))
        {
            let tab = &mut self.tabs[index];
            tab.retry_at = None;
            tab.reconnect_notice = Some(format!(
                "目标已从 {} 改为 {target}，已暂停重连。",
                tab.endpoint()
            ));
            if !automatic {
                let prompt = window.prompt(
                    PromptLevel::Warning,
                    "服务器目标已更改",
                    Some(&format!(
                        "原会话为 {}。要在新标签中连接 {target} 吗？已保存的自动隧道可能启动。",
                        tab.endpoint()
                    )),
                    &["取消", "新建连接"],
                    cx,
                );
                let profile_id = profile.id.clone();
                let epoch = self.epoch;
                cx.spawn_in(window, async move |this, cx| {
                    if let Ok(1) = prompt.await {
                        let _ = this.update_in(cx, |this, w, cx| {
                            if this.epoch == epoch
                                && this.tabs.iter().any(|t| t.id == id)
                                && this
                                    .data
                                    .servers
                                    .iter()
                                    .any(|p| p.id == profile_id && target.matches(p))
                            {
                                this.connect(&profile_id, w, cx);
                            }
                        });
                    }
                })
                .detach();
            }
            cx.notify();
            return;
        }
        let config = match ssh_config(profile) {
            Ok(config) => config,
            Err(error) => {
                self.tabs[index].retry_at = None;
                self.tabs[index].reconnect_notice = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let profile_name = profile.name.clone();
        let original_config = config.clone();
        let (cancel, cancelled) = flume::bounded(1);
        // Dropping the tab also drops this sole sender, cancelling an in-flight handshake.
        self.tabs[index].reconnect_cancel = Some(cancel);
        let tab = &mut self.tabs[index];
        tab.generation = tab.generation.wrapping_add(1);
        let generation = tab.generation;
        if !automatic {
            tab.retry_count = 0;
        }
        tab.retry_count += 1;
        tab.retry_at = None;
        tab.reconnecting = true;
        tab.reconnect_notice = Some(format!("正在重新连接（第 {} 次）…", tab.retry_count));
        let path = self.directory.join("known_hosts.json");
        let (tx, rx) = flume::bounded(1);
        std::thread::spawn(move || {
            let result = KnownHosts::load(path)
                .and_then(|known| {
                    connect_ssh_with_progress(config, known, 100, 30, cancelled, |_| {})
                        .map_err(|e| e.source)
                })
                .map_err(|e| {
                    let retryable = retryable_ssh_error(&e);
                    (e.to_string(), retryable)
                });
            let _ = tx.send(result);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(result) = rx.recv_async().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    let Some(index) = this
                        .tabs
                        .iter()
                        .position(|t| t.id == id && t.generation == generation)
                    else {
                        return;
                    };
                    this.tabs[index].reconnect_cancel = None;
                    this.tabs[index].reconnecting = false;
                    match result {
                        Ok(io) => {
                            if this
                                .data
                                .servers
                                .iter()
                                .find(|p| Some(&p.id) == profile_id.as_ref())
                                .and_then(|p| ssh_config(p).ok())
                                .as_ref()
                                != Some(&original_config)
                            {
                                this.tabs[index].reconnect_notice =
                                    Some("连接配置在重连期间已变化，请重新连接。".into());
                                cx.notify();
                                return;
                            }
                            let title = profile_name;
                            if let Err(error) =
                                this.install_connection(Some(id), io, title, profile_id, window, cx)
                            {
                                this.tabs[index].reconnect_notice = Some(error.to_string());
                            }
                        }
                        Err((error, retryable)) => {
                            let tab = &mut this.tabs[index];
                            tab.reconnect_notice = Some(format!("重连失败：{error}"));
                            if retryable && tab.auto_reconnect && tab.retry_count < 5 {
                                tab.retry_at =
                                    Some(Instant::now() + reconnect_delay(tab.retry_count));
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }
    pub(super) fn cancel_reconnect(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
            tab.stop_retry();
            tab.reconnect_notice = Some("已停止重连，可手动再试。".into());
        }
        cx.notify();
    }
    pub(super) fn toggle_auto_reconnect(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.master.is_none() {
            return;
        }
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return;
        };
        let mut data = self.data.clone();
        let Some(profile) = data.servers.iter_mut().find(|s| {
            Some(&s.id) == tab.profile_id.as_ref()
                && tab
                    .connection_identity
                    .as_ref()
                    .is_some_and(|target| target.matches(s))
        }) else {
            self.error = Some("原连接配置已移除或目标已更改，无法设置自动重连。".into());
            cx.notify();
            return;
        };
        profile.connection.auto_reconnect = !tab.auto_reconnect;
        if !profile.connection.auto_reconnect && (tab.reconnecting || tab.retry_at.is_some()) {
            tab.stop_retry();
            tab.reconnect_notice = Some("已停止重连，可手动再试。".into());
        }
        // Update the shared preference on every matching tab after persistence succeeds.
        self.save_data(data, window, cx);
        cx.notify();
    }
}
