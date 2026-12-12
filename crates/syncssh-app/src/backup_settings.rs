//! Inline local vault and encrypted cloud backup settings.
use anyhow::{ensure, Result};
use gpui::{prelude::*, *};
use gpui_component::{
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    input::{Input, InputEvent, InputState},
    Disableable, Selectable, Sizable,
};
use std::path::PathBuf;
use syncssh_core::{backup::BackupObject, S3Config, S3Provider, VaultData, WebDavConfig};
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackupProvider {
    Local,
    S3,
    Aliyun,
    Huawei,
    Tencent,
    Volcengine,
    WebDav,
}
impl BackupProvider {
    pub(crate) const ALL: [Self; 7] = [
        Self::Local,
        Self::S3,
        Self::Aliyun,
        Self::Huawei,
        Self::Tencent,
        Self::Volcengine,
        Self::WebDav,
    ];

    pub(crate) fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn s3_provider(self) -> Option<S3Provider> {
        match self {
            Self::S3 => Some(S3Provider::S3),
            Self::Aliyun => Some(S3Provider::Aliyun),
            Self::Huawei => Some(S3Provider::Huawei),
            Self::Tencent => Some(S3Provider::Tencent),
            Self::Volcengine => Some(S3Provider::Volcengine),
            Self::Local | Self::WebDav => None,
        }
    }

