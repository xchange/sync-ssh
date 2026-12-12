use super::*;

impl SyncSSH {
    fn sidebar_footer(&self, collapsed: bool, cx: &mut Context<Self>) -> AnyElement {
        let palette = crate::appearance::palette(cx);
        column()
            .p_2()
            .flex_shrink_0()
            .gap_2()
            .border_t_1()
            .border_color(palette.color(LINE))
            .child(
                Button::new("vault-shortcut")
                    .small()
                    .ghost()
                    .when(collapsed, |b| b.icon(IconName::CircleUser))
                    .when(!collapsed, |b| {
                        b.w_full().label(if self.master.is_some() {
                            "锁定凭据库"
                        } else {
                            self.vault_label()
                        })
                    })
                    .tooltip(if self.master.is_some() {
                        "锁定凭据库并关闭远程会话"
                    } else {
                        "打开凭据库"
                    })
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.master.is_some() {
                            this.lock(w, cx)
                        } else {
                            this.open_panel(Panel::Unlock, w, cx)
                        }
                    })),
            )
            .child(
                Button::new("sidebar-settings")
                    .ghost()
                    .small()
                    .icon(IconName::Settings)
                    .when(!collapsed, |button| button.label("设置").w_full())
                    .tooltip("设置 · ⌘, / Ctrl+,")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_panel(Panel::Settings, window, cx)
                    })),
            )
            .child(
                row()
                    .justify_center()
                    .gap_1()
                    .child(
                        div()
                            .size(px(5.))
                            .rounded_full()
                            .bg(palette.color(if self.master.is_some() { MINT } else { MUTED })),
                    )
                    .child(palette.text(
                        concat!("v", env!("CARGO_PKG_VERSION")),
                        MUTED,
                        if collapsed { 8. } else { 10. },
                    )),
            )
            .into_any_element()
    }

    pub(super) fn sidebar(&self, collapsed: bool, cx: &mut Context<Self>) -> AnyElement {
        let palette = crate::appearance::palette(cx);
        if collapsed {
            return column()
                .w(px(48.))
                .h_full()
                .flex_shrink_0()
                .bg(palette.color(PANEL))
                .border_r_1()
                .border_color(palette.color(LINE))
                .child(
                    column()
                        .p_2()
                        .gap_3()
                        .child(
                            Button::new("expand-sidebar")
                                .ghost()
                                .small()
                                .icon(IconName::PanelLeftOpen)
                                .tooltip("展开侧栏 · ⌘B / Ctrl+Shift+B")
                                .on_click(cx.listener(|this, _, w, cx| this.toggle_sidebar(w, cx))),
                        )
                        .child(
                            Button::new("rail-connections")
                                .ghost()
                                .small()
                                .icon(IconName::Folder)
                                .tooltip("服务器连接")
                                .on_click(cx.listener(|this, _, w, cx| {
                                    this.toggle_sidebar(w, cx);
                                    if this.master.is_none() {
                                        this.open_panel(Panel::Unlock, w, cx);
                                    }
                                })),
                        )
                        .child(
                            Button::new("rail-local")
                                .ghost()
                                .small()
                                .icon(IconName::SquareTerminal)
                                .tooltip("新建本地终端")
                                .on_click(cx.listener(|this, _, w, cx| this.new_local(w, cx))),
                        )
                        .child(
                            Button::new("rail-add")
                                .ghost()
                                .small()
                                .icon(IconName::Plus)
                                .tooltip("添加 SSH 连接")
                                .on_click(
                                    cx.listener(|this, _, w, cx| this.edit_server(None, w, cx)),
                                ),
                        ),
                )
                .child(div().flex_1())
                .child(self.sidebar_footer(true, cx))
                .into_any_element();
        }
        let query = self.search.read(cx).value().to_lowercase();
        let mut groups: BTreeMap<String, Vec<&ServerProfile>> = BTreeMap::new();
        for server in &self.data.servers {
            if matches_server(server, &query) {
                groups
                    .entry(if server.group.is_empty() {
                        "未分组".into()
                    } else {
                        server.group.clone()
                    })
                    .or_default()
                    .push(server);
            }
        }
        let mut list = column().gap_2();
        if self.master.is_none() {
            list = list.child(
                column()
                    .p_4()
                    .gap_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(palette.color(LINE))
                    .child(palette.text(self.vault_label(), 0xdbe8fb, 14.))
                    .child(palette.text(
                        if self.vault.can_create() {
                            "创建后即可加密保存服务器。"
                        } else if self.vault.exists() {
                            "用主密码解锁服务器与凭据。"
                        } else {
                            "重新连接设备或从备份恢复。"
                        },
                        MUTED,
                        12.,
                    ))
                    .child(
                        Button::new("unlock-side")
                            .label(if self.vault.can_create() {
                                "创建凭据库"
                            } else if self.vault.exists() {
                                "解锁凭据库"
                            } else {
                                "打开或恢复"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_panel(Panel::Unlock, window, cx)
                            })),
                    ),
            );
        } else if self.data.servers.is_empty() {
            list = list.child(
                column()
                    .p_4()
                    .gap_2()
                    .child(palette.text("你的服务器，从这里开始", 0xc1d1e9, 14.))
                    .child(palette.text("添加密码或私钥 / 证书连接。", MUTED, 12.)),
            );
        }
        if groups.is_empty() && self.master.is_some() && !self.data.servers.is_empty() {
            list = list.child(palette.text("没有匹配的服务器", MUTED, 13.));
        }
        for (group, servers) in groups {
            list = list.child(palette.text(group, MUTED, 12.).px_2());
            for server in servers {
                let connect_id = server.id.clone();
                let selected = self.selected_server.as_ref() == Some(&server.id);
                let connected = self.tabs.iter().any(|t| {
                    t.profile_id.as_ref() == Some(&server.id)
                        && t.session_state == Some(SessionStatus::Connected)
                        && t.connection_identity
                            .as_ref()
                            .is_some_and(|e| e.matches(server))
                });
                let edit_id = server.id.clone();
                let split_horizontal_id = server.id.clone();
                let split_vertical_id = server.id.clone();
                let row_id = SharedString::from(format!("server-{}", server.id));
                let edit_btn_id = SharedString::from(format!("edit-{}", server.id));
                let kind = match &server.credential {
                    Credential::Password { .. } => "PASSWORD",
                    Credential::PrivateKey { .. } => "SSH KEY",
                    Credential::Agent => "AGENT",
                };
                list = list.child(
                    column()
                        .id(row_id)
                        .tab_index(0)
                        .when(selected, |row| row.track_focus(&self.server_focus))
                        .p_2()
                        .gap_1()
                        .rounded_lg()
                        .bg(palette.color(0x142033))
                        .border_1()
                        .border_color(palette.color(if selected { MINT } else { 0x24344e }))
                        .focus(|s| s.border_color(palette.color(MINT)))
                        .cursor_pointer()
                        .hover(|s| s.bg(palette.color(0x1b2d44)))
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            if event.click_count() == 2 || matches!(event, ClickEvent::Keyboard(_))
                            {
                                this.connect(&connect_id, window, cx);
                            } else {
                                this.selected_server = Some(connect_id.clone());
                                window.focus(&this.server_focus);
                                cx.notify();
                            }
                        }))
                        .child(
                            row()
                                .justify_between()
                                .child(
                                    palette
                                        .text(server.name.clone(), 0xe6effe, 14.)
                                        .flex_1()
                                        .min_w_0()
                                        .truncate(),
                                )
                                .child(
                                    Button::new(edit_btn_id)
                                        .ghost()
                                        .xsmall()
                                        .label("•••")
                                        .tooltip("编辑服务器")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.edit_server(Some(edit_id.clone()), window, cx);
                                        })),
                                ),
                        )
                        .child(
                            palette
                                .text(Endpoint::from(server).to_string(), MUTED, 12.)
                                .truncate(),
                        )
                        .child(
                            row()
                                .gap_1()
                                .child(
                                    palette
                                        .text(
                                            if connected { "● 已连接" } else { kind },
                                            if connected { MINT } else { MUTED },
                                            11.,
                                        )
                                        .flex_1(),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "split-horizontal-{}",
                                        server.id
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .label("↕")
                                    .tooltip("在当前窗格下方连接此服务器")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        cx.stop_propagation();
                                        this.split_profile(
                                            &split_horizontal_id,
                                            SplitDirection::Horizontal,
                                            w,
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "split-vertical-{}",
                                        server.id
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .label("↔")
                                    .tooltip("在当前窗格右侧连接此服务器")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        cx.stop_propagation();
                                        this.split_profile(
                                            &split_vertical_id,
                                            SplitDirection::Vertical,
                                            w,
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                );
            }
        }
        column()
            .w(px(244.))
            .flex_shrink_0()
            .h_full()
            .bg(palette.color(PANEL))
            .border_r_1()
            .border_color(palette.color(LINE))
            .child(
                row()
                    .h(px(48.))
                    .px_3()
                    .gap_2()
                    .child(palette.text("SyncSSH", 0xf1f7ff, 17.).flex_1())
                    .child(
                        Button::new("collapse-sidebar")
                            .ghost()
                            .small()
                            .icon(IconName::PanelLeftClose)
                            .tooltip("收起侧栏 · ⌘B / Ctrl+Shift+B")
                            .on_click(cx.listener(|this, _, w, cx| this.toggle_sidebar(w, cx))),
                    ),
            )
            .child(
                column()
                    .px_4()
                    .gap_3()
                    .child(
                        row()
                            .gap_1()
                            .child(
                                Button::new("local-sidebar")
                                    .label("＋ 本地终端")
                                    .on_click(cx.listener(|this, _, w, cx| this.new_local(w, cx))),
                            )
                            .child(
                                Button::new("split-local-horizontal")
                                    .ghost()
                                    .small()
                                    .label("↕")
                                    .tooltip("在当前窗格下方新建本地终端")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        this.split_local(SplitDirection::Horizontal, w, cx)
                                    })),
                            )
                            .child(
                                Button::new("split-local-vertical")
                                    .ghost()
                                    .small()
                                    .label("↔")
                                    .tooltip("在当前窗格右侧新建本地终端")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        this.split_local(SplitDirection::Vertical, w, cx)
                                    })),
                            ),
                    )
                    .child(
                        row()
                            .mt_3()
                            .justify_between()
                            .child(palette.text("服务器连接", MUTED, 11.))
                            .child(
                                Button::new("add-server")
                                    .ghost()
                                    .xsmall()
                                    .label("＋")
                                    .on_click(
                                        cx.listener(|this, _, w, cx| this.edit_server(None, w, cx)),
                                    ),
                            ),
                    )
                    .when(self.master.is_some(), |d| {
                        d.child(Input::new(&self.search).small())
                    }),
            )
            .child(
                div()
                    .id("servers-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_4()
                    .child(list),
            )
            .child(self.sidebar_footer(false, cx))
            .into_any_element()
    }
}
pub(super) fn matches_server(s: &ServerProfile, query: &str) -> bool {
    query.is_empty()
        || [&s.name, &s.host, &s.group, &s.username]
            .iter()
            .any(|field| field.to_lowercase().contains(query))
}
