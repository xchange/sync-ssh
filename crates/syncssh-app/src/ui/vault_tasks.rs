use super::*;

impl SyncSSH {
    pub(super) fn job(
        &mut self,
        label: &str,
        work: impl FnOnce() -> Result<Outcome> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        let epoch = self.epoch;
        self.busy = true;
        if let Some(settings) = &self.settings_pane {
            settings.update(cx, |pane, cx| pane.set_busy(true, cx));
        }
        if let Some(backup) = &self.backup_pane {
            backup.update(cx, |pane, cx| pane.set_busy(true, cx));
        }
        self.error = None;
        self.status_warning = false;
        self.status = label.into();
        cx.notify();
        let (tx, rx) = flume::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(result) = rx.recv_async().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    // A completed job must never repopulate a locked or replaced vault.
                    if this.epoch != epoch {
                        return;
                    }
                    this.busy = false;
                    if let Some(settings) = &this.settings_pane {
                        settings.update(cx, |pane, cx| pane.set_busy(false, cx));
                    }
                    if let Some(backup) = &this.backup_pane {
                        backup.update(cx, |pane, cx| pane.set_busy(false, cx));
                    }
                    // Switching the remembered location is a commit, not preparation.
                    // Do it after validating the epoch, before dropping any live session.
                    let result = result.and_then(|outcome| {
                        if let Outcome::LocalMoved(store) | Outcome::Restored(_, _, Some(store)) =
                            &outcome
                        {
                            crate::local_vault::remember(&this.directory, store)?;
                        }
                        Ok(outcome)
                    });
                    match result {
                        Ok(Outcome::Unlocked(data, password))
                        | Ok(Outcome::PasswordChanged(data, password)) => {
                            this.save_seq = this.save_seq.wrapping_add(1);
                            this.vault.require_existing();
                            this.master = Some(password);
                            if !this.preferences_from_disk {
                                this.preferences.effects = Effects {
                                    input: data.effects_enabled,
                                    mouse: data.effects_enabled,
                                };
                                if this.preferences.save(&this.directory).is_ok() {
                                    this.preferences_from_disk = true;
                                }
                            }
                            this.data = data;
                            this.apply_effects(cx);
                            this.status = "凭据库已解锁 · 所有本地凭据均加密保存".into();
                            this.close_panel(window, cx);
                            if let Err(error) =
                                crate::local_vault::remember(&this.directory, &this.vault)
                            {
                                this.status_warning = true;
                                this.status = format!("凭据库已解锁，但位置配置未能保存：{error}");
                            }
                        }
                        Ok(Outcome::Saved(data, snapshot)) => {
                            this.data = data;
                            this.sync_saved_sessions(cx);
                            this.save_seq = this.save_seq.wrapping_add(1);
                            this.status = "已加密保存到本地".into();
                            this.close_panel(window, cx);
                            if let Some(snapshot) = snapshot {
                                this.start_automatic_backup(snapshot, window, cx);
                            }
                        }
                        Ok(Outcome::BackupSaved(data, provider, report)) => {
                            this.backup_saved(data, provider, report, window, cx);
                        }
                        Ok(Outcome::Snapshots(provider, snapshots)) => {
                            this.snapshots_loaded(provider, snapshots, cx);
                        }
                        Ok(Outcome::LocalMoved(store)) => {
                            this.save_seq = this.save_seq.wrapping_add(1);
                            this.vault = store;
                            this.status = format!(
                                "凭据库已保存到 {}，后续修改会持续更新此文件。",
                                this.vault.path().display()
                            );
                            if let Some(backup) = &this.backup_pane {
                                backup.update(cx, |pane, cx| {
                                    pane.set_local_path(this.vault.path().to_owned(), cx);
                                    pane.finish(
                                        BackupProvider::Local,
                                        this.status.clone(),
                                        None,
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }
                        Ok(Outcome::Restored(data, password, store)) => {
                            this.invalidate_vault_jobs(window, cx);
                            this.cancel_remote_transfers(cx);
                            this.tabs.retain(|tab| !tab.remote);
                            this.active = 0;
                            this.prune_workspaces();
                            this.pending_split = None;
                            let switched = store.is_some();
                            if let Some(store) = store {
                                this.vault = store;
                            }
                            this.vault.require_existing();
                            this.master = Some(password);
                            if !this.preferences_from_disk {
                                this.preferences.effects = Effects {
                                    input: data.effects_enabled,
                                    mouse: data.effects_enabled,
                                };
                                if this.preferences.save(&this.directory).is_ok() {
                                    this.preferences_from_disk = true;
                                }
                            }
                            this.data = data;
                            this.apply_effects(cx);
                            this.status = if switched {
                                "已切换凭据库并解锁"
                            } else {
                                "备份已恢复，凭据库已解锁"
                            }
                            .into();
                            if let Some(backup) = &this.backup_pane {
                                backup.update(cx, |pane, cx| {
                                    pane.set_local_path(this.vault.path().to_owned(), cx);
                                    pane.restored(&this.data, window, cx);
                                });
                            }
                            if let Some(settings) = &this.settings_pane {
                                settings.update(cx, |pane, cx| pane.set_unlocked(cx));
                            }
                            if !switched {
                                if let Err(error) =
                                    crate::local_vault::remember(&this.directory, &this.vault)
                                {
                                    this.status_warning = true;
                                    this.status =
                                        format!("备份已恢复，但位置配置未能保存：{error}");
                                }
                            }
                        }
                        Ok(Outcome::LocalShell(io)) => {
                            if let Err(error) = this.install_connection(
                                None,
                                io,
                                "本地 Shell".into(),
                                None,
                                window,
                                cx,
                            ) {
                                this.status = "终端初始化失败".into();
                                this.error = Some(error.to_string());
                            }
                        }
                        Ok(Outcome::RestoreReady(pending)) => {
                            this.restore_ready(pending, window, cx);
                        }
                        Err(error) => {
                            this.pending_split = None;
                            this.status = "操作未完成".into();
                            if let Some(InvalidFile(key)) = error.downcast_ref::<InvalidFile>() {
                                this.fail_field(key, format!("{error:#}"), window, cx);
                                return;
                            }
                            if let Some(backup) = &this.backup_pane {
                                backup.update(cx, |pane, cx| pane.fail(error.to_string(), cx));
                            } else {
                                this.error = Some(error.to_string());
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
    fn sync_saved_sessions(&mut self, cx: &mut Context<Self>) {
        for tab in self.tabs.iter_mut().filter(|t| t.remote) {
            let profile = self
                .data
                .servers
                .iter()
                .find(|s| Some(&s.id) == tab.profile_id.as_ref());
            let Some(bound) = &tab.connection_identity else {
                continue;
            };
            let Some(profile) = profile.filter(|s| bound.matches(s)) else {
                let reason = match profile {
                    Some(next) => format!(
                        "配置目标从 {bound} 改为 {}，原会话已暂停重连。",
                        Endpoint::from(next)
                    ),
                    None => "原连接配置已移除，已停止重连。".to_string(),
                };
                tab.stop_retry();
                tab.auto_reconnect = false;
                tab.reconnect_notice = Some(reason);
                continue;
            };
            if let Some(pane) = &tab.tunnel_pane {
                pane.update(cx, |pane, cx| pane.saved(&profile.connection.tunnels, cx));
            }
            let enabled = profile.connection.auto_reconnect;
            if tab.auto_reconnect != enabled {
                tab.auto_reconnect = enabled;
                if !enabled {
                    tab.stop_retry();
                } else if matches!(tab.session_state, Some(SessionStatus::Disconnected { .. }))
                    && !tab.reconnecting
                {
                    tab.retry_count = 0;
                    tab.retry_at = Some(Instant::now() + reconnect_delay(0));
                }
            }
        }
    }

    pub(super) fn unlock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || (!self.vault.can_create() && !self.vault.exists()) {
            return;
        }
        let password = Zeroizing::new(self.value("master", cx));
        if self.vault.can_create()
            && (password.chars().count() < 12 || password.as_str() != self.value("confirm", cx))
        {
            if password.len() < 12 {
                self.fail_field("master", "主密码至少需要 12 个字符", window, cx);
            } else {
                self.fail_field("confirm", "两次输入的主密码不一致", window, cx);
            }
            return;
        }
        let path = self.vault.clone();
        self.job(
            "正在派生加密密钥并解锁…",
            move || {
                let store = path;
                let data = if store.can_create() {
                    let data = VaultData::default();
                    store.save(&password, &data)?;
                    data
                } else {
                    store.unlock(&password)?
                };
                Ok(Outcome::Unlocked(data, password))
            },
            window,
            cx,
        );
    }
    fn invalidate_vault_jobs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.epoch = self.epoch.wrapping_add(1);
        (self.upload_guard, self.upload_cancel) = flume::bounded(1);
        self.busy = false;
        self.status_warning = false;
        self.edit_id = None;
        self.selected_server = None;
        self.search.update(cx, |s, cx| s.set_value("", window, cx));
    }

    pub(super) fn lock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.invalidate_vault_jobs(window, cx);
        self.cancel_remote_transfers(cx);
        self.tabs.retain(|tab| !tab.remote);
        self.active = 0;
        self.prune_workspaces();
        self.pending_split = None;
        self.master = None;
        self.vault = if self.vault.can_create() {
            VaultStore::create_new(self.vault.path())
        } else {
            VaultStore::open_existing(self.vault.path())
        };
        self.data = VaultData::default();
        self.field_error = None;
        self.fields.clear();
        self.backup_pane = None;
        self._backup_subscription = None;
        self.restore = None;
        self.status = "凭据库已锁定 · SSH 会话已关闭".into();
        self.open_panel(Panel::Unlock, window, cx);
    }
    fn cancel_remote_transfers(&mut self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if let Some(files) = &tab.files {
                files.update(cx, |pane, cx| pane.cancel(cx));
            }
        }
    }
    fn apply_effects(&mut self, cx: &mut Context<Self>) {
        for pane in self.tabs.iter().filter_map(Tab::terminal) {
            pane.update(cx, |pane, cx| {
                pane.set_effects(self.preferences.effects, cx)
            });
        }
    }
    fn start_automatic_backup(
        &mut self,
        snapshot: Result<Vec<u8>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let epoch = self.epoch;
        let seq = self.save_seq;
        let cancel = self.upload_cancel.clone();
        let targets = automatic_backup_targets(&self.data);
        self.status = "已加密保存到本地，正在上传云备份…".into();
        let (tx, rx) = flume::bounded(1);
        std::thread::spawn(move || {
            let report = match (snapshot, tokio::runtime::Runtime::new()) {
                (Ok(bytes), Ok(rt)) => {
                    let (failed, messages) = upload_results(&targets, |target| {
                        rt.block_on(async {
                            tokio::select! {
                                biased;
                                _ = cancel.recv_async() => bail!("已取消"),
                                result = target.upload(&bytes) => result,
                            }
                        })
                    });
                    (failed, messages.join(" · "))
                }
                _ => (true, "云备份未完成，请手动重试".to_owned()),
            };
            let _ = tx.send(report);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok((failed, report)) = rx.recv_async().await {
                let _ = this.update_in(cx, |this, _, cx| {
                    if this.epoch != epoch || this.save_seq != seq {
                        return;
                    }
                    this.status_warning = failed;
                    this.status = format!("已加密保存到本地 · {report}");
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn save_data(
        &mut self,
        data: VaultData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(password) = self.master.clone() else {
            return;
        };
        let path = self.vault.clone();
        self.job(
            "正在加密保存…",
            move || save_snapshot(path, password, data),
            window,
            cx,
        );
    }
    pub(super) fn change_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let password = Zeroizing::new(self.value("master", cx));
        if password.chars().count() < 12 || password.as_str() != self.value("confirm", cx) {
            if password.len() < 12 {
                self.fail_field("master", "主密码至少需要 12 个字符", window, cx);
            } else {
                self.fail_field("confirm", "两次输入的主密码不一致", window, cx);
            }
            return;
        }
        let path = self.vault.clone();
        let previous = self.optional("previous", cx).map(Zeroizing::new);
        let Some(old) = self.master.clone() else {
            return;
        };
        self.job(
            "正在使用新主密码重新加密…",
            move || {
                let store = path;
                store.change_password_with_previous(
                    &old,
                    &password,
                    previous.as_deref().map(String::as_str),
                )?;
                let data = store.unlock(&password)?;
                Ok(Outcome::PasswordChanged(data, password))
            },
            window,
            cx,
        );
    }
}
