use super::*;

// Only focused text inputs in ordinary forms can invoke a default action.
// Destructive confirmations and host trust always require their own button.
#[derive(Debug, PartialEq)]
enum Submit {
    Unlock,
    Server,
    Password,
}

fn submit_action(panel: Option<&Panel>, event: &InputEvent, busy: bool) -> Option<Submit> {
    if busy || !matches!(event, InputEvent::PressEnter { secondary: false }) {
        return None;
    }
    match panel? {
        Panel::Unlock => Some(Submit::Unlock),
        Panel::Server => Some(Submit::Server),
        Panel::ChangePassword => Some(Submit::Password),
        Panel::Delete | Panel::Settings => None,
    }
}

impl SyncSSH {
    pub(super) fn fail_field(
        &mut self,
        key: &'static str,
        message: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        self.field_error = Some((key, message.into()));
        if let Some(field) = self.fields.iter().find(|f| f.key == key) {
            field.state.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    fn add_field(
        &mut self,
        key: &'static str,
        label: &'static str,
        value: &str,
        masked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = value.to_owned();
        let state = cx.new(|cx| {
            let mut state = if matches!(key, "master" | "confirm" | "previous") {
                crate::ascii_password::state(window, cx)
                    .placeholder("仅限英文、数字、半角符号和空格")
            } else {
                InputState::new(window, cx)
                    .masked(masked)
                    .placeholder(match key {
                        "name" => "例如 开发服务器",
                        "host" => "例如 dev.example.com",
                        "user" => "例如 deploy",
                        "group" => "可选",
                        _ => "",
                    })
            };
            state.set_value(value, window, cx);
            state
        });
        cx.subscribe_in(
            &state,
            window,
            move |this, input, event: &InputEvent, w, cx| {
                if !this.fields.iter().any(|f| f.state == *input) {
                    return;
                }
                match submit_action(this.panel.as_ref(), event, this.busy) {
                    Some(Submit::Unlock) => this.unlock(w, cx),
                    Some(Submit::Server) => this.save_server(w, cx),
                    Some(Submit::Password) => this.change_password(w, cx),
                    None if matches!(event, InputEvent::Change)
                        && this.field_error.as_ref().is_some_and(|e| e.0 == key) =>
                    {
                        this.field_error = None;
                        cx.notify();
                    }
                    _ => {}
                }
            },
        )
        .detach();
        self.fields.push(Field { key, label, state });
    }
    pub(super) fn value(&self, key: &str, cx: &App) -> String {
        self.fields
            .iter()
            .find(|f| f.key == key)
            .map(|f| f.state.read(cx).value().to_string())
            .unwrap_or_default()
    }
    pub(super) fn optional(&self, key: &str, cx: &App) -> Option<String> {
        let value = self.value(key, cx);
        (!value.is_empty()).then_some(value)
    }
    fn open_backup_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_panel(Panel::Settings, window, cx);
        if let Some(settings) = &self.settings_pane {
            settings.update(cx, |pane, cx| pane.show_backup(window, cx));
        }
    }

    pub(super) fn vault_label(&self) -> &'static str {
        if self.master.is_some() {
            "凭据库已解锁"
        } else if self.vault.can_create() {
            "尚未创建凭据库"
        } else if !self.vault.exists() {
            "凭据库文件不可用"
        } else {
            "凭据库已锁定"
        }
    }

