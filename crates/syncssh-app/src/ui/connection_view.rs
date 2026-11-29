use super::*;
use syncssh_session::SshConnectStage;

pub(super) struct ConnectionAttempt {
    pub(super) endpoint: String,
    pub(super) focus: FocusHandle,
    pub(super) stages: Vec<SshConnectStage>,
    pub(super) state: AttemptState,
    pub(super) cancel: Option<flume::Sender<()>>,
}

pub(super) enum AttemptState {
    Connecting,
    Verify(HostKey),
    Failed(String),
}

impl SyncSSH {
    pub(super) fn connection_view(
        &self,
        id: u64,
        attempt: &ConnectionAttempt,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = crate::appearance::palette(cx);
        let (heading, status_color) = match &attempt.state {
            AttemptState::Connecting => ("正在建立 SSH 连接", palette.accent),
            AttemptState::Verify(_) => ("核对 SSH 主机指纹", palette.warning),
            AttemptState::Failed(_) => ("SSH 连接失败", palette.error),
        };
        let mut content = column()
            .w_full()
            .min_w_0()
            .p_4()
            .gap_3()
            .whitespace_normal()
            .child(div().text_lg().text_color(rgb(status_color)).child(heading))
            .child(div().text_sm().child(attempt.endpoint.clone()));

        let mut history = column()
            .gap_1()
            .border_l_1()
            .border_color(rgb(palette.line))
            .pl_3();
        for (index, stage) in attempt.stages.iter().enumerate() {
            let color = if index + 1 == attempt.stages.len() {
                status_color
            } else {
                palette.muted
            };
            history = history.child(div().text_sm().text_color(rgb(color)).child(stage.label()));
        }
        if !attempt.stages.is_empty() {
            content = content.child(history);
        }

        content = match &attempt.state {
            AttemptState::Connecting => content,
            AttemptState::Failed(reason) => {
                content.child(div().text_sm().child(reason.clone())).child(
                    row().child(
                        Button::new(("retry-connection", id))
                            .small()
                            .label("重新连接")
                            .on_click(
                                cx.listener(move |this, _, w, cx| this.retry_connection(id, w, cx)),
                            ),
                    ),
                )
            }
            AttemptState::Verify(key) => content
                .child(
                    column()
                        .gap_1()
                        .text_sm()
                        .child(format!("密钥算法　{}", key.algorithm))
                        .child(format!("指纹　{}", key.fingerprint)),
                )
                .child(
                    div()
                        .text_sm()
                        .child("请通过服务器控制台或管理员核对指纹，确认一致后再继续。"),
                )
                .child(
                    row()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            Button::new(("accept-host-key", id))
                                .small()
                                .primary()
                                .label("信任并连接")
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.accept_host_key(id, w, cx)
                                })),
                        )
                        .child(
                            Button::new(("reject-host-key", id))
                                .small()
                                .label("取消连接")
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.reject_host_key(id, cx)),
                                ),
                        ),
                ),
        };

        div()
            .id(("connection-attempt", id))
            .track_focus(&attempt.focus)
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .bg(rgb(palette.bg))
            .text_color(rgb(palette.text))
            .child(content)
            .into_any_element()
    }
}