    pub(crate) fn from_s3(provider: S3Provider) -> Self {
        match provider {
            S3Provider::S3 => Self::S3,
            S3Provider::Aliyun => Self::Aliyun,
            S3Provider::Huawei => Self::Huawei,
            S3Provider::Tencent => Self::Tencent,
            S3Provider::Volcengine => Self::Volcengine,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        if self == Self::Local {
            return "本地";
        }
        self.s3_provider()
            .map(S3Provider::label)
            .unwrap_or("WebDAV")
    }
}

#[derive(Clone)]
pub(crate) enum CloudConfig {
    S3(S3Config),
    WebDav(WebDavConfig),
}
impl CloudConfig {
    pub(crate) fn provider(&self) -> BackupProvider {
        match self {
            Self::S3(config) => BackupProvider::from_s3(config.provider),
            Self::WebDav(_) => BackupProvider::WebDav,
        }
    }
    pub(crate) fn apply(&self, data: &mut VaultData, automatic: bool) {
        match self {
            Self::S3(config) => {
                data.set_object_storage(config.clone(), automatic);
            }
            Self::WebDav(config) => {
                data.webdav = Some(config.clone());
                data.webdav_backup_on_save = automatic;
            }
        }
    }
    pub(crate) async fn upload(&self, bytes: &[u8]) -> Result<String> {
        match self {
            Self::S3(config) => syncssh_core::backup::upload(config, bytes).await,
            Self::WebDav(config) => syncssh_core::webdav::upload(config, bytes).await,
        }
    }
    pub(crate) async fn download(&self, key: &str) -> Result<Vec<u8>> {
        match self {
            Self::S3(config) => syncssh_core::backup::download(config, key).await,
            Self::WebDav(config) => syncssh_core::webdav::download(config, key).await,
        }
    }
    pub(crate) async fn list(&self) -> Result<Vec<BackupObject>> {
        match self {
            Self::S3(config) => syncssh_core::backup::list(config).await,
            Self::WebDav(config) => syncssh_core::webdav::list(config).await,
        }
    }
    pub(crate) fn source(&self, key: &str) -> String {
        let location = match self {
            Self::S3(config) => {
                let endpoint = config
                    .service_endpoint()
                    .unwrap_or_else(|| config.region.clone());
                format!("{} · {}", endpoint.trim_end_matches('/'), config.bucket)
            }
            Self::WebDav(config) => config.endpoint.trim_end_matches('/').to_owned(),
        };
        format!("{} · {location}/{key}", self.provider().label())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestoreAction {
    Open,
    Replace,
    Create,
}

pub(crate) struct RestorePreview {
    pub count: usize,
    pub source: String,
    pub target: PathBuf,
    pub action: RestoreAction,
    pub impact: String,
}

pub(crate) enum BackupEvent {
    Select(BackupProvider),
    ChooseLocalSave,
    OpenLocal {
        path: PathBuf,
        password: Option<Zeroizing<String>>,
    },
    List(CloudConfig),
    Save {
        config: CloudConfig,
        automatic: bool,
        upload: bool,
    },
    Restore {
        config: CloudConfig,
        key: String,
        password: Option<Zeroizing<String>>,
        new_file: bool,
    },
    ConfirmRestore,
    CancelRestore,
}

#[derive(Clone, Copy)]
enum CloudAction {
    Save { upload: bool },
    List,
    Restore { new_file: bool },
}

struct BackupField {
    key: &'static str,
    label: &'static str,
    state: Entity<InputState>,
}

#[derive(Default)]
struct ProviderForm {
    fields: Vec<BackupField>,
    automatic: bool,
    feedback: Option<String>,
    error: Option<String>,
    last_key: Option<String>,
    snapshots: Vec<BackupObject>,
}

impl ProviderForm {
    fn new(
        provider: BackupProvider,
        data: &VaultData,
        window: &mut Window,
        cx: &mut Context<BackupPane>,
    ) -> Self {
        let mut fields = Vec::new();
        let mut add = |key, label, value: &str, secret| {
            let state = cx.new(|cx| {
                let mut state = if key == "restore_password" {
                    crate::ascii_password::state(window, cx)
                } else {
                    InputState::new(window, cx).masked(secret)
                };
                state.set_value(value.to_owned(), window, cx);
                state
            });
            if !matches!(key, "restore_password" | "object") {
                cx.subscribe_in(
                    &state,
                    window,
                    move |this, _, event: &InputEvent, window, cx| {
                        if matches!(event, InputEvent::Change) {
                            let form = &mut this.forms[provider.index()];
                            let key = form.value("object", cx);
                            if form.last_key.as_ref() == Some(&key)
                                || form.snapshots.iter().any(|item| item.key == key)
                            {
                                form.set_object(String::new(), window, cx);
                            }
                            form.snapshots.clear();
                            form.feedback = None;
                            form.error = None;
                            form.last_key = None;
                            cx.notify();
                        }
                    },
                )
                .detach();
            }
            fields.push(BackupField { key, label, state });
        };
        if provider == BackupProvider::Local {
            add(
                "restore_password",
                "所选凭据库主密码（已解锁时可留空；仅 ASCII）",
                "",
                true,
            );
            return Self {
                fields,
                ..Self::default()
            };
        }
        let automatic;
        if let Some(s3_provider) = provider.s3_provider() {
            let defaults = S3Config::for_provider(s3_provider);
            let config = data.object_storage(s3_provider).unwrap_or(&defaults);
            automatic = data.object_storage_automatic(s3_provider);
            add(
                "bucket",
                if s3_provider == S3Provider::Tencent {
                    "Bucket（包含 APPID）"
                } else {
                    "Bucket"
                },
                &config.bucket,
                false,
            );
            add("region", "Region", &config.region, false);
            add(
                "endpoint",
                "Endpoint（HTTPS；留空自动选择）",
                config.endpoint.as_deref().unwrap_or(""),
                false,
            );
            add("access", "Access Key ID", &config.access_key, true);
            add("secret", "Secret Access Key", &config.secret_key, true);
            add(
                "token",
                "Session Token（可选）",
                config.session_token.as_deref().unwrap_or(""),
                true,
            );
            add("prefix", "对象前缀", &config.prefix, false);
        } else {
            let defaults = WebDavConfig::default();
            let config = data.webdav.as_ref().unwrap_or(&defaults);
            automatic = data.webdav_backup_on_save;
            add(
                "endpoint",
                "WebDAV 根目录 URL（HTTPS）",
                &config.endpoint,
                false,
            );
            add("username", "WebDAV 用户名", &config.username, false);
            add(
                "password",
                "WebDAV 密码 / 应用专用密码",
                &config.password,
                true,
            );
            add("prefix", "备份子目录（相对根目录）", &config.prefix, false);
        }
        add("object", "快照 Key（可手动填写完整路径）", "", false);
        add("restore_password", "备份主密码（已解锁时可留空）", "", true);
        Self {
            fields,
            automatic,
            ..Self::default()
        }
    }

    fn set_object(&self, key: String, window: &mut Window, cx: &mut Context<BackupPane>) {
        if let Some(field) = self.fields.iter().find(|field| field.key == "object") {
            field
                .state
                .update(cx, |state, cx| state.set_value(key, window, cx));
        }
    }

    fn local_save_complete(&mut self, upload_error: Option<String>) {
        self.feedback = Some("配置已加密保存到本地".into());
        self.error = upload_error;
        self.last_key = None;
    }

    fn value(&self, key: &str, cx: &App) -> String {
        self.fields
            .iter()
            .find(|field| field.key == key)
            .map(|field| field.state.read(cx).value().to_string())
            .unwrap_or_default()
    }
}

fn config_from_values(
    provider: BackupProvider,
    value: impl Fn(&str) -> String,
) -> Result<CloudConfig> {
    ensure!(provider != BackupProvider::Local, "本地文件无需云服务配置");
    let optional = |key| {
        let text = value(key);
        (!text.is_empty()).then_some(text)
    };
    if let Some(provider) = provider.s3_provider() {
        let config = S3Config {
            provider,
            bucket: value("bucket").trim().into(),
            region: value("region").trim().into(),
            endpoint: optional("endpoint").map(|endpoint| endpoint.trim().to_owned()),
            access_key: value("access"),
            secret_key: value("secret"),
            session_token: optional("token"),
            prefix: value("prefix").trim().into(),
        };
        config.validate()?;
        Ok(CloudConfig::S3(config))
    } else {
        let config = WebDavConfig {
            endpoint: value("endpoint").trim().into(),
            username: value("username"),
            password: value("password"),
            prefix: value("prefix").trim().into(),
        };
        config.validate()?;
        Ok(CloudConfig::WebDav(config))
    }
}

pub(crate) struct BackupPane {
    provider: BackupProvider,
    forms: [ProviderForm; 7],
    local_path: PathBuf,
    local_candidate: Option<PathBuf>,
    unlocked: bool,
    busy: bool,
    preview: Option<RestorePreview>,
    upload_pending: bool,
    current_available: bool,
    can_create: bool,
}

impl EventEmitter<BackupEvent> for BackupPane {}

impl BackupPane {
    pub(crate) fn new(
        data: &VaultData,
        unlocked: bool,
        local_path: PathBuf,
        can_create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut forms = std::array::from_fn(|_| ProviderForm::default());
        forms[BackupProvider::Local.index()] =
            ProviderForm::new(BackupProvider::Local, data, window, cx);
        Self {
            provider: BackupProvider::Local,
            current_available: local_path.is_file(),
            can_create,
            local_path,
            local_candidate: None,
            forms,
            unlocked,
            busy: false,
            preview: None,
            upload_pending: false,
        }
    }

    pub(crate) fn select(
        &mut self,
        provider: BackupProvider,
        data: &VaultData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.forms[provider.index()].fields.is_empty() {
            self.forms[provider.index()] = ProviderForm::new(provider, data, window, cx);
        }
        self.current_available = self.local_path.is_file();
        self.provider = provider;
        cx.notify();
    }

    pub(crate) fn set_local_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.current_available = path.is_file();
        self.can_create = false;
        self.local_path = path;
        cx.notify();
    }

    fn choose_local_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择已有的加密凭据库或恢复副本".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = prompt.await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.busy = false;
                match result {
                    Ok(Ok(Some(paths))) => {
                        this.local_candidate = paths.into_iter().next();
                        this.forms[BackupProvider::Local.index()].error = None;
                        this.forms[BackupProvider::Local.index()].feedback = None;
                    }
                    Ok(Ok(None)) => {}
                    _ => {
                        this.forms[BackupProvider::Local.index()].error =
                            Some("无法打开文件选择窗口".into())
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn request_local_open(&mut self, reload: bool, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let path = if reload {
            self.local_path.clone()
        } else {
            let Some(path) = self.local_candidate.clone() else {
                return;
            };
            path
        };
        let password =
            Zeroizing::new(self.forms[BackupProvider::Local.index()].value("restore_password", cx));
        if !self.unlocked && password.is_empty() {
            self.fail("请输入所选凭据库的主密码".into(), cx);
            return;
        }
        self.forms[BackupProvider::Local.index()].error = None;
        self.forms[BackupProvider::Local.index()].feedback = None;
        self.busy = true;
        cx.emit(BackupEvent::OpenLocal {
            path,
            password: (!password.is_empty()).then_some(password),
        });
        cx.notify();
    }

    pub(crate) fn set_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        self.busy = busy;
        cx.notify();
    }

    pub(crate) fn finish(
        &mut self,
        provider: BackupProvider,
        message: String,
        key: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = &mut self.forms[provider.index()];
        form.feedback = Some(message);
        form.error = None;
        if let Some(key) = &key {
            form.set_object(key.clone(), window, cx);
        }
        form.last_key = key;
        self.upload_pending = false;
        self.busy = false;
        cx.notify();
    }

    pub(crate) fn uploading(
        &mut self,
        provider: BackupProvider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = &mut self.forms[provider.index()];
        form.local_save_complete(None);
        form.set_object(String::new(), window, cx);
        self.busy = true;
        self.upload_pending = true;
        cx.notify();
    }

    pub(crate) fn upload_failed(
        &mut self,
        provider: BackupProvider,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = &mut self.forms[provider.index()];
        form.local_save_complete(Some(message));
        form.set_object(String::new(), window, cx);
        self.busy = false;
        self.upload_pending = false;
        cx.notify();
    }

    pub(crate) fn snapshots_loaded(
        &mut self,
        provider: BackupProvider,
        snapshots: Vec<BackupObject>,
        cx: &mut Context<Self>,
    ) {
        let form = &mut self.forms[provider.index()];
        form.feedback = Some(if snapshots.is_empty() {
            "此目录没有可用快照，可检查前缀或手动填写 Key。".into()
        } else {
            format!("找到 {} 份快照，选择后可核对并恢复。", snapshots.len())
        });
        form.snapshots = snapshots;
        form.error = None;
        self.busy = false;
        cx.notify();
    }

    pub(crate) fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        self.forms[self.provider.index()].error = Some(message);
        self.preview = None;
        self.busy = false;
        cx.notify();
    }

    pub(crate) fn show_restore_preview(&mut self, preview: RestorePreview, cx: &mut Context<Self>) {
        self.preview = Some(preview);
        self.busy = false;
        cx.notify();
    }

    pub(crate) fn restored(
        &mut self,
        data: &VaultData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.forms = std::array::from_fn(|_| ProviderForm::default());
        self.forms[self.provider.index()] = ProviderForm::new(self.provider, data, window, cx);
        self.unlocked = true;
        self.local_candidate = None;
        self.preview = None;
        self.busy = false;
        self.forms[self.provider.index()].feedback = Some(format!(
            "{} {} 台服务器，凭据库已解锁。",
            if self.provider == BackupProvider::Local {
                "已打开"
            } else {
                "已恢复"
            },
            data.servers.len()
        ));
        cx.notify();
    }

    fn request(&mut self, action: CloudAction, cx: &mut Context<Self>) {
        if self.busy || self.preview.is_some() {
            return;
        }
        let form = &self.forms[self.provider.index()];
        let result = (|| -> Result<BackupEvent> {
            let config = config_from_values(self.provider, |key| form.value(key, cx))?;
            match action {
                CloudAction::List => Ok(BackupEvent::List(config)),
                CloudAction::Save { upload } => {
                    ensure!(self.unlocked, "请先解锁或创建凭据库；恢复备份无需先解锁。");
                    Ok(BackupEvent::Save {
                        config,
                        automatic: form.automatic,
                        upload,
                    })
                }
                CloudAction::Restore { new_file } => {
                    let key = form.value("object", cx).trim().to_owned();
                    ensure!(
                        !key.is_empty(),
                        "请输入要恢复的 {} 对象 Key。",
                        self.provider.label()
                    );
                    let password = Zeroizing::new(form.value("restore_password", cx));
                    ensure!(
                        self.unlocked || !password.is_empty(),
                        "请输入备份创建时使用的主密码。"
                    );
                    Ok(BackupEvent::Restore {
                        config,
                        key,
                        password: (!password.is_empty()).then_some(password),
                        new_file,
                    })
                }
            }
        })();
        match result {
            Ok(event) => {
                let form = &mut self.forms[self.provider.index()];
                form.error = None;
                form.feedback = None;
                form.last_key = None;
                if matches!(action, CloudAction::List) {
                    form.snapshots.clear();
                }
                self.busy = true;
                cx.emit(event);
            }
            Err(error) => self.forms[self.provider.index()].error = Some(error.to_string()),
        }
        cx.notify();
    }

    fn fields_view(&self, restore: bool) -> AnyElement {
        let cols = if self.provider == BackupProvider::Local {
            1
        } else {
            2
        };
        let mut fields = div().grid().grid_cols(cols).gap_3().min_w_0();
        for field in &self.forms[self.provider.index()].fields {
            if ["object", "restore_password"].contains(&field.key) != restore {
                continue;
            }
            fields = fields.child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap_1()
                    .child(div().text_xs().child(field.label))
                    .child(if field.key == "restore_password" {
                        crate::ascii_password::input(&field.state, self.busy, true)
                    } else {
                        Input::new(&field.state)
                            .small()
                            .disabled(self.busy)
                            .into_any_element()
                    }),
            );
        }
        fields.into_any_element()
    }

