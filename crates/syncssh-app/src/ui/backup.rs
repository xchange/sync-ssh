use super::*;
use crate::backup_settings::{RestoreAction, RestorePreview};
use syncssh_core::backup::BackupObject;

pub(super) struct PendingRestore {
    bytes: Vec<u8>,
    password: Zeroizing<String>,
    count: usize,
    action: RestoreAction,
    source: String,
    target: Option<PathBuf>,
}

pub(super) enum BackupResult {
    Saved,
    Upload(CloudConfig, Result<Vec<u8>>),
}

// Dropping the vault session cancels outstanding HTTP work, including requests
// waiting for a response. No credential-bearing futures are held by the UI.
fn cloud_request<T>(
    cancel: flume::Receiver<()>,
    request: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::runtime::Runtime::new()?.block_on(async {
        tokio::select! {
            biased;
            _ = cancel.recv_async() => bail!("凭据库已锁定或切换，操作已取消"),
            result = request => result,
        }
    })
}

impl SyncSSH {
    pub(super) fn backup_event(
        &mut self,
        event: &BackupEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        match event {
            BackupEvent::Select(provider) => {
                if let Some(backup) = &self.backup_pane {
                    backup.update(cx, |pane, cx| {
                        pane.select(*provider, &self.data, window, cx)
                    });
                }
            }
            BackupEvent::ChooseLocalSave => self.choose_vault_path(false, window, cx),
            BackupEvent::OpenLocal { path, password } => {
                self.preview_local_open(path.clone(), password.clone(), window, cx)
            }
            BackupEvent::Save {
                config,
                automatic,
                upload,
            } => self.backup(config.clone(), *automatic, *upload, window, cx),
            BackupEvent::List(config) => {
                let config = config.clone();
                let cancel = self.upload_cancel.clone();
                self.job(
                    "正在获取快照列表…",
                    move || {
                        let provider = config.provider();
                        let snapshots = cloud_request(cancel, config.list())
                            .map_err(|error| anyhow::anyhow!("{error}。仍可手动填写完整 Key。"))?;
                        Ok(Outcome::Snapshots(provider, snapshots))
                    },
                    window,
                    cx,
                );
            }
            BackupEvent::Restore {
                config,
                key,
                password,
                new_file,
            } => self.preview_restore(
                config.clone(),
                key.clone(),
                password.clone(),
                *new_file,
                window,
                cx,
            ),
            BackupEvent::ConfirmRestore => self.confirm_restore(window, cx),
            BackupEvent::CancelRestore => self.restore = None,
        }
    }

