use super::*;

impl SyncSSH {
    pub(super) fn dock(&self, window: &Window, cx: &App) -> DockLayout {
        let viewport = window.viewport_size();
        let tab = self.tabs.get(self.active);
        let tools = tab.is_some_and(|tab| tab.files_visible || tab.tunnels_visible);
        let cell = tab
            .and_then(Tab::terminal)
            .map_or(8., |p| f32::from(p.read(cx).cell_width(cx)));
        let multiple = self
            .active_workspace()
            .is_some_and(|ws| matches!(ws.root, LayoutNode::Split { .. }));
        DockLayout::new(
            f32::from(viewport.width),
            f32::from(viewport.height),
            cell,
            multiple,
            tools,
        )
    }

    fn session_toolbar(&self, tab: &Tab, cx: &mut Context<Self>) -> Div {
        let palette = crate::appearance::palette(cx);
        let connected = tab.session_state == Some(SessionStatus::Connected);
        let active =
            connected || (!tab.remote && tab.terminal().is_some_and(|p| !p.read(cx).is_exited()));
        let mut toolbar = row()
            .h(px(36.))
            .gap_1()
            .px_3()
            .min_w_0()
            .flex_shrink_0()
            .border_b_1()
            .border_color(palette.color(LINE))
            .bg(palette.color(PANEL))
            .child(
                div()
                    .size(px(7.))
                    .rounded_full()
                    .bg(palette.color(if active { MINT } else { 0xf1bd72 })),
            )
            .child(
                palette
                    .text(tab.endpoint(), 0xe1eaf8, 12.)
                    .flex_1()
                    .ml_1()
                    .min_w_0()
                    .truncate(),
            );
        if tab.remote {
            toolbar = toolbar
                .child(
                    Button::new("files")
                        .ghost()
                        .small()
                        .label("文件")
                        .icon(IconName::Folder)
                        .selected(tab.files_visible)
                        .disabled(tab.sftp.is_none())
                        .tooltip("SFTP 文件传输")
                        .on_click(cx.listener(|this, _, w, cx| this.toggle_sftp(w, cx))),
                )
                .child(
                    Button::new("tunnels")
                        .ghost()
                        .small()
                        .label("隧道")
                        .selected(tab.tunnels_visible)
                        .disabled(tab.tunnel_pane.is_none())
                        .tooltip("管理当前 SSH 会话的端口转发")
                        .on_click(cx.listener(|this, _, w, cx| this.toggle_tunnels(w, cx))),
                );
        }
        toolbar
            .child(
                Button::new("split-current-right")
                    .ghost()
                    .small()
                    .label("↔")
                    .tooltip("左右分屏")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.split_active(SplitDirection::Vertical, w, cx)
                    })),
            )
            .child(
                Button::new("split-current-below")
                    .ghost()
                    .small()
                    .label("↕")
                    .tooltip("上下分屏")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.split_active(SplitDirection::Horizontal, w, cx)
                    })),
            )
    }

    fn render_layout(
        &self,
        node: &LayoutNode,
        multiple: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = crate::appearance::palette(cx);
        match node {
            LayoutNode::Pane(id) => {
                let id = *id;
                let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) else {
                    return div().into_any_element();
                };
                let selected = self.tabs.get(self.active).is_some_and(|tab| tab.id == id);
                let disconnected = tab
                    .session_state
                    .as_ref()
                    .is_some_and(|state| *state != SessionStatus::Connected);
                let mut pane = column()
                    .id(("workspace-pane", id))
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .capture_any_mouse_down(
                        cx.listener(move |this, _, _, cx| this.select_pane(id, cx)),
                    );
                if multiple {
                    pane = pane
                        .border_1()
                        .border_color(palette.color(if selected { MINT } else { LINE }))
                        .child(
                            row()
                                .id(("pane-title", id))
                                .w_full()
                                .min_w_0()
                                .h(px(28.))
                                .flex_shrink_0()
                                .px_2()
                                .gap_1()
                                .bg(palette.color(if selected { 0x1b2e3e } else { 0x101927 }))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.select_pane(id, cx);
                                    this.focus_terminal(w, cx);
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(palette.color(if disconnected {
                                            0xf1bd72
                                        } else if selected {
                                            0xecf4ff
                                        } else {
                                            MUTED
                                        }))
                                        .child(format!("{} {}", tab.icon(), tab.title)),
                                )
                                .child(
                                    Button::new(("close-pane", id))
                                        .ghost()
                                        .xsmall()
                                        .label("×")
                                        .tooltip("关闭此窗格")
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            cx.stop_propagation();
                                            this.close_panes(&[id], w, cx);
                                        })),
                                ),
                        );
                }
                let content = match &tab.content {
                    TabContent::Terminal { pane, .. } => pane.clone().into_any_element(),
                    TabContent::Connection(attempt) => self.connection_view(id, attempt, cx),
                };
                pane.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .size_full()
                        .child(content),
                )
                .into_any_element()
            }
            LayoutNode::Split {
                id,
                direction,
                first,
                second,
            } => {
                let axis = match direction {
                    SplitDirection::Horizontal => Axis::Vertical,
                    SplitDirection::Vertical => Axis::Horizontal,
                };
                let mut group = ResizablePanelGroup::new(("terminal-split", *id)).axis(axis);
                if let Some(state) = self.split_states.get(id) {
                    group = group.with_state(state);
                }
                group
                    .child(
                        resizable_panel()
                            .size_range(px(80.)..Pixels::MAX)
                            .child(self.render_layout(first, multiple, cx)),
                    )
                    .child(
                        resizable_panel()
                            .size_range(px(80.)..Pixels::MAX)
                            .child(self.render_layout(second, multiple, cx)),
                    )
                    .into_any_element()
            }
        }
    }
}
impl Render for SyncSSH {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = crate::appearance::palette(cx);
        let dock = self.dock(_window, cx);
        let mut tabbar = row()
            .id("workspace-tabs")
            .h(px(38.))
            .flex_shrink_0()
            .min_w_0()
            .overflow_x_scroll()
            .gap_1()
            .px_3()
            .bg(palette.color(0x0e1725))
            .border_b_1()
            .border_color(palette.color(LINE));
        for workspace in &self.workspaces {
            let Some(tab) = self.tabs.iter().find(|tab| tab.id == workspace.focused) else {
                continue;
            };
            let workspace_id = workspace.id;
            let focused = workspace.focused;
            let selected = self
                .active_workspace()
                .is_some_and(|w| w.id == workspace_id);
            let count = workspace.root.panes().len();
            tabbar = tabbar.child(
                row()
                    .id(("tab", workspace_id))
                    .h(px(30.))
                    .flex_shrink_0()
                    .px_3()
                    .gap_4()
                    .rounded_md()
                    .bg(palette.color(if selected { 0x22324a } else { 0x111b2a }))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.select_pane(focused, cx);
                        this.focus_terminal(w, cx);
                        cx.notify();
                    }))
                    .child(
                        palette.text(
                            format!(
                                "{}  {}{}",
                                tab.icon(),
                                tab.title,
                                if count > 1 {
                                    format!(" · {count} 窗格")
                                } else {
                                    String::new()
                                }
                            ),
                            if tab
                                .session_state
                                .as_ref()
                                .is_some_and(|state| *state != SessionStatus::Connected)
                            {
                                0xf1bd72
                            } else if selected {
                                0xecf4ff
                            } else {
                                MUTED
                            },
                            12.,
                        ),
                    )
                    .child(
                        Button::new(("close-tab", workspace_id))
                            .ghost()
                            .xsmall()
                            .label("×")
                            .tooltip("关闭此工作区及其中所有会话")
                            .on_click(cx.listener(move |this, _, w, cx| {
                                cx.stop_propagation();
                                if let Some(workspace) =
                                    this.workspaces.iter().find(|w| w.id == workspace_id)
                                {
                                    let ids = workspace.root.panes();
                                    this.close_panes(&ids, w, cx);
                                }
                            })),
                    ),
            );
        }
        tabbar = tabbar.child(
            Button::new("new-tab")
                .ghost()
                .label("＋")
                .on_click(cx.listener(|this, _, w, cx| this.new_local(w, cx))),
        );
        let layout = self
            .active_workspace()
            .map(|workspace| workspace.root.clone());
        let workspace = layout
            .as_ref()
            .map(|node| self.render_layout(node, node.panes().len() > 1, cx));
        let terminal = if let Some(tab) = self.tabs.get(self.active) {
            let mut area = column().size_full().min_h_0();
            let pane = tab.terminal();
            if pane.is_some() {
                area = area.child(self.session_toolbar(tab, cx));
            }
            if pane.is_some()
                && tab.remote
                && (!matches!(tab.session_state, Some(SessionStatus::Connected))
                    || tab.reconnect_notice.is_some())
            {
                let id = tab.id;
                let connected = matches!(tab.session_state, Some(SessionStatus::Connected));
                let mut label = if let Some(notice) = &tab.reconnect_notice {
                    notice.clone()
                } else {
                    match &tab.session_state {
                        Some(SessionStatus::Connected) => "SSH 已连接".into(),
                        Some(SessionStatus::Exited { exit_code }) => format!(
                            "远端 Shell 已退出{}",
                            exit_code
                                .map(|code| format!("（{code}）"))
                                .unwrap_or_default()
                        ),
                        Some(SessionStatus::Disconnected { reason }) => {
                            format!("连接已断开：{reason}")
                        }
                        _ => "SSH 已关闭".into(),
                    }
                };
                if tab.retry_at.is_some() {
                    label.push_str(&format!(" · 等待重试（{}/5）", tab.retry_count + 1));
                }
                let mut bar = row()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .flex_shrink_0()
                    .bg(palette.color(0x111d2d))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(palette.color(if connected { MINT } else { 0xf1bd72 }))
                            .child(label),
                    )
                    .child(
                        Button::new("auto-reconnect")
                            .xsmall()
                            .ghost()
                            .label(format!(
                                "{} 自动重连",
                                if tab.auto_reconnect { "☑" } else { "☐" }
                            ))
                            .disabled(self.busy)
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.toggle_auto_reconnect(id, w, cx)
                            })),
                    );
                if !connected {
                    bar = bar.child(
                        Button::new("reconnect")
                            .small()
                            .label("重新连接")
                            .disabled(tab.reconnecting)
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.reconnect_tab(id, false, w, cx)
                            })),
                    );
                    if tab.reconnecting || tab.retry_at.is_some() {
                        bar =
                            bar.child(
                                Button::new("stop-reconnect")
                                    .small()
                                    .ghost()
                                    .label("停止重试")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.cancel_reconnect(id, cx)
                                    })),
                            );
                    }
                }
                area = area.child(bar);
            } else if !tab.remote && pane.is_some_and(|pane| pane.read(cx).is_exited()) {
                area = area.child(
                    row()
                        .px_3()
                        .py_2()
                        .gap_3()
                        .flex_shrink_0()
                        .child(palette.text("本地 Shell 已退出", MUTED, 12.))
                        .child(
                            Button::new("restart-local")
                                .small()
                                .label("新建本地终端")
                                .on_click(cx.listener(|this, _, w, cx| this.new_local(w, cx))),
                        ),
                );
            }
            let terminal = div()
                .size_full()
                .min_h_0()
                .min_w_0()
                .overflow_hidden()
                .children(workspace);
            let tool = if tab.files_visible {
                tab.files
                    .clone()
                    .map(|p| ("SFTP 文件", p.into_any_element()))
            } else if tab.tunnels_visible {
                tab.tunnel_pane
                    .clone()
                    .map(|p| ("SSH 隧道", p.into_any_element()))
            } else {
                None
            };
            let mut body = div().flex_1().min_h_0().min_w_0().overflow_hidden();
            if let Some((name, tool)) = tool {
                let panel = column()
                    .size_full()
                    .overflow_hidden()
                    .bg(palette.color(PANEL))
                    .child(
                        row()
                            .h(px(32.))
                            .px_2()
                            .gap_2()
                            .flex_shrink_0()
                            .border_b_1()
                            .border_color(palette.color(LINE))
                            .child(palette.text(name, MINT, 12.))
                            .child(
                                palette
                                    .text(tab.endpoint(), MUTED, 12.)
                                    .truncate()
                                    .flex_1()
                                    .min_w_0(),
                            )
                            .child(
                                Button::new("close-tools")
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Close)
                                    .tooltip("关闭工具面板")
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        if let Some(tab) = this.tabs.get_mut(this.active) {
                                            tab.files_visible = false;
                                            tab.tunnels_visible = false;
                                        }
                                        this.focus_terminal(w, cx);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().flex_1().min_h_0().overflow_hidden().child(tool));
                let (axis, state, min_term, tool_size, min_tool, max_tool) = if dock.bottom {
                    (Axis::Vertical, &self.bottom_dock, 144., 410., 350., 620.)
                } else {
                    let width = f32::from(_window.viewport_size().width)
                        - if dock.compact || self.preferences.sidebar_collapsed {
                            48.
                        } else {
                            244.
                        };
                    let max_tool = (width - dock.terminal_min.min(width - 356.)).clamp(356., 640.);
                    (
                        Axis::Horizontal,
                        &self.side_dock,
                        dock.terminal_min.min(width - 356.),
                        420_f32.min(max_tool),
                        356.,
                        max_tool,
                    )
                };
                body = body.child(
                    ResizablePanelGroup::new("workspace-tools")
                        .axis(axis)
                        .with_state(state)
                        .child(
                            resizable_panel()
                                .size_range(px(min_term)..Pixels::MAX)
                                .child(terminal),
                        )
                        .child(
                            resizable_panel()
                                .size(px(tool_size))
                                .size_range(px(min_tool)..px(max_tool))
                                .child(panel),
                        ),
                );
            } else {
                body = body.child(terminal);
            }
            area.child(body).into_any_element()
        } else {
            column()
                .size_full()
                .items_center()
                .justify_center()
                .gap_4()
                .child(palette.text("◈", MINT, 48.))
                .child(palette.text("SyncSSH", 0xe1edfe, 23.))
                .child(palette.text(
                    "开启本地 Shell，或双击左侧服务器建立 SSH 连接。",
                    MUTED,
                    14.,
                ))
                .child(
                    Button::new("empty-new")
                        .primary()
                        .label("打开本地终端")
                        .on_click(cx.listener(|this, _, w, cx| this.new_local(w, cx))),
                )
                .into_any_element()
        };
        let sidebar = self.sidebar(dock.compact || self.preferences.sidebar_collapsed, cx);
        let panel = self.panel_view(_window, cx);
        column()
            .relative()
            .size_full()
            .bg(palette.color(BG))
            .text_color(palette.color(0xe1eaf8))
            .font_family(cx.theme().font_family.clone())
            .on_action(cx.listener(|this, _: &NewTab, w, cx| {
                if this.panel.is_none() {
                    this.new_local(w, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &LockVault, w, cx| this.lock(w, cx)))
            .on_action(cx.listener(|this, _: &ToggleSidebar, w, cx| {
                if this.panel.is_none() {
                    this.toggle_sidebar(w, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, w, cx| {
                if this.panel.is_none() {
                    this.open_panel(Panel::Settings, w, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SplitHorizontal, w, cx| {
                this.split_active(SplitDirection::Horizontal, w, cx)
            }))
            .on_action(cx.listener(|this, _: &SplitVertical, w, cx| {
                this.split_active(SplitDirection::Vertical, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ClosePane, w, cx| {
                if let Some(id) = this.tabs.get(this.active).map(|tab| tab.id) {
                    this.close_panes(&[id], w, cx);
                }
            }))
            .child(
                row().flex_1().min_h_0().items_start().child(sidebar).child(
                    column()
                        .flex_1()
                        .h_full()
                        .min_w_0()
                        .child(tabbar)
                        .child(div().flex_1().min_h_0().overflow_hidden().child(terminal)),
                ),
            )
            .when(
                self.panel.is_none() && (self.busy || self.error.is_some() || self.status_warning),
                |root| {
                    root.child(
                        row()
                            .h(px(26.))
                            .px_3()
                            .gap_2()
                            .flex_shrink_0()
                            .bg(palette.color(PANEL))
                            .border_t_1()
                            .border_color(palette.color(LINE))
                            .child(
                                palette
                                    .text(
                                        self.error.clone().unwrap_or_else(|| self.status.clone()),
                                        if self.error.is_some() {
                                            0xffb2bd
                                        } else if self.status_warning {
                                            0xf1bd72
                                        } else {
                                            MUTED
                                        },
                                        11.,
                                    )
                                    .flex_1(),
                            )
                            .when(!self.busy, |bar| {
                                bar.child(
                                    Button::new("dismiss-status")
                                        .ghost()
                                        .xsmall()
                                        .label("×")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.error = None;
                                            this.status_warning = false;
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                },
            )
            .when(self.panel.is_some(), |r| r.child(panel))
    }
}
