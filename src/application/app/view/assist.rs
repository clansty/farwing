use super::*;
use crate::account::assist::{SavedKind, normalize_connect_id};
use crate::application::app::assist::{DeletePrompt, FavoriteEditor};
use crate::application::app::assist_link;

impl DeviceCenterApp {
    /// 处理系统按 `uuremote://` 协议注册拉起的协助链接：切到「开始协助」页、
    /// 填好设备 ID 和验证码，然后走与手动输入完全一样的连接流程。界面还在登录、
    /// 登出或别的写操作时先排队；未登录就只填内容，不代替用户按下连接。
    pub(in crate::application::app) fn tick_assist_link(&mut self) {
        let settled = !self.needs_edition_choice
            && !self.exit_requested
            && !self.editions.iter().any(|state| {
                state.assist.password_prompt.is_some()
                    || state.assist.busy
                    || state.logout_pending
                    || state.login_running
                    || state.login_restoring
                    || state.mutation_pending
            });
        let Some(activation) = assist_link::take(settled) else {
            return;
        };
        let link = match activation {
            assist_link::Activation::Failed(message) => {
                // 登录页不画协助弹窗，未登录时把原因留在登录页上。
                if !self.any_signed_in() {
                    self.edition_mut(self.active_login_edition).login_error = Some(message);
                } else {
                    self.edition_mut(self.center_ui.assist_edition)
                        .assist
                        .fail(message);
                }
                return;
            }
            assist_link::Activation::Link(link) => link,
        };
        if !self.is_edition_enabled(link.edition) {
            let notice = format!(
                "收到{}远程协助链接，请在设置中开启该版本后再试",
                link.edition.label()
            );
            if !self.any_signed_in() {
                self.edition_mut(self.active_login_edition).login_error = Some(notice);
            } else {
                self.status = StatusMessage::warning(notice);
            }
            return;
        }
        self.center_ui.assist_edition = link.edition;
        self.center_ui.page = Page::Assist;
        if !self.edition_state(link.edition).is_signed_in() {
            {
                let assist = &mut self.edition_mut(link.edition).assist;
                assist.connect_id.clone_from(&link.connect_id);
                assist.direct_code.clone_from(&link.code);
                assist.code.clear();
                assist.message = "协助链接已填入，登录后点「连接」开始".into();
                assist.message_until = None;
            }
            if !self.any_signed_in() {
                self.active_login_edition = link.edition;
            } else {
                self.login_modal_edition = Some(link.edition);
            }
            return;
        }
        self.request_assist_connect(link.edition, link.connect_id, link.code);
    }