    fn backup_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.restore = None;
        if let Some(backup) = &self.backup_pane {
            backup.update(cx, |pane, cx| pane.fail(message.into(), cx));
        }
    }

    fn confirm_restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.restore.take() else {
            self.backup_error("恢复预览已失效，请重新验证。", cx);
            return;
        };
        let store = self.vault.clone();
        let directory = self.directory.clone();
        self.job(
            "正在恢复加密凭据库…",
            move || {
                let target = pending.target.context("请重新选择目标文件")?;
                let (data, selected) = match pending.action {
                    RestoreAction::Open => {
                        let (selected, data) = crate::local_vault::open_verified(
                            store.path(),
                            &target,
                            &pending.bytes,
                            &pending.password,
                            &directory,
                        )?;
                        (data, Some(selected))
                    }
                    RestoreAction::Create => {
                        let (selected, data) = crate::local_vault::restore_new(
                            store.path(),
                            &target,
                            &pending.bytes,
                            &pending.password,
                            &directory,
                        )?;
                        (data, Some(selected))
                    }
                    RestoreAction::Replace => {
                        ensure!(target == store.path(), "目标文件已变化，请重新验证");
                        (
                            store.import_encrypted(&pending.password, &pending.bytes)?,
                            None,
                        )
                    }
                };
                Ok(Outcome::Restored(data, pending.password, selected))
            },
            window,
            cx,
        );
    }

    pub(super) fn restore_ready(
        &mut self,
        pending: PendingRestore,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let needs_target = pending.target.is_none();
        self.restore = Some(pending);
        if needs_target {
            self.choose_vault_path(true, window, cx);
        } else {
            self.present_restore(cx);
        }
    }

    fn present_restore(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = &self.restore else { return };
        let Some(target) = pending.target.clone() else {
            return;
        };
        self.status = "凭据库验证通过，等待确认".into();
        let preview = RestorePreview {
            source: pending.source.clone(),
            target,
            count: pending.count,
            action: pending.action,
            impact: self.impact_summary(cx),
        };
        if let Some(backup) = &self.backup_pane {
            backup.update(cx, |pane, cx| pane.show_restore_preview(preview, cx));
        }
    }

    fn choose_vault_path(&mut self, restoring: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || (!restoring && self.master.is_none()) {
            return;
        }
        self.busy = true;
        if let Some(settings) = &self.settings_pane {
            settings.update(cx, |pane, cx| pane.set_busy(true, cx));
        }
        if let Some(backup) = &self.backup_pane {
            backup.update(cx, |pane, cx| pane.set_busy(true, cx));
        }
        let epoch = self.epoch;
        let home = directories::UserDirs::new();
        let parent = if restoring {
            home.as_ref().map(|dirs| dirs.home_dir())
        } else {
            self.vault.path().parent()
        }
        .unwrap_or(&self.directory);
        let filename = if restoring {
            "credentials-restored.vault"
        } else {
            "credentials.vault"
        };
        let prompt = cx.prompt_for_new_path(parent, Some(filename));
        cx.spawn_in(window, async move |this, cx| {
            let result = prompt.await;
            let _ = this.update_in(cx, |this, window, cx| {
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
                match result {
                    Ok(Ok(Some(target))) if restoring => {
                        match crate::local_vault::check_new_target(
                            this.vault.path(),
                            &target,
                            &this.directory,
                        ) {
                            Err(err) => this.backup_error(err.to_string(), cx),
                            Ok(target) => {
                                if let Some(pending) = &mut this.restore {
                                    pending.target = Some(target);
                                    this.present_restore(cx);
                                }
                            }
                        }
                    }
                    Ok(Ok(Some(target))) => {
                        let Some(password) = this.master.clone() else {
                            return;
                        };
                        let store = this.vault.clone();
                        let directory = this.directory.clone();
                        this.job(
                            "正在保存并切换本地凭据库位置…",
                            move || {
                                Ok(Outcome::LocalMoved(crate::local_vault::relocate(
                                    &store, &password, &target, &directory,
                                )?))
                            },
                            window,
                            cx,
                        );
                    }
                    Ok(Ok(None)) => {
                        this.restore = None;
                        this.status = "已取消选择文件".into();
                    }
                    _ => this.backup_error("无法打开保存位置选择窗口", cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn preview_local_open(
        &mut self,
        path: PathBuf,
        entered: Option<Zeroizing<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(password) = entered.or_else(|| self.master.clone()) else {
            self.backup_error("请输入所选凭据库的主密码", cx);
            return;
        };
        self.job(
            "正在验证本地凭据库…",
            move || {
                let bytes = VaultStore::open_existing(&path).encrypted_blob()?;
                let data = syncssh_core::vault::decode(&password, &bytes)?;
                // Recovery copies are read-only inputs. Never adopt a rolling
                // sidecar as the active store, where it could be overwritten.
                let restore_copy = crate::local_vault::is_recovery(&path);
                Ok(Outcome::RestoreReady(PendingRestore {
                    bytes,
                    password,
                    count: data.servers.len(),
                    action: if restore_copy {
                        RestoreAction::Create
                    } else {
                        RestoreAction::Open
                    },
                    source: path.display().to_string(),
                    target: (!restore_copy).then_some(path),
                }))
            },
            window,
            cx,
        );
    }

    fn backup(
        &mut self,
        config: CloudConfig,
        automatic: bool,
        upload: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(password) = self.master.clone() else {
            self.backup_error("请先解锁或创建凭据库；恢复备份无需先解锁。", cx);
            return;
        };
        let provider = config.provider();
        let mut data = self.data.clone();
        config.apply(&mut data, automatic);
        let store = self.vault.clone();
        self.job(
            &format!("正在加密保存 {} 配置…", provider.label()),
            move || {
                store.save(&password, &data)?;
                let report = if upload {
                    BackupResult::Upload(config, store.encrypted_blob())
                } else {
                    BackupResult::Saved
                };
                Ok(Outcome::BackupSaved(data, provider, report))
            },
            window,
            cx,
        );
    }

    pub(super) fn backup_saved(
        &mut self,
        data: VaultData,
        provider: BackupProvider,
        report: BackupResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.data = data;
        self.save_seq = self.save_seq.wrapping_add(1);
        let saved = format!("{} 配置已加密保存到本地", provider.label());
        self.status = saved.clone();
        let BackupResult::Upload(config, snapshot) = report else {
            if let Some(backup) = &self.backup_pane {
                backup.update(cx, |pane, cx| {
                    pane.finish(provider, saved, None, window, cx)
                });
            }
            return;
        };
        let origin = self.backup_pane.as_ref().map(Entity::entity_id);
        if let Some(backup) = &self.backup_pane {
            backup.update(cx, |pane, cx| pane.uploading(provider, window, cx));
        }
        let epoch = self.epoch;
        let seq = self.save_seq;
        let cancel = self.upload_cancel.clone();
        let (tx, rx) = flume::bounded(1);
        let _ = std::thread::Builder::new()
            .name("syncssh-upload".into())
            .spawn(move || {
                let result =
                    snapshot.and_then(|bytes| cloud_request(cancel, config.upload(&bytes)));
                let _ = tx.send(result);
            });
        cx.spawn_in(window, async move |this, cx| {
            let result = rx
                .recv_async()
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("上传线程未完成")));
            let _ = this.update_in(cx, |this, window, cx| {
                if this.epoch != epoch || this.save_seq != seq {
                    return;
                }
                let pane = this
                    .backup_pane
                    .as_ref()
                    .filter(|p| Some(p.entity_id()) == origin);
                this.status_warning = result.is_err();
                match result {
                    Ok(key) => {
                        this.status = format!("{saved} · 快照上传成功 · {key}");
                        if let Some(backup) = pane {
                            backup.update(cx, |pane, cx| {
                                pane.finish(
                                    provider,
                                    "配置已加密保存到本地，快照上传成功。".into(),
                                    Some(key),
                                    window,
                                    cx,
                                )
                            });
                        }
                    }
                    Err(error) => {
                        let message = format!("云端上传失败：{error}");
                        this.status = format!("{saved} · {message}");
                        if let Some(backup) = pane {
                            backup.update(cx, |pane, cx| {
                                pane.upload_failed(provider, message, window, cx)
                            });
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn snapshots_loaded(
        &mut self,
        provider: BackupProvider,
        snapshots: Vec<BackupObject>,
        cx: &mut Context<Self>,
    ) {
        self.status = format!("已获取 {} 份快照", snapshots.len());
        if let Some(backup) = &self.backup_pane {
            backup.update(cx, |pane, cx| {
                pane.snapshots_loaded(provider, snapshots, cx)
            });
        }
    }

    fn preview_restore(
        &mut self,
        config: CloudConfig,
        key: String,
        entered: Option<Zeroizing<String>>,
        new_file: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(password) = entered.or_else(|| self.master.clone()) else {
            self.backup_error("请输入备份创建时使用的主密码。", cx);
            return;
        };
        let store = self.vault.clone();
        let cancel = self.upload_cancel.clone();
        self.job(
            "正在下载并验证加密备份…",
            move || {
                let (action, target) = if new_file {
                    (RestoreAction::Create, None)
                } else {
                    store.observe()?;
                    (RestoreAction::Replace, Some(store.path().to_owned()))
                };
                let bytes = cloud_request(cancel, config.download(&key))?;
                let data = syncssh_core::vault::decode(&password, &bytes)?;
                Ok(Outcome::RestoreReady(PendingRestore {
                    bytes,
                    password,
                    count: data.servers.len(),
                    action,
                    source: config.source(&key),
                    target,
                }))
            },
            window,
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::cloud_request;

    #[test]
    fn locking_the_vault_stops_an_in_progress_cloud_request() {
        let (guard, cancel) = flume::bounded(1);
        let (started, ready) = flume::bounded(1);
        let worker = std::thread::spawn(move || {
            cloud_request(cancel, async {
                started.send(()).unwrap();
                std::future::pending::<anyhow::Result<()>>().await
            })
        });
        ready
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        drop(guard);
        assert!(worker.join().unwrap().is_err());
    }
}