    fn leave_settings(
        &mut self,
        action: Option<SettingsAction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(settings) = self.settings_pane.clone() else {
            return;
        };
        if self.busy {
            return;
        }
        let dirty = settings.read(cx).read_preferences(cx).ok().as_ref() != Some(&self.preferences);
        if !dirty || (matches!(action, Some(SettingsAction::ToggleVault)) && self.master.is_some())
        {
            self.finish_settings(action, window, cx);
            return;
        }
        let choice = window.prompt(
            PromptLevel::Warning,
            "个性化设置尚未保存",
            Some("继续编辑可保留当前草稿。放弃后将使用上次保存的设置。"),
            &["继续编辑", "放弃更改"],
            cx,
        );
        let settings = settings.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(1) = choice.await {
                let _ = this.update_in(cx, |this, w, cx| {
                    if this
                        .settings_pane
                        .as_ref()
                        .is_some_and(|s| Some(s) == settings.upgrade().as_ref())
                    {
                        this.finish_settings(action, w, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn finish_settings(
        &mut self,
        action: Option<SettingsAction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(action) = action {
            self.settings_action(action, window, cx);
        } else {
            self.close_panel(window, cx);
        }
    }

    fn settings_action(
        &mut self,
        action: SettingsAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_panel(window, cx);
        match action {
            SettingsAction::ChangePassword => self.open_panel(Panel::ChangePassword, window, cx),
            SettingsAction::ToggleVault => {
                if self.master.is_some() {
                    self.lock(window, cx)
                } else {
                    self.open_panel(Panel::Unlock, window, cx)
                }
            }
            SettingsAction::Zmodem => {
                if let Some(pane) = self.tabs.get(self.active).and_then(Tab::terminal) {
                    pane.update(cx, |pane, cx| pane.toggle_zmodem_help(cx));
                }
            }
            SettingsAction::Sftp => self.toggle_sftp(window, cx),
            SettingsAction::Tunnels => self.toggle_tunnels(window, cx),
            SettingsAction::AutoReconnect => {
                if let Some(id) = self.tabs.get(self.active).map(|tab| tab.id) {
                    self.toggle_auto_reconnect(id, window, cx);
                }
            }
        }
    }

    pub(super) fn open_panel(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let last_status = self.error.clone().unwrap_or_else(|| self.status.clone());
        self.settings_pane = None;
        self._settings_subscription = None;
        self.backup_pane = None;
        self._backup_subscription = None;
        self.restore = None;
        self.field_error = None;
        self.fields.clear();
        self.error = None;
        match &panel {
            Panel::Settings => {
                let tab = self
                    .tabs
                    .get(self.active)
                    .filter(|tab| tab.terminal().is_some());
                let context = SettingsContext {
                    vault_label: self.vault_label(),
                    unlocked: self.master.is_some(),
                    has_terminal: tab.is_some(),
                    has_sftp: tab.is_some_and(|tab| tab.sftp.is_some()),
                    has_tunnels: tab.is_some_and(|tab| tab.tunnel_handle.is_some()),
                    auto_reconnect: tab.filter(|tab| tab.remote).map(|tab| tab.auto_reconnect),
                    status: last_status,
                };
                let pane =
                    cx.new(|cx| SettingsPane::new(self.preferences.clone(), context, window, cx));
                self._settings_subscription = Some(cx.subscribe_in(
                    &pane,
                    window,
                    |this, pane, event: &SettingsEvent, window, cx| match event {
                        SettingsEvent::ShowBackup => {
                            let backup = cx.new(|cx| {
                                BackupPane::new(
                                    &this.data,
                                    this.master.is_some(),
                                    this.vault.path().to_owned(),
                                    this.vault.can_create(),
                                    window,
                                    cx,
                                )
                            });
                            this._backup_subscription = Some(cx.subscribe_in(
                                &backup,
                                window,
                                |this, _, event: &BackupEvent, window, cx| {
                                    this.backup_event(event, window, cx)
                                },
                            ));
                            this.backup_pane = Some(backup.clone());
                            pane.update(cx, |pane, cx| pane.attach_backup(backup, cx));
                        }
                        SettingsEvent::Close => this.leave_settings(None, window, cx),
                        SettingsEvent::Action(action) => {
                            this.leave_settings(Some(*action), window, cx)
                        }
                        SettingsEvent::Apply(preferences) => {
                            if let Err(error) = preferences.save(&this.directory) {
                                pane.update(cx, |pane, cx| pane.set_error(error.to_string(), cx));
                                return;
                            }
                            this.preferences = preferences.clone();
                            this.preferences_from_disk = true;
                            crate::appearance::apply(preferences.theme, window, cx);
                            for tab in &this.tabs {
                                if let Some(pane) = tab.terminal() {
                                    pane.update(cx, |pane, cx| {
                                        pane.apply_preferences(preferences, cx)
                                    });
                                }
                            }
                            this.status = "个性化设置已保存并应用".into();
                            this.close_panel(window, cx);
                            cx.refresh_windows();
                        }
                    },
                ));
                self.settings_pane = Some(pane);
            }
            Panel::Unlock => {
                if self.vault.can_create() || self.vault.exists() {
                    self.add_field(
                        "master",
                        if self.vault.can_create() {
                            "主密码（至少 12 个字符）"
                        } else {
                            "主密码"
                        },
                        "",
                        true,
                        window,
                        cx,
                    );
                    if self.vault.can_create() {
                        self.add_field("confirm", "再次输入主密码", "", true, window, cx);
                    }
                }
            }
            Panel::Server => {
                let existing = self
                    .edit_id
                    .as_ref()
                    .and_then(|id| self.data.servers.iter().find(|s| &s.id == id))
                    .map(|s| {
                        (
                            s.name.clone(),
                            s.host.clone(),
                            s.port,
                            s.username.clone(),
                            s.group.clone(),
                        )
                    });
                self.add_field(
                    "name",
                    "名称",
                    existing.as_ref().map(|s| s.0.as_str()).unwrap_or(""),
                    false,
                    window,
                    cx,
                );
                self.add_field(
                    "group",
                    "分组",
                    existing.as_ref().map(|s| s.4.as_str()).unwrap_or(""),
                    false,
                    window,
                    cx,
                );
                self.add_field(
                    "host",
                    "主机地址",
                    existing.as_ref().map(|s| s.1.as_str()).unwrap_or(""),
                    false,
                    window,
                    cx,
                );
                self.add_field(
                    "port",
                    "端口",
                    &existing.as_ref().map(|s| s.2).unwrap_or(22).to_string(),
                    false,
                    window,
                    cx,
                );
                self.add_field(
                    "user",
                    "用户名",
                    existing.as_ref().map(|s| s.3.as_str()).unwrap_or(""),
                    false,
                    window,
                    cx,
                );
                self.add_field(
                    "password",
                    if existing.is_some() {
                        "SSH 密码（编辑时留空保留原值）"
                    } else {
                        "SSH 密码"
                    },
                    "",
                    true,
                    window,
                    cx,
                );
                self.add_field(
                    "keypath",
                    if existing.is_some() {
                        "私钥文件（编辑时留空保留）"
                    } else {
                        "私钥文件"
                    },
                    "",
                    false,
                    window,
                    cx,
                );
                self.add_field(
                    "passphrase",
                    if existing.is_some() {
                        "私钥口令（可选，留空保留）"
                    } else {
                        "私钥口令（可选）"
                    },
                    "",
                    true,
                    window,
                    cx,
                );
                self.add_field(
                    "certpath",
                    if existing.is_some() {
                        "OpenSSH 证书文件（可选，留空保留）"
                    } else {
                        "OpenSSH 证书文件（可选）"
                    },
                    "",
                    false,
                    window,
                    cx,
                );
            }
            Panel::ChangePassword => {
                self.add_field("master", "新主密码（至少 12 个字符）", "", true, window, cx);
                self.add_field("confirm", "再次输入新主密码", "", true, window, cx);
                self.add_field(
                    "previous",
                    "恢复副本主密码（与当前不同才填写）",
                    "",
                    true,
                    window,
                    cx,
                );
            }
            _ => {}
        }
        for pane in self.tabs.iter().filter_map(Tab::terminal) {
            pane.update(cx, |pane, cx| pane.set_input_enabled(false, cx));
        }
        self.panel = Some(panel);
        if let Some(settings) = &self.settings_pane {
            settings.update(cx, |pane, cx| pane.focus_first(window, cx));
        } else if let Some(field) = self.fields.first() {
            field.state.update(cx, |state, cx| state.focus(window, cx));
        } else {
            window.focus(&self.modal_focus);
        }
        cx.notify();
    }

    pub(super) fn new_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.pending_split = None;
        self.spawn_local(window, cx);
    }
    pub(super) fn spawn_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.job(
            "正在启动本地 Shell…",
            || Ok(Outcome::LocalShell(local_shell(100, 30)?)),
            window,
            cx,
        );
    }
    pub(super) fn edit_server(
        &mut self,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.master.is_none() {
            self.open_panel(Panel::Unlock, window, cx);
            return;
        }
        self.edit_id = id;
        self.clear_passphrase = false;
        self.clear_certificate = false;
        self.auth = self
            .edit_id
            .as_ref()
            .and_then(|id| self.data.servers.iter().find(|s| &s.id == id))
            .map(|s| match &s.credential {
                Credential::Password { .. } => 0,
                Credential::PrivateKey { .. } => 1,
                Credential::Agent => 1,
            })
            .unwrap_or(0);
        self.open_panel(Panel::Server, window, cx);
    }
    fn save_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let name = self.value("name", cx).trim().to_owned();
        let host = self.value("host", cx).trim().to_owned();
        let username = self.value("user", cx).trim().to_owned();
        let port = self.value("port", cx);
        let group = self.value("group", cx).trim().to_owned();
        if let Err((key, reason)) = validate_address(&name, &host, &port, &username, &group) {
            self.fail_field(key, reason, window, cx);
            return;
        }
        let keypath = self.optional("keypath", cx).filter(|_| self.auth == 1);
        let certpath = self
            .optional("certpath", cx)
            .filter(|_| self.auth == 1 && !self.clear_certificate);
        let result: Result<ServerProfile> = (|| {
            let old = self
                .edit_id
                .as_ref()
                .and_then(|id| self.data.servers.iter().find(|s| &s.id == id));
            let credential = match self.auth {
                0 => {
                    let mut password = self.value("password", cx);
                    if password.is_empty() {
                        if let Some(ServerProfile {
                            credential: Credential::Password { password: saved },
                            ..
                        }) = old
                        {
                            password = saved.clone();
                        }
                    }
                    ensure!(
                        !password.is_empty() && password.len() <= 65536,
                        "请输入 SSH 密码（最多 65536 字节）"
                    );
                    Credential::Password { password }
                }
                1 => {
                    let old_key = old.and_then(|s| match &s.credential {
                        Credential::PrivateKey {
                            pem,
                            passphrase,
                            certificate,
                        } => Some((pem, passphrase, certificate)),
                        _ => None,
                    });
                    let keypath = self.value("keypath", cx);
                    let pem = if keypath.is_empty() {
                        old_key
                            .as_ref()
                            .map(|v| v.0.clone())
                            .context("请选择私钥文件")?
                    } else {
                        String::new() // Resolved on the vault worker before validation.
                    };
                    let passphrase = if self.clear_passphrase {
                        None
                    } else {
                        self.optional("passphrase", cx).or_else(|| {
                            if keypath.is_empty() {
                                old_key.as_ref().and_then(|v| v.1.clone())
                            } else {
                                None
                            }
                        })
                    };
                    let certificate = if self.clear_certificate {
                        None
                    } else {
                        match self.optional("certpath", cx) {
                            Some(_) => None,
                            None => {
                                if keypath.is_empty() {
                                    old_key.and_then(|v| v.2.clone())
                                } else {
                                    None
                                }
                            }
                        }
                    };
                    Credential::PrivateKey {
                        pem,
                        passphrase,
                        certificate,
                    }
                }
                _ => bail!("请选择密码或私钥 / 证书认证"),
            };
            let profile = ServerProfile {
                id: self
                    .edit_id
                    .clone()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                name,
                host,
                port: port.trim().parse().context("端口需要是 1–65535 的整数")?,
                username,
                group,
                credential,
                connection: self
                    .edit_id
                    .as_ref()
                    .and_then(|id| self.data.servers.iter().find(|s| &s.id == id))
                    .map(|s| s.connection.clone())
                    .unwrap_or_default(),
            };
            Ok(profile)
        })();
        match result {
            Ok(profile) => {
                let Some(password) = self.master.clone() else {
                    return;
                };
                let store = self.vault.clone();
                let mut data = self.data.clone();
                self.job(
                    "正在校验并加密保存…",
                    move || {
                        let mut profile = profile;
                        if let Credential::PrivateKey {
                            pem, certificate, ..
                        } = &mut profile.credential
                        {
                            if let Some(path) = keypath {
                                *pem = read_secret_file(&path)
                                    .and_then(|key| {
                                        ensure!(
                                            key.contains("PRIVATE KEY-----"),
                                            "请选择 PEM 或 OpenSSH 格式的私钥"
                                        );
                                        Ok(key)
                                    })
                                    .context(InvalidFile("keypath"))?;
                            }
                            if let Some(path) = certpath {
                                *certificate =
                                    Some(read_secret_file(&path).context(InvalidFile("certpath"))?);
                            }
                        }
                        profile.validate()?;
                        if let Some(index) = data.servers.iter().position(|s| s.id == profile.id) {
                            data.servers[index] = profile;
                        } else {
                            data.servers.push(profile);
                        }
                        data.validate()?;
                        save_snapshot(store, password, data)
                    },
                    window,
                    cx,
                );
            }
            Err(error) => self.fail_field(
                if self.auth == 0 {
                    "password"
                } else {
                    "keypath"
                },
                error.to_string(),
                window,
                cx,
            ),
        }
    }
    fn choose_credential_file(
        &mut self,
        key: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.panel != Some(Panel::Server) || self.auth != 1 {
            return;
        }
        let Some(field) = self
            .fields
            .iter()
            .find(|field| field.key == key)
            .map(|field| field.state.clone())
        else {
            return;
        };
        let title = if key == "keypath" {
            "选择 SSH 私钥文件"
        } else {
            "选择 OpenSSH 用户证书文件"
        };
        let epoch = self.epoch;
        self.busy = true;
        self.error = None;
        self.status = title.into();
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            // Private keys often have no extension (for example id_ed25519).
            prompt: Some(title.into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = prompt.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.epoch != epoch {
                    return;
                }
                this.busy = false;
                // Never apply a delayed picker result to a different connection form.
                if this.panel != Some(Panel::Server)
                    || !this
                        .fields
                        .iter()
                        .any(|current| current.key == key && current.state == field)
                {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            if let Some(value) = path.to_str() {
                                field.update(cx, |state, cx| {
                                    state.set_value(value.to_owned(), window, cx);
                                    state.focus(window, cx);
                                });
                                this.status = if key == "keypath" {
                                    "已选择 SSH 私钥文件"
                                } else {
                                    "已选择 OpenSSH 证书文件"
                                }
                                .into();
                            } else {
                                this.error =
                                    Some("所选文件路径无法表示为 UTF-8，请使用其他文件位置".into());
                            }
                        }
                    }
                    Ok(Ok(None)) => {} // Cancellation preserves the existing field value.
                    Ok(Err(error)) => this.error = Some(format!("无法选择文件：{error}")),
                    Err(_) => this.error = Some("文件选择窗口未返回结果，请重试".into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn cycle_modal(&mut self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(settings) = &self.settings_pane {
            settings.update(cx, |pane, cx| pane.cycle_focus(backwards, window, cx));
            return;
        }
        if backwards {
            window.focus_prev();
        } else {
            window.focus_next();
        }
        if !self.modal_focus.contains_focused(window, cx) {
            if backwards {
                self.modal_end.focus(window);
                window.focus_prev();
            } else {
                self.modal_focus.focus(window);
                window.focus_next();
            }
        }
    }

    fn settings_view(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(pane) = &self.settings_pane else {
            return div().into_any_element();
        };
        div()
            .occlude()
            .track_focus(&self.modal_focus)
            .key_context("SyncSSHModal")
            .on_action(cx.listener(|this, _: &ModalNext, w, cx| this.cycle_modal(false, w, cx)))
            .on_action(cx.listener(|this, _: &ModalPrevious, w, cx| this.cycle_modal(true, w, cx)))
            .on_action(cx.listener(|this, _: &ModalClose, w, cx| this.leave_settings(None, w, cx)))
            .absolute()
            .inset_0()
            .bg(rgba(0x030811b0))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w((window.viewport_size().width - px(48.)).min(px(960.)))
                    .h((window.viewport_size().height - px(48.)).min(px(780.)))
                    .rounded_xl()
                    .overflow_hidden()
                    .shadow_lg()
                    .child(pane.clone()),
            )
            .into_any_element()
    }

    pub(super) fn panel_view(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = crate::appearance::palette(cx);
        let Some(panel) = &self.panel else {
            return div().into_any_element();
        };
        let (eyebrow, title, description) = match panel {
            Panel::Settings => return self.settings_view(window, cx),
            Panel::Unlock => (
                "YOUR KEYS. YOUR CONTROL.",
                if self.vault.can_create() {
                    "创建你的加密凭据库"
                } else if self.vault.exists() {
                    "欢迎回来"
                } else {
                    "凭据库文件不可用"
                },
                if self.vault.can_create() {
                    "主密码保护 SSH 密码、私钥与备份。请妥善保管，遗忘后无法找回。"
                } else if !self.vault.exists() {
                    "请连接原存储设备，或打开本地或云端备份，恢复到新文件。"
                } else {
                    "输入主密码访问已保存的服务器和凭据。主密码不会保存或上传。"
                },
            ),
            Panel::Server => (
                "CONNECTION DETAILS",
                if self.edit_id.is_some() {
                    "编辑服务器"
                } else {
                    "添加 SSH 服务器"
                },
                "凭据仅在内存中解密，保存后由主密码保护。",
            ),
            Panel::ChangePassword => (
                "ROTATE YOUR MASTER PASSWORD",
                "更换主密码",
                "重新加密本地凭据库。本地恢复副本也会重新加密；已有云端快照仍需旧密码解密。",
            ),
            Panel::Delete => (
                "REMOVE CONNECTION",
                "删除这台服务器？",
                "此操作会删除本机保存的连接与凭据，已有云端快照不会被删除。",
            ),
        };
        let mut content = column()
            .flex_shrink_0()
            .min_w_0()
            .gap_3()
            .p_5()
            .child(
                row()
                    .justify_between()
                    .child(palette.text(eyebrow, MINT, 10.))
                    .child(
                        Button::new("dismiss-panel")
                            .ghost()
                            .xsmall()
                            .label("关闭")
                            .on_click(cx.listener(|this, _, w, cx| this.close_panel(w, cx))),
                    ),
            )
            .child(palette.text(title, 0xf1f7ff, 25.))
            .child(palette.text(description, MUTED, 13.));
        let mut form = column().gap_3().min_w_0().flex_shrink_0();
        let mut left_field = None;
        for field in &self.fields {
            if *panel == Panel::Server && field.key == "password" {
                let mut methods = row().gap_4();
                for (index, label) in ["密码", "私钥 / 证书"].into_iter().enumerate() {
                    methods = methods.child(
                        Radio::new(("auth-method", index))
                            .label(label)
                            .checked(self.auth == index)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.auth = index;
                                this.field_error = None;
                                if let Some(field) = this.fields.iter().find(|field| {
                                    field.key == if index == 0 { "password" } else { "keypath" }
                                }) {
                                    field.state.update(cx, |state, cx| state.focus(window, cx));
                                }
                                cx.notify();
                            })),
                    );
                }
                form = form.child(
                    column()
                        .gap_2()
                        .child(palette.text("认证方法", 0xb6c5db, 11.))
                        .child(methods),
                );
            }
            if *panel == Panel::Server
                && ((field.key == "password" && self.auth != 0)
                    || (["keypath", "passphrase", "certpath"].contains(&field.key)
                        && self.auth != 1))
            {
                continue;
            }
            let input = column()
                .min_w_0()
                .gap_1()
                .child(
                    palette
                        .text(field.label, 0xb6c5db, 11.)
                        .whitespace_normal()
                        .line_height(px(16.)),
                )
                .child(if matches!(field.key, "master" | "confirm" | "previous") {
                    crate::ascii_password::input(&field.state, self.busy, false)
                } else if matches!(field.key, "keypath" | "certpath") {
                    let key = field.key;
                    row()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&field.state).disabled(self.busy)),
                        )
                        .child(
                            Button::new(if key == "keypath" {
                                "choose-private-key"
                            } else {
                                "choose-ssh-certificate"
                            })
                            .label("选择文件…")
                            .disabled(self.busy)
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.choose_credential_file(key, window, cx)
                                },
                            )),
                        )
                        .into_any_element()
                } else {
                    Input::new(&field.state)
                        .disabled(self.busy)
                        .into_any_element()
                })
                .when_some(
                    self.field_error.as_ref().filter(|e| e.0 == field.key),
                    |node, (_, msg)| node.child(palette.text(msg.clone(), 0xffb2bd, 12.)),
                );
            if matches!(field.key, "name" | "host") {
                left_field = Some(input.flex_1());
            } else if let Some(left) = left_field.take() {
                form = form.child(
                    row()
                        .gap_3()
                        .items_start()
                        .child(left)
                        .child(input.w(px(if field.key == "port" { 125. } else { 200. }))),
                );
            } else {
                form = form.child(input);
            }
        }
        content = content.child(form);
        if *panel == Panel::Server && self.auth == 1 && self.edit_id.is_some() {
            content = content.child(
                row()
                    .gap_2()
                    .child(
                        Button::new("clear-key-pass")
                            .ghost()
                            .small()
                            .label(if self.clear_passphrase {
                                "☑ 清除旧私钥口令"
                            } else {
                                "☐ 清除旧私钥口令"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_passphrase = !this.clear_passphrase;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("clear-key-cert")
                            .ghost()
                            .small()
                            .label(if self.clear_certificate {
                                "☑ 移除旧证书"
                            } else {
                                "☐ 移除旧证书"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_certificate = !this.clear_certificate;
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(error) = &self.error {
            content = content.child(
                div()
                    .p_3()
                    .rounded_lg()
                    .bg(palette.color(0x3b202b))
                    .child(palette.text(error.clone(), 0xffb2bd, 12.)),
            );
        }
        if self.busy {
            content = content.child(palette.text("◌  正在处理，请稍候…", MINT, 12.));
        }
        let actions = match panel {
            Panel::Settings => row(),
            Panel::Unlock => row()
                .gap_3()
                .child(
                    Button::new("unlock-submit")
                        .primary()
                        .disabled(self.busy || (!self.vault.can_create() && !self.vault.exists()))
                        .label(if !self.vault.can_create() {
                            "解锁"
                        } else {
                            "创建凭据库"
                        })
                        .on_click(cx.listener(|this, _, w, cx| this.unlock(w, cx))),
                )
                .child(
                    Button::new("unlock-restore")
                        .ghost()
                        .label("打开本地或云端备份")
                        .on_click(cx.listener(|this, _, w, cx| this.open_backup_settings(w, cx))),
                )
                .child(
                    Button::new("skip-vault")
                        .ghost()
                        .label("仅使用本地终端")
                        .on_click(cx.listener(|this, _, w, cx| this.close_panel(w, cx))),
                ),
            Panel::Server => row()
                .gap_3()
                .child(
                    Button::new("save-server")
                        .primary()
                        .label("加密保存")
                        .on_click(cx.listener(|this, _, w, cx| this.save_server(w, cx))),
                )
                .when(self.edit_id.is_some(), |r| {
                    r.child(
                        Button::new("delete-server")
                            .ghost()
                            .label("删除连接")
                            .on_click(
                                cx.listener(|this, _, w, cx| this.open_panel(Panel::Delete, w, cx)),
                            ),
                    )
                }),
            Panel::ChangePassword => row().child(
                Button::new("change-password")
                    .primary()
                    .label("使用新密码重新加密")
                    .on_click(cx.listener(|this, _, w, cx| this.change_password(w, cx))),
            ),
            Panel::Delete => row().child(
                Button::new("confirm-delete")
                    .primary()
                    .label("确认删除")
                    .on_click(cx.listener(|this, _, w, cx| {
                        let mut data = this.data.clone();
                        data.servers
                            .retain(|s| Some(&s.id) != this.edit_id.as_ref());
                        this.save_data(data, w, cx);
                    })),
            ),
        };
        div()
            .occlude()
            .track_focus(&self.modal_focus)
            .key_context("SyncSSHModal")
            .on_action(cx.listener(|this, _: &ModalNext, w, cx| this.cycle_modal(false, w, cx)))
            .on_action(cx.listener(|this, _: &ModalPrevious, w, cx| this.cycle_modal(true, w, cx)))
            .on_action(cx.listener(|this, _: &ModalClose, w, cx| this.close_panel(w, cx)))
            .tab_group()
            .tab_index(0)
            .tab_stop(false)
            .absolute()
            .inset_0()
            .bg(rgba(0x030811d9))
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                column()
                    .id("modal-card")
                    .occlude()
                    .w(px(640.))
                    .max_w_full()
                    .max_h((window.viewport_size().height - px(48.)).max(px(200.)))
                    .min_h_0()
                    .overflow_hidden()
                    .bg(palette.color(PANEL))
                    .border_1()
                    .border_color(palette.color(0x30445f))
                    .rounded_xl()
                    .shadow_lg()
                    .child(
                        column()
                            .id(SharedString::from(format!("modal-scroll-{eyebrow}")))
                            .min_h_0()
                            .flex_1()
                            .overflow_y_scroll()
                            .child(content),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_5()
                            .py_4()
                            .border_t_1()
                            .border_color(palette.color(LINE))
                            .child(actions),
                    )
                    .child(
                        div()
                            .track_focus(&self.modal_end)
                            .tab_index(isize::MAX)
                            .tab_stop(false)
                            .h(px(0.)),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{submit_action, InputEvent, Panel, Submit};
    #[test]
    fn enter_submits_enabled_forms_only() {
        let enter = InputEvent::PressEnter { secondary: false };
        assert_eq!(
            submit_action(Some(&Panel::Server), &enter, false),
            Some(Submit::Server)
        );
        assert_eq!(
            submit_action(Some(&Panel::Unlock), &enter, false),
            Some(Submit::Unlock)
        );
        assert_eq!(
            submit_action(Some(&Panel::ChangePassword), &enter, false),
            Some(Submit::Password)
        );
        assert_eq!(submit_action(Some(&Panel::Server), &enter, true), None);
        assert_eq!(submit_action(Some(&Panel::Delete), &enter, false), None);
        assert_eq!(submit_action(Some(&Panel::Settings), &enter, false), None);
        assert_eq!(
            submit_action(
                Some(&Panel::Server),
                &InputEvent::PressEnter { secondary: true },
                false
            ),
            None
        );
    }
}