    fn local_body(&self, cx: &mut Context<Self>) -> Div {
        let palette = crate::appearance::palette(cx);
        div().flex().flex_col().gap_3()
            .child(div().text_sm().child("当前凭据库文件"))
            .child(div().p_3().rounded_md().bg(rgb(palette.bg)).text_sm().child(self.local_path.display().to_string()))
            .child(div().text_xs().text_color(rgb(palette.muted)).child(if self.current_available {
                "修改连接、主密码或备份配置后，会更新此文件。网盘目录由网盘客户端同步，切换设备前请先完成同步。"
            } else if self.can_create {
                "尚未创建凭据库。可以直接打开已有文件或从云端恢复。"
            } else {
                "当前文件不可用。请确认磁盘已挂载或同步完成，也可以在云端备份中选择“恢复到新文件”。"
            }))
            .child(div().mt_2().text_sm().child("打开或重新加载"))
            .child(Button::new("choose-local-vault").small().label("选择凭据库或恢复副本").disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| this.choose_local_file(window, cx))))
            .when_some(self.local_candidate.clone(), |body, path| body.child(div().text_sm().child(path.display().to_string())))
            .child(self.fields_view(true))
            .child(div().text_xs().text_color(rgb(palette.muted)).child("先验证文件并查看影响范围。确认后才会切换凭据库。"))
    }

    fn local_actions(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("local-save-as")
                    .small()
                    .primary()
                    .label("选择保存位置并使用")
                    .disabled(self.busy || !self.unlocked)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(BackupEvent::ChooseLocalSave))),
            )
            .child(
                Button::new("verify-local-open")
                    .small()
                    .label("验证所选文件")
                    .disabled(self.busy || self.local_candidate.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.request_local_open(false, cx))),
            )
            .child(
                Button::new("reload-local-vault")
                    .small()
                    .label("重新加载当前文件")
                    .disabled(self.busy || !self.current_available)
                    .on_click(cx.listener(|this, _, _, cx| this.request_local_open(true, cx))),
            )
    }

    fn preview_body(&self, preview: &RestorePreview, cx: &mut Context<Self>) -> Div {
        let palette = crate::appearance::palette(cx);
        let summary = match preview.action {
            RestoreAction::Open => "确认后将打开此凭据库，原文件保持不变。",
            RestoreAction::Create => "确认后将新建文件并切换到新凭据库，原文件保持不变。",
            RestoreAction::Replace if self.current_available => {
                "确认后将替换当前凭据库，原文件会保留为上一版恢复副本。"
            }
            RestoreAction::Replace => "确认后将在默认位置新建凭据库。",
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_lg()
                    .child(format!("验证通过 · {} 台服务器", preview.count)),
            )
            .child(div().text_xs().text_color(rgb(palette.muted)).child("来源"))
            .child(div().text_sm().child(preview.source.clone()))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette.muted))
                    .child("将使用的凭据库"),
            )
            .child(div().text_sm().child(preview.target.display().to_string()))
            .child(div().text_sm().child(summary))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(palette.warning))
                    .child(preview.impact.clone()),
            )
    }

    fn preview_actions(&self, preview: &RestorePreview, cx: &mut Context<Self>) -> Div {
        let title = match preview.action {
            RestoreAction::Open if preview.target == self.local_path => "确认重新加载",
            RestoreAction::Open => "确认切换凭据库",
            RestoreAction::Create => "确认新建并恢复",
            RestoreAction::Replace if self.current_available => "确认替换并恢复",
            RestoreAction::Replace => "确认恢复",
        };
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("confirm-restore")
                    .primary()
                    .small()
                    .label(title)
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.busy {
                            this.busy = true;
                            cx.emit(BackupEvent::ConfirmRestore);
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("cancel-restore")
                    .small()
                    .label("取消")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preview = None;
                        cx.emit(BackupEvent::CancelRestore);
                        cx.notify();
                    })),
            )
    }

    fn cloud_body(&self, form: &ProviderForm, cx: &mut Context<Self>) -> Div {
        let palette = crate::appearance::palette(cx);
        let mut body = div().flex().flex_col().gap_3();
        if !self.unlocked {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(rgb(palette.muted))
                    .child("填写云服务配置和原主密码即可恢复备份。解锁后可保存配置与上传。"),
            );
        }
        if let Some(provider) = self.provider.s3_provider() {
            if let Some(endpoint) = provider.endpoint(form.value("region", cx).trim()) {
                body = body.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette.muted))
                        .child(format!("自动 Endpoint：{endpoint}（可填写自定义地址覆盖）")),
                );
            }
        } else {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(rgb(palette.muted))
                    .child("填写 HTTPS WebDAV 集合地址，使用用户名和密码或应用专用密码认证。"),
            );
        }
        body =
            body.child(self.fields_view(false))
                .child(
                    Checkbox::new("auto-backup")
                        .label("保存连接后自动加密备份到此供应商")
                        .checked(form.automatic)
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, checked, _, cx| {
                            this.forms[this.provider.index()].automatic = *checked;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .mt_2()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_sm().child("从快照恢复"))
                        .child(
                            Button::new("list-snapshots")
                                .small()
                                .label("获取快照列表")
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.request(CloudAction::List, cx)
                                })),
                        ),
                )
                .child(div().text_xs().text_color(rgb(palette.muted)).child(
                    "按时间从新到旧列出，最多展示 1,000 份。没有列举权限时可手动填写 Key。",
                ));
        if !form.snapshots.is_empty() {
            let provider = self.provider;
            let len = form.snapshots.len();
            body = body.child(
                uniform_list(
                    ("snapshot-list", provider.index()),
                    len,
                    cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                        let form = &this.forms[provider.index()];
                        let selected = form.value("object", cx);
                        range
                            .filter_map(|index| {
                                let object = form.snapshots.get(index)?;
                                let key = object.key.clone();
                                let heading = format!(
                                    "{} UTC  ·  {} 字节",
                                    object.last_modified.format("%Y-%m-%d %H:%M:%S"),
                                    object.size
                                );
                                Some(
                                    div()
                                        .h(px(54.))
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            Button::new(("select-snapshot", index))
                                                .small()
                                                .label(heading)
                                                .disabled(this.busy)
                                                .selected(key == selected)
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.forms[provider.index()].set_object(
                                                            key.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                        cx.notify();
                                                    },
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .truncate()
                                                .text_color(rgb(palette.muted))
                                                .child(object.key.clone()),
                                        ),
                                )
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .h(px(54. * len.min(3) as f32))
                .flex_shrink_0(),
            );
        }
        body.child(self.fields_view(true))
    }

    fn cloud_actions(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("backup-submit")
                    .primary()
                    .small()
                    .label("保存并备份")
                    .disabled(self.busy || !self.unlocked)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.request(CloudAction::Save { upload: true }, cx)
                    })),
            )
            .child(
                Button::new("backup-save")
                    .small()
                    .label("仅保存配置")
                    .disabled(self.busy || !self.unlocked)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.request(CloudAction::Save { upload: false }, cx)
                    })),
            )
            .child(
                Button::new("restore-preview")
                    .small()
                    .label("恢复到当前位置")
                    .disabled(self.busy || !(self.current_available || self.can_create))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.request(CloudAction::Restore { new_file: false }, cx)
                    })),
            )
            .child(
                Button::new("restore-new")
                    .small()
                    .label("恢复到新文件")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.request(CloudAction::Restore { new_file: true }, cx)
                    })),
            )
    }
}