    pub(super) fn assist_page(&mut self, ui: &mut egui::Ui, favorites: bool) {
        let edition = self.center_ui.active_assist_edition(self.edition_settings);
        {
            let assist = &mut self.edition_mut(edition).assist;
            if let Some(deadline) = assist.message_until {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    assist.message.clear();
                    assist.message_until = None;
                } else {
                    ui.ctx().request_repaint_after(remaining);
                }
            }
        }
        ui.horizontal(|ui| {
            ui.set_min_height(theme::CONTROL_HEIGHT);
            ui.label(
                RichText::new(if favorites {
                    "收藏设备"
                } else {
                    "远程协助"
                })
                .size(theme::TITLE)
                .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let signed_in = self.edition_state(edition).is_signed_in();
                if signed_in {
                    if self.edition_state(edition).assist.loading {
                        ui.add_sized(
                            [theme::CONTROL_HEIGHT, theme::CONTROL_HEIGHT],
                            egui::Spinner::new().size(18.0),
                        );
                    } else if assist_components::glyph(ui, Icon::Refresh, "刷新记录", MUTED)
                        .clicked()
                    {
                        self.request_assist_refresh(edition);
                    }
                    if favorites
                        && ui
                            .add_enabled(
                                !self.edition_state(edition).assist.busy,
                                login_button("添加收藏"),
                            )
                            .clicked()
                    {
                        self.edition_mut(edition).assist.favorite_editor = Some(FavoriteEditor {
                            id: String::new(),
                            remark: String::new(),
                            editing: false,
                            code: String::new(),
                            code_changed: false,
                            focus: true,
                        });
                    }
                }
                self.active_view(ui);
            });
        });
        if self.dual_enabled() {
            ui.add_space(6.0);
            self.edition_tab_bar(ui, edition, |app, next| {
                app.center_ui.assist_edition = next;
            });
        }
        if !self.edition_state(edition).is_signed_in() {
            ui.add_space(28.0);
            crate::ui::controls::section_frame()
                .inner_margin(egui::Margin::same(24))
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "当前未登录{}（{}）",
                                edition.label(),
                                edition.brand_name()
                            ))
                            .size(theme::SECTION)
                            .strong(),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!(
                                "登录后可使用{}的{}功能。",
                                edition.brand_name(),
                                if favorites { "收藏设备" } else { "远程协助" }
                            ))
                            .color(MUTED),
                        );
                        ui.add_space(14.0);
                        if ui
                            .add(primary(&format!("登录{}", edition.label())))
                            .clicked()
                        {
                            self.login_modal_edition = Some(edition);
                        }
                    });
                });
            return;
        }
        self.assist_page_notices(ui, edition, favorites);
        ui.add_space(18.0);
        let available = {
            let state = self.edition_state(edition);
            !state.assist.busy && !state.logout_pending && !state.mutation_pending
        };
        let mut connect = None;
        if favorites {
            connect = self.assist_favorite_records(ui, edition, available);
        } else {
            crate::ui::controls::page_scroll(("assist-page", edition)).show(ui, |ui| {
                self.host_assist_controls(ui, edition);
                ui.add_space(16.0);
                crate::ui::controls::section_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    assist_components::header(
                        ui,
                        "远控伙伴设备",
                        Some("通过伙伴的设备 ID 发起远程连接"),
                        |_| {},
                    );
                    ui.separator();
                    egui::Frame::new()
                        .inner_margin(theme::ASSIST_CARD_MARGIN)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 8.0;
                            let (changed, requested, pair) = {
                                let assist = &mut self.edition_mut(edition).assist;
                                let (changed, requested) = assist_components::connect_inputs(
                                    ui,
                                    &mut assist.connect_id,
                                    &mut assist.direct_code,
                                    available,
                                );
                                if changed {
                                    assist.connect_error = None;
                                }
                                let pair = requested.then(|| {
                                    (assist.connect_id.clone(), assist.direct_code.clone())
                                });
                                (changed, requested, pair)
                            };
                            let _ = (changed, requested);
                            if let Some(pair) = pair {
                                connect = Some(pair);
                            }
                            ui.add_space(20.0);
                            ui.separator();
                            ui.add_space(8.0);
                            if let Some(recent) = self.assist_recent_records(ui, edition, available)
                            {
                                connect = Some(recent);
                            }
                        });
                });
            });
        }
        if let Some((id, code)) = connect {
            self.request_assist_connect(edition, id, code);
        }
    }

    fn assist_recent_records(
        &mut self,
        ui: &mut egui::Ui,
        edition: Edition,
        available: bool,
    ) -> Option<(String, String)> {
        let mut items = self
            .edition_state(edition)
            .assist
            .lists
            .as_ref()
            .map(|l| l.recent.clone())
            .unwrap_or_default();
        items.sort_by(|a, b| {
            b.last_connected_at
                .cmp(&a.last_connected_at)
                .then_with(|| a.connect_id.cmp(&b.connect_id))
        });
        ui.horizontal(|ui| {
            ui.set_min_height(theme::CONTROL_HEIGHT);
            ui.label(RichText::new("最近连接").strong());
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(
                        available && !items.is_empty(),
                        crate::ui::controls::quiet_button("清空记录"),
                    )
                    .on_disabled_hover_text(if items.is_empty() {
                        "暂无可清空的连接记录"
                    } else {
                        "正在处理协助操作，请稍候"
                    })
                    .clicked()
                {
                    self.edition_mut(edition).assist.delete_prompt = Some(DeletePrompt::Recent);
                }
            });
        });
        if items.is_empty() {
            self.assist_records_empty(ui, edition, false);
        }
        let mut connect = None;
        if let Some((index, action)) = assist_components::recent_grid(ui, &items, available) {
            let item = &items[index];
            match action {
                assist_components::RecentAction::Connect => {
                    connect = Some((item.connect_id.clone(), String::new()))
                }
                assist_components::RecentAction::Remove => {
                    self.edition_mut(edition).assist.delete_prompt =
                        Some(DeletePrompt::Device(SavedKind::Recent, item.clone()))
                }
                assist_components::RecentAction::Favorite if item.is_favorite => {
                    self.edition_mut(edition).assist.delete_prompt =
                        Some(DeletePrompt::Device(SavedKind::Favorites, item.clone()))
                }
                assist_components::RecentAction::Favorite => {
                    self.edition_mut(edition).assist.favorite_editor = Some(FavoriteEditor {
                        id: item.connect_id.clone(),
                        remark: item.remark.clone(),
                        editing: false,
                        code: item.saved_code.clone(),
                        code_changed: false,
                        focus: true,
                    })
                }
            }
        }
        connect
    }

    fn assist_records_empty(&self, ui: &mut egui::Ui, edition: Edition, favorites: bool) {
        let assist = &self.edition_state(edition).assist;
        ui.label(
            RichText::new(if assist.loading && assist.lists.is_none() {
                "正在读取记录…"
            } else if assist.lists.is_none() && assist.last_list_error.is_some() {
                "记录读取失败，请刷新重试"
            } else if favorites {
                "暂无收藏"
            } else {
                "暂无最近连接"
            })
            .color(MUTED),
        );
    }

    fn assist_favorite_records(
        &mut self,
        ui: &mut egui::Ui,
        edition: Edition,
        available: bool,
    ) -> Option<(String, String)> {
        let mut items = self
            .edition_state(edition)
            .assist
            .lists
            .as_ref()
            .map(|l| l.favorites.clone())
            .unwrap_or_default();
        items.sort_by(|a, b| {
            b.favorited_at
                .cmp(&a.favorited_at)
                .then_with(|| a.connect_id.cmp(&b.connect_id))
        });
        if items.is_empty() {
            self.assist_records_empty(ui, edition, true);
        }
        let mut connect = None;
        crate::ui::controls::page_scroll(("assist-favorites", edition)).show(ui, |ui| {
            for item in &items {
                ui.push_id((edition, &item.publisher_device_id), |ui| {
                    egui::Frame::new()
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (icon, _) =
                                    ui.allocate_exact_size(vec2(28.0, 42.0), Sense::hover());
                                paint_icon(ui.painter(), icon, Icon::Monitor, MUTED);
                                ui.allocate_ui_with_layout(
                                    vec2((ui.available_width() - 188.0).max(140.0), 44.0),
                                    egui::Layout::top_down(Align::Min),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(item.title()).size(theme::BODY),
                                            )
                                            .truncate(),
                                        );
                                        ui.label(
                                            RichText::new(assist_components::grouped_id(
                                                &item.connect_id,
                                            ))
                                            .size(theme::SMALL)
                                            .color(MUTED),
                                        );
                                    },
                                );
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    let valid = item.validate().is_ok();
                                    let invalid_hint = if !valid {
                                        "此记录的设备 ID 格式无效"
                                    } else {
                                        "正在处理协助操作，请稍候"
                                    };
                                    if ui
                                        .add_enabled(
                                            available && valid,
                                            crate::ui::controls::centered_primary("连接")
                                                .min_size(vec2(78.0, theme::CONTROL_HEIGHT)),
                                        )
                                        .on_disabled_hover_text(invalid_hint)
                                        .clicked()
                                    {
                                        connect = Some((item.connect_id.clone(), String::new()));
                                    }
                                    ui.add_enabled_ui(available, |ui| {
                                        if assist_components::glyph(
                                            ui,
                                            Icon::Close,
                                            "取消收藏",
                                            MUTED,
                                        )
                                        .clicked()
                                        {
                                            self.edition_mut(edition).assist.delete_prompt =
                                                Some(DeletePrompt::Device(
                                                    SavedKind::Favorites,
                                                    item.clone(),
                                                ));
                                        }
                                    });
                                    ui.add_enabled_ui(available && valid, |ui| {
                                        if assist_components::glyph_with_disabled_hint(
                                            ui,
                                            Icon::Edit,
                                            "编辑收藏",
                                            invalid_hint,
                                            MUTED,
                                        )
                                        .clicked()
                                        {
                                            self.edition_mut(edition).assist.favorite_editor =
                                                Some(FavoriteEditor {
                                                    id: item.connect_id.clone(),
                                                    remark: item.remark.clone(),
                                                    editing: true,
                                                    code: item.saved_code.clone(),
                                                    code_changed: false,
                                                    focus: true,
                                                });
                                        }
                                    });
                                });
                            });
                        });
                    ui.separator();
                });
            }
        });
        connect
    }
    fn assist_page_notices(&mut self, ui: &mut egui::Ui, edition: Edition, favorites: bool) {
        {
            let assist = &mut self.edition_mut(edition).assist;
            if let Some((_, deadline)) = &assist.connect_error {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    assist.connect_error = None;
                } else {
                    ui.ctx().request_repaint_after(remaining);
                }
            }
        }
        let connect_err = self
            .edition_state(edition)
            .assist
            .connect_error
            .as_ref()
            .map(|(message, _)| message.clone())
            .filter(|_| !favorites);
        crate::ui::controls::observe_notice(
            ui.ctx(),
            ("assist-connect-error", edition),
            "远程协助",
            crate::ui::controls::DialogIcon::Warning,
            connect_err.as_deref(),
        );
        let (querying, query_generation, logout_pending) = {
            let state = self.edition_state(edition);
            (state.assist.querying, state.assist.query_generation, state.logout_pending)
        };
        if querying
            && !logout_pending
            && query_generation == self.edition_state(edition).login_generation
        {
            let msg = self.edition_state(edition).assist.message.clone();
            if crate::ui::controls::observe_notice_action(
                ui.ctx(),
                ("assist-query", edition, query_generation),
                "检查对端设备",
                crate::ui::controls::DialogIcon::Waiting,
                Some(&msg),
                "取消连接",
            )
            .is_some()
            {
                self.cancel_assist_check(edition);
            }
        } else {
            crate::ui::controls::clear_notice(
                ui.ctx(),
                ("assist-query", edition, query_generation),
            );
            let assist = &mut self.edition_mut(edition).assist;
            if !assist.busy && !assist.message.is_empty() {
                let msg = std::mem::take(&mut assist.message);
                assist.message_until = None;
                crate::ui::controls::notice(
                    ui.ctx(),
                    ("assist-result", edition),
                    "远程协助",
                    crate::ui::controls::DialogIcon::Info,
                    msg,
                );
            }
        }
    }

    pub(super) fn assist_dialogs(&mut self, ctx: &egui::Context) {
        for edition in self.enabled_editions() {
            self.assist_dialogs_for_edition(ctx, edition);
        }
    }

    fn assist_dialogs_for_edition(&mut self, ctx: &egui::Context, edition: Edition) {
        if let Some(message) = self.edition_state(edition).assist.error_dialog.clone() {
            let mut close = false;
            let response = egui::Modal::new(egui::Id::new(("assist-error", edition)))
                .frame(dialog_frame())
                .show(ctx, |ui| {
                    ui.set_width(400.0);
                    close = crate::ui::controls::dialog_header(
                        ui,
                        "操作未完成",
                        crate::ui::controls::DialogIcon::Error,
                        true,
                    );
                    ui.add(egui::Label::new(&message).wrap());
                    close |= crate::ui::controls::dialog_actions(
                        ui,
                        Some(crate::ui::controls::DialogAction::new("知道了")),
                        None,
                    )
                    .0;
                });
            if close || response.should_close() {
                self.edition_mut(edition).assist.error_dialog = None;
            }
            return;
        }
        if let Some(mut pending) = self.edition_mut(edition).assist.password_prompt.take() {
            let mut submit = false;
            let mut cancel = false;
            let response = egui::Modal::new(egui::Id::new(("assist-password", edition)))
                .frame(dialog_frame())
                .show(ctx, |ui| {
                    ui.set_width(360.0);
                    cancel = crate::ui::controls::dialog_header(
                        ui,
                        "设备验证码",
                        crate::ui::controls::DialogIcon::Info,
                        true,
                    );
                    ui.label(RichText::new(&pending.id).color(MUTED));
                    ui.add_space(18.0);
                    let code = &mut self.edition_mut(edition).assist.code;
                    let input = ui.add_sized(
                        [360.0, theme::CONTROL_HEIGHT],
                        singleline_input(code)
                            .hint_text("输入对端设备验证码")
                            .char_limit(256),
                    );
                    if pending.focus {
                        input.request_focus();
                        pending.focus = false;
                    }
                    let has_code = !code.is_empty();
                    if input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && has_code
                    {
                        submit = true;
                    }
                    let (accept, dismiss) = crate::ui::controls::dialog_actions(
                        ui,
                        Some(crate::ui::controls::DialogAction::new("连接").enabled(has_code)),
                        Some("取消"),
                    );
                    submit |= accept;
                    cancel |= dismiss;
                });
            if submit {
                let code = std::mem::take(&mut self.edition_mut(edition).assist.code);
                self.launch_assist(edition, pending, code);
            } else if cancel || response.should_close() {
                self.edition_mut(edition).assist.code.clear();
            } else {
                self.edition_mut(edition).assist.password_prompt = Some(pending);
            }
        }
        if let Some(mut edit) = self.edition_mut(edition).assist.favorite_editor.take() {
            let mut submit = false;
            let mut cancel = false;
            let busy = self.edition_state(edition).assist.busy;
            let response = egui::Modal::new(egui::Id::new(("assist-favorite-editor", edition)))
                .frame(dialog_frame())
                .show(ctx, |ui| {
                    ui.set_width(380.0);
                    cancel = crate::ui::controls::dialog_header(
                        ui,
                        if edit.editing {
                            "编辑收藏"
                        } else {
                            "添加收藏"
                        },
                        crate::ui::controls::DialogIcon::Edit,
                        true,
                    );
                    let id_valid = normalize_connect_id(&edit.id).is_ok();
                    let can_save = id_valid && !busy;
                    ui.label(RichText::new("设备 ID").color(MUTED));
                    let id_input = ui
                        .add_enabled_ui(!edit.editing, |ui| {
                            ui.add_sized(
                                [380.0, theme::CONTROL_HEIGHT],
                                singleline_input(&mut edit.id)
                                    .hint_text("输入9位设备 ID")
                                    .char_limit(24),
                            )
                        })
                        .inner;
                    if id_input.changed() {
                        edit.code.clear();
                        edit.code_changed = false;
                    }
                    if !edit.id.trim().is_empty() && !id_valid {
                        ui.colored_label(AMBER, "请输入有效的 9 位数字设备 ID");
                    }
                    ui.add_space(10.0);
                    ui.label(RichText::new("备注").color(MUTED));
                    let remark_input = ui.add_sized(
                        [380.0, theme::CONTROL_HEIGHT],
                        singleline_input(&mut edit.remark)
                            .hint_text("可选")
                            .char_limit(128),
                    );
                    ui.add_space(10.0);
                    ui.label(RichText::new("设备验证码").color(MUTED));
                    let code_input = ui.add_sized(
                        [380.0, theme::CONTROL_HEIGHT],
                        singleline_input(&mut edit.code)
                            .hint_text("可选，仅保存在本机")
                            .char_limit(256),
                    );
                    edit.code_changed |= code_input.changed();
                    if edit.focus {
                        if edit.editing {
                            remark_input.request_focus();
                        } else {
                            id_input.request_focus();
                        }
                        edit.focus = false;
                    }
                    if can_save
                        && (id_input.lost_focus()
                            || remark_input.lost_focus()
                            || code_input.lost_focus())
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    {
                        submit = true;
                    }
                    let (accept, dismiss) = crate::ui::controls::dialog_actions(
                        ui,
                        Some(
                            crate::ui::controls::DialogAction::new("保存")
                                .enabled(can_save)
                                .disabled_hint(if busy {
                                    "正在处理协助操作，请稍候"
                                } else {
                                    "请输入有效的 9 位数字设备 ID"
                                }),
                        ),
                        Some("取消"),
                    );
                    submit |= accept;
                    cancel |= dismiss;
                });
            if submit {
                self.request_assist_operation(
                    edition,
                    AssistOperation::Save {
                        id: edit.id,
                        remark: edit.remark,
                        code: edit.code_changed.then_some(edit.code),
                    },
                );
            } else if !cancel && !response.should_close() {
                self.edition_mut(edition).assist.favorite_editor = Some(edit);
            }
        }
        if let Some(prompt) = self.edition_mut(edition).assist.delete_prompt.take() {
            let mut submit = false;
            let mut cancel = false;
            let busy = self.edition_state(edition).assist.busy;
            let response = egui::Modal::new(egui::Id::new(("assist-delete-record", edition)))
                .frame(dialog_frame())
                .show(ctx, |ui| {
                    ui.set_width(380.0);
                    let title = match &prompt {
                        DeletePrompt::Recent => "清空最近连接？",
                        DeletePrompt::Device(SavedKind::Recent, _) => "移除这条记录？",
                        DeletePrompt::Device(SavedKind::Favorites, _) => "取消收藏？",
                    };
                    cancel = crate::ui::controls::dialog_header(
                        ui,
                        title,
                        crate::ui::controls::DialogIcon::Warning,
                        true,
                    );
                    if let DeletePrompt::Device(_, item) = &prompt {
                        ui.label(item.title());
                        ui.label(RichText::new(&item.connect_id).color(MUTED));
                    }
                    let (accept, dismiss) = crate::ui::controls::dialog_actions(
                        ui,
                        Some(
                            crate::ui::controls::DialogAction::new("确认")
                                .enabled(!busy)
                                .danger(true),
                        ),
                        Some("取消"),
                    );
                    submit = accept;
                    cancel |= dismiss;
                });
            if submit {
                let operation = match prompt {
                    DeletePrompt::Recent => AssistOperation::ClearRecent,
                    DeletePrompt::Device(kind, item) => AssistOperation::Delete {
                        kind,
                        publisher_id: item.publisher_device_id,
                    },
                };
                self.request_assist_operation(edition, operation);
            } else if !cancel && !response.should_close() {
                self.edition_mut(edition).assist.delete_prompt = Some(prompt);
            }
        }
    }
}