impl Render for BackupPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = crate::appearance::palette(cx);
        let mut providers = div().flex().flex_wrap().gap_2();
        for provider in BackupProvider::ALL {
            providers = providers.child(
                Button::new(("backup-provider", provider.index()))
                    .small()
                    .label(provider.label())
                    .when(self.provider == provider, |button| button.primary())
                    .disabled(self.busy || self.preview.is_some())
                    .on_click(
                        cx.listener(move |_, _, _, cx| cx.emit(BackupEvent::Select(provider))),
                    ),
            );
        }
        let form = &self.forms[self.provider.index()];
        let mut status = div().flex().flex_col().gap_1();
        if self.busy {
            let hint = if self.upload_pending {
                "配置已保存到本地，正在上传加密快照…"
            } else {
                "正在处理，请稍候…"
            };
            status = status.child(div().text_sm().text_color(rgb(palette.accent)).child(hint));
        } else {
            if let Some(feedback) = &form.feedback {
                status = status.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette.accent))
                        .child(feedback.clone()),
                );
            }
            if let Some(error) = &form.error {
                status = status.child(
                    div()
                        .text_sm()
                        .text_color(rgb(palette.error))
                        .child(error.clone()),
                );
            }
            if let Some(key) = form.last_key.clone() {
                status = status.child(
                    Button::new("copy-backup-key")
                        .ghost()
                        .xsmall()
                        .label("复制快照 Key")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(key.clone()))
                        })),
                );
            }
        }
        let (body, actions) = if let Some(preview) = &self.preview {
            (
                self.preview_body(preview, cx),
                self.preview_actions(preview, cx),
            )
        } else if self.provider == BackupProvider::Local {
            (self.local_body(cx), self.local_actions(cx))
        } else {
            (self.cloud_body(form, cx), self.cloud_actions(cx))
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .min_w_0()
            .child(div().flex_shrink_0().px_6().pb_3().child(providers))
            .child(div().flex_shrink_0().px_6().pb_2().child(status))
            .child(
                div()
                    .id((
                        "backup-scroll",
                        self.provider.index()
                            + usize::from(self.preview.is_some()) * BackupProvider::ALL.len(),
                    ))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_6()
                    .pb_4()
                    .child(body),
            )
            .child(
                div()
                    .px_6()
                    .py_3()
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(rgb(palette.line))
                    .child(actions),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{config_from_values, BackupProvider, CloudConfig, ProviderForm};
    use syncssh_core::S3Provider;

    #[test]
    fn inline_forms_parse_each_provider_without_trimming_credentials() {
        for provider in BackupProvider::ALL {
            if provider == BackupProvider::Local {
                continue;
            }
            let config = config_from_values(provider, |key| match key {
                "bucket" => "  syncssh-backups-1250000000  ".into(),
                "region" => provider
                    .s3_provider()
                    .map(S3Provider::default_region)
                    .unwrap_or("unused")
                    .into(),
                "endpoint" if provider == BackupProvider::WebDav => {
                    " https://dav.example.test/backups/ ".into()
                }
                "endpoint" => String::new(),
                "access" => "test-access".into(),
                "secret" | "password" => " secret with spaces ".into(),
                "username" => "test-user".into(),
                "token" => "temporary-test-token".into(),
                "prefix" => " syncssh/backups ".into(),
                _ => unreachable!(),
            })
            .unwrap();
            assert_eq!(config.provider().label(), provider.label());
            let source = config.source("syncssh/backups/one.vault");
            assert!(source.ends_with("syncssh/backups/one.vault"));
            for secret in [
                " secret with spaces ",
                "temporary-test-token",
                "test-access",
            ] {
                assert!(!source.contains(secret));
            }
            match &config {
                CloudConfig::S3(config) => {
                    assert_eq!(Some(config.provider), provider.s3_provider());
                    assert_eq!(config.bucket, "syncssh-backups-1250000000");
                    assert_eq!(config.secret_key, " secret with spaces ");
                    assert_eq!(
                        config.session_token.as_deref(),
                        Some("temporary-test-token")
                    );
                    assert_eq!(config.prefix, "syncssh/backups");
                }
                CloudConfig::WebDav(config) => {
                    assert_eq!(config.endpoint, "https://dav.example.test/backups/");
                    assert_eq!(config.password, " secret with spaces ");
                    assert_eq!(config.prefix, "syncssh/backups");
                }
            }
        }
    }

    #[test]
    fn incomplete_provider_forms_are_rejected_before_emitting_requests() {
        for provider in BackupProvider::ALL {
            assert!(config_from_values(provider, |_| String::new()).is_err());
        }
    }

    #[test]
    fn upload_failure_keeps_local_confirmation_without_a_stale_snapshot_key() {
        let mut form = ProviderForm {
            last_key: Some("old/object.vault".into()),
            ..Default::default()
        };
        form.local_save_complete(Some("上传失败".into()));
        assert!(form.feedback.as_deref().unwrap().contains("保存到本地"));
        assert_eq!(form.error.as_deref(), Some("上传失败"));
        assert!(form.last_key.is_none());
    }
}
