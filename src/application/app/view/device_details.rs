use super::*;

#[derive(Clone, Copy)]
enum Glyph {
    Monitor,
    Headphones,
    PortMapping,
    Files,
    Terminal,
    Diagnostics,
    Power,
    Restart,
    Board,
    Chip,
    Memory,
    Gpu,
    System,
    Version,
    Copy,
    Edit,
    Trash,
}
enum ButtonTone {
    Normal,
    Primary,
    Danger,
}

/// 顶部工具栏高度；壁纸从这一行开始就被压在下面了。
const HEADER_HEIGHT: f32 = 48.0;
/// 顶部壁纸平均亮度超过这个值就认为底色是浅色，返回文字换深墨色。
const LIGHT_WALLPAPER_LUMA: f32 = 0.55;

fn app_window_switch_row(ui: &mut egui::Ui, label: &str, value: &mut bool) -> egui::Response {
    let enabled = ui.is_enabled();
    let (row, mut response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
    if enabled && response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, *value, label)
    });
    if enabled && response.hovered() {
        ui.painter().rect_filled(row, 4.0, theme::HOVER);
    }
    let switch_size = theme::COMPACT_SWITCH_SIZE;
    let switch_rect = egui::Rect::from_center_size(
        row.right_center() - vec2(8.0 + switch_size.x / 2.0, 0.0),
        switch_size,
    );
    let label_rect = egui::Rect::from_min_max(
        row.min + vec2(8.0, 0.0),
        egui::pos2((switch_rect.left() - 8.0).max(row.left() + 8.0), row.max.y),
    );
    ui.painter().with_clip_rect(label_rect).text(
        egui::pos2(label_rect.left(), row.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(theme::COMPACT_TEXT),
        if enabled { TEXT } else { theme::DISABLED },
    );
    crate::ui::controls::paint_switch_state(
        ui,
        switch_rect,
        *value,
        enabled && (response.hovered() || response.has_focus()),
    );
    response
}

fn hardware_summary(label: &str, value: &str) -> String {
    match label {
        "主板" => {
            if let Some((maker, model)) = value.split_once("Product:") {
                let maker = maker.trim().trim_start_matches("Manufacturer:").trim();
                let maker = if maker.eq_ignore_ascii_case("ASUSTeK COMPUTER INC.") {
                    "ASUS"
                } else {
                    maker
                };
                return format!("{} {}", maker, model.trim());
            }
        }
        "处理器" => {
            let clean = value.replace("(R)", "").replace("(TM)", "");
            let clean = clean.split_once(" Gen ").map_or(clean.as_str(), |(_, v)| v);
            return clean.split(" @ ").next().unwrap_or(clean).trim().to_owned();
        }
        "内存" => {
            if let Some(mb) = value
                .trim()
                .strip_suffix(" MB")
                .and_then(|v| v.trim().parse::<f64>().ok())
                && mb.is_finite()
                && mb > 0.0
            {
                return format!("{:.1} GB", mb / 1024.0);
            }
        }
        "显卡" => {
            let parts = value.split('|').map(str::trim).collect::<Vec<_>>();
            let primary = parts
                .iter()
                .find(|v| v.contains("NVIDIA") || v.contains("AMD") || v.contains("Radeon"))
                .or_else(|| parts.first())
                .copied()
                .unwrap_or(value);
            return primary
                .replace("GeForce ", "")
                .trim_end_matches(" GPU")
                .trim()
                .to_owned();
        }
        _ => {}
    }
    value.trim().to_owned()
}

fn specification(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    label: &str,
    value: &str,
    glyph: Glyph,
    copy: bool,
) {
    let font = theme::BODY;
    let icon = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 10.0, rect.center().y),
        vec2(20.0, 20.0),
    );
    paint_glyph(ui.painter(), icon, glyph, MUTED);
    ui.painter().text(
        egui::pos2(rect.left() + 36.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(font),
        MUTED,
    );
    let value_x = rect.left() + 144.0;
    let value_rect = egui::Rect::from_min_max(
        egui::pos2(value_x, rect.top()),
        egui::pos2(
            rect.right() - if copy { theme::COMPACT_HEIGHT + 4.0 } else { 0.0 },
            rect.bottom(),
        ),
    );
    let mut cell = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(value_rect)
            .layout(egui::Layout::left_to_right(Align::Center)),
    );
    cell.set_clip_rect(value_rect.intersect(ui.clip_rect()));
    let has_value = !value.trim().is_empty();
    let display = if !has_value {
        "未提供".into()
    } else {
        hardware_summary(label, value)
    };
    let val_resp = cell.add(
        egui::Label::new(RichText::new(display).size(font))
            .truncate()
            .show_tooltip_when_elided(false),
    );
    if has_value {
        val_resp.on_hover_text(value);
    }
    if copy {
        let button_rect = egui::Rect::from_center_size(
            egui::pos2(rect.right() - theme::COMPACT_HEIGHT / 2.0, rect.center().y),
            vec2(theme::COMPACT_HEIGHT, theme::COMPACT_HEIGHT),
        );
        let response = ui
            .scope_builder(
                egui::UiBuilder::new()
                    .id_salt(("copy-device-id", value))
                    .max_rect(button_rect),
                |ui| {
                    let (btn_rect, response) =
                        crate::ui::controls::icon_button_area(ui, theme::COMPACT_HEIGHT);
                    response.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "复制设备 ID")
                    });
                    paint_glyph(
                        ui.painter(),
                        btn_rect.shrink(4.0),
                        Glyph::Copy,
                        if response.hovered() { TEXT } else { MUTED },
                    );
                    response.on_hover_text("复制设备 ID")
                },
            )
            .inner;
        let feedback_id = ui.id().with(("copied-device-id", value));
        if response.clicked() {
            ui.ctx().copy_text(value.into());
            ui.ctx()
                .data_mut(|data| data.insert_temp(feedback_id, Instant::now()));
        }
        if let Some(at) = ui.ctx().data(|data| data.get_temp::<Instant>(feedback_id))
            && at.elapsed() < Duration::from_secs(2)
        {
            response.show_tooltip_text("已复制设备 ID");
            ui.ctx().request_repaint_after(
                Duration::from_secs(2) - at.elapsed().min(Duration::from_secs(2)),
            );
        }
    }
    ui.painter().hline(
        rect.left()..=rect.right(),
        rect.bottom(),
        Stroke::new(1.0, LINE),
    );
}

fn detail_button(
    ui: &mut egui::Ui,
    label: &str,
    glyph: Glyph,
    enabled: bool,
    size: egui::Vec2,
    tone: ButtonTone,
) -> egui::Response {
    let color = match tone {
        ButtonTone::Primary => Color32::WHITE,
        ButtonTone::Normal => TEXT,
        ButtonTone::Danger => RED,
    };
    let (slot, _) = ui.allocate_exact_size(size, Sense::hover());
    let rect = egui::Rect::from_center_size(
        slot.center(),
        vec2(size.x, crate::ui::controls::HEIGHT.min(size.y)),
    );
    let response = ui
        .add_enabled_ui(enabled, |ui| match tone {
            ButtonTone::Primary => ui.put(rect, crate::ui::controls::primary("")),
            ButtonTone::Normal | ButtonTone::Danger => ui.put(rect, egui::Button::new("")),
        })
        .inner;
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled() && enabled, label)
    });
    let color = if ui.is_enabled() && enabled {
        color
    } else {
        MUTED.gamma_multiply(0.45)
    };
    let galley = ui.painter().layout_no_wrap(
        label.into(),
        FontId::proportional(crate::ui::theme::BODY),
        color,
    );
    let left = response.rect.center().x - (galley.size().x + 29.0) / 2.0;
    paint_glyph(
        ui.painter(),
        egui::Rect::from_center_size(
            egui::pos2(left + 9.0, response.rect.center().y),
            vec2(19.0, 19.0),
        ),
        glyph,
        color,
    );
    ui.painter().galley(
        egui::pos2(
            left + 29.0,
            response.rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        color,
    );
    response
}

fn paint_glyph(p: &egui::Painter, r: egui::Rect, g: Glyph, color: Color32) {
    let c = r.center();
    let k = r.width() / 20.0;
    let q = |x: f32, y: f32| c + vec2(x * k, y * k);
    let s = Stroke::new(1.4, color);
    match g {
        Glyph::Power | Glyph::Restart => {
            let start = if matches!(g, Glyph::Power) {
                -0.95
            } else {
                -1.3
            };
            let end = if matches!(g, Glyph::Power) { 4.1 } else { 4.55 };
            let points = (0..25)
                .map(|i| {
                    let a = start + (end - start) * i as f32 / 24.0;
                    q(a.cos() * 7.0, a.sin() * 7.0)
                })
                .collect();
            p.add(egui::Shape::line(points, s));
            if matches!(g, Glyph::Power) {
                p.line_segment([q(0.0, -10.0), q(0.0, -1.0)], s);
            } else {
                p.add(egui::Shape::line(
                    vec![q(0.0, -9.0), q(4.0, -7.0), q(3.0, -3.0)],
                    s,
                ));
            }
        }
        Glyph::Monitor => paint_icon(p, r, Icon::Monitor, color),
        Glyph::Headphones => crate::ui::controls::paint_headphones(p, r, color),
        Glyph::PortMapping => crate::ui::controls::paint_port_mapping_icon(p, r, color),
        Glyph::Diagnostics => crate::ui::controls::paint_file_icon(p, r, color, false),
        Glyph::Files => crate::ui::controls::paint_file_icon(p, r, color, true),
        Glyph::Terminal => paint_icon(p, r, Icon::Terminal, color),
        Glyph::Edit => paint_icon(p, r, Icon::Edit, color),
        Glyph::System => {
            for y in [-7.0, 1.0] {
                for x in [-7.0, 1.0] {
                    p.rect_filled(
                        egui::Rect::from_min_size(q(x, y), vec2(6.0 * k, 6.0 * k)),
                        0.0,
                        color,
                    );
                }
            }
        }
        Glyph::Copy => {
            p.rect_stroke(
                egui::Rect::from_min_max(q(-7.0, -5.0), q(4.0, 8.0)),
                2.0,
                s,
                egui::StrokeKind::Inside,
            );
            p.add(egui::Shape::line(
                vec![q(-3.0, -9.0), q(8.0, -9.0), q(8.0, 4.0)],
                s,
            ));
        }
        Glyph::Trash => {
            p.rect_stroke(
                egui::Rect::from_min_max(q(-6.0, -5.0), q(6.0, 9.0)),
                1.0,
                s,
                egui::StrokeKind::Inside,
            );
            for x in [-2.0, 2.0] {
                p.line_segment([q(x, -2.0), q(x, 6.0)], s);
            }
            p.line_segment([q(-8.0, -7.0), q(8.0, -7.0)], s);
            p.line_segment([q(-3.0, -10.0), q(3.0, -10.0)], s);
        }
        Glyph::Version => {
            p.add(egui::Shape::closed_line(
                vec![
                    q(0.0, -9.0),
                    q(8.0, -5.0),
                    q(8.0, 5.0),
                    q(0.0, 9.0),
                    q(-8.0, 5.0),
                    q(-8.0, -5.0),
                ],
                s,
            ));
            for (x, y) in [(-8.0, -5.0), (8.0, -5.0), (0.0, 9.0)] {
                p.line_segment([q(0.0, 0.0), q(x, y)], s);
            }
        }
        Glyph::Chip | Glyph::Board => {
            p.rect_stroke(
                egui::Rect::from_center_size(c, vec2(12.0 * k, 12.0 * k)),
                2.0,
                s,
                egui::StrokeKind::Inside,
            );
            p.rect_stroke(
                egui::Rect::from_center_size(c, vec2(5.0 * k, 5.0 * k)),
                0.0,
                s,
                egui::StrokeKind::Inside,
            );
            for x in [-4.0, 0.0, 4.0] {
                for sign in [-1.0, 1.0] {
                    p.line_segment([q(x, sign * 6.0), q(x, sign * 9.0)], s);
                    p.line_segment([q(sign * 6.0, x), q(sign * 9.0, x)], s);
                }
            }
        }
        Glyph::Memory | Glyph::Gpu => {
            p.rect_stroke(
                egui::Rect::from_min_max(q(-9.0, -6.0), q(9.0, 6.0)),
                1.0,
                s,
                egui::StrokeKind::Inside,
            );
            if matches!(g, Glyph::Gpu) {
                p.circle_stroke(c, 3.5 * k, s);
            } else {
                for x in [-5.0, 0.0, 5.0] {
                    p.line_segment([q(x, -3.0), q(x, 3.0)], s);
                }
            }
            for x in [-6.0, -2.0, 2.0, 6.0] {
                p.line_segment([q(x, 6.0), q(x, 9.0)], s);
            }
        }
    }
}

impl DeviceCenterApp {
    pub(super) fn reconcile_device_details(&mut self) {
        if self.center_ui.page != Page::DeviceDetails {
            // 离开详情页时把还没落盘的标签输入收掉。
            self.flush_tag_draft();
            return;
        }
        let Some(key) = self.center_ui.detail_key.clone() else {
            self.center_ui.close_details();
            return;
        };
        if !self.is_edition_enabled(key.edition) || self.detail_device(&key).is_none() {
            self.flush_tag_draft();
            let state = self.edition_mut(key.edition);
            state.extra_details.remove(&key.id);
            if state.detail_pending.as_deref() == Some(&key.id) {
                state.detail_pending = None;
            }
            self.center_ui.close_details();
        }
    }

    pub(super) fn detail_device(&self, key: &DeviceKey) -> Option<&DeviceInfo> {
        self.device_for_key(key)
    }

    pub(super) fn device_details_page(&mut self, ui: &mut egui::Ui) {
        let Some(key) = self.center_ui.detail_key.clone() else {
            self.center_ui.close_details();
            return;
        };
        let edition = key.edition;
        let id = key.id.clone();
        let wp_key = edition.tag_key(&id);
        let Some(device) = self.detail_device(&key).cloned() else {
            self.center_ui.close_details();
            return;
        };
        let viewport = ui.available_size();
        // Insert behind the toolbar now, then position the backdrop after the
        // scroll area resolves its offset. It shares one image with the header.
        let backdrop_painter = ui
            .painter()
            .with_clip_rect(ui.available_rect_before_wrap().intersect(ui.clip_rect()));
        let backdrop = backdrop_painter.add(egui::Shape::Noop);
        ui.spacing_mut().item_spacing.y = 0.0;
        let mut back = false;
        let mut refresh = false;
        let mut ports = false;
        let mut files = false;
        // 只有 Linux 才有 FUSE 这一路；Windows 上这个旗标和菜单项都不存在。
        #[cfg(target_os = "linux")]
        let mut fuse_mount = false;
        let mut terminal_start = false;
        let mut terminal_retry = false;
        let mut terminal_disconnect = false;
        let mut diagnostics = false;
        let state = self.edition_state(edition);
        let controller_id = state
            .devices
            .as_ref()
            .map(|list| list.current_device.device_id.clone())
            .unwrap_or_default();
        let diagnostic_state =
            crate::diagnostics::remote::service::snapshot(edition, &controller_id, &id);
        let has_ports = state.devices.as_ref().is_some_and(|list| {
            list.my_binded_devices.iter().any(|d| {
                d.device_id == id
                    && d.device_id != list.current_device.device_id
                    && matches!(d.platform, 1 | 4 | 8)
            })
        });
        let has_diagnostics = has_ports && device.platform == 1;
        let texture =
            self.center_ui
                .wallpapers
                .texture(ui.ctx(), &wp_key, &device.wallpaper_url);
        // 返回按钮没有衬底，直接压在壁纸左上角：浅色壁纸要把墨色换深。
        let ink = texture
            .as_ref()
            .and_then(|t| {
                let uv = device_visuals::detail_header_uv(t.size_vec2(), viewport.x, HEADER_HEIGHT);
                self.center_ui.wallpapers.mean_luma(&wp_key, uv)
            })
            .filter(|luma| *luma > LIGHT_WALLPAPER_LUMA)
            .map(|_| theme::TEXT_ON_LIGHT);
        let (header, _) = ui.allocate_exact_size(vec2(viewport.x, HEADER_HEIGHT), Sense::hover());
        let mut header_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(header.shrink2(vec2(20.0, 0.0)))
                .layout(egui::Layout::left_to_right(Align::Center)),
        );
        header_ui.horizontal(|ui| {
            back = crate::ui::controls::back_button_ink(
                ui,
                &format!("返回{}", self.center_ui.detail_parent.title()),
                ink,
            )
            .clicked();
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let pending = self.edition_state(edition).detail_pending.as_deref() == Some(&id);
                refresh = ui
                    .add_enabled(
                        !pending,
                        crate::ui::controls::secondary(if pending { "刷新中…" } else { "刷新详情" }),
                    )
                    .clicked();
            });
        });
        if self.center_ui.edit.is_none()
            && self.center_ui.power.is_none()
            && self.logout_confirmation.is_none()
            && !self.exit_requested
            && self.takeover_confirmation.is_none()
            && ui.ctx().memory(|m| m.top_modal_layer().is_none())
            && !egui::Popup::is_any_open(ui.ctx())
            && (ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Extra1))
                || ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
        {
            back = true;
        }
        if back {
            self.center_ui.close_details();
            return;
        }
        if refresh {
            self.center_ui.wallpapers.refresh(&wp_key);
            let st = self.edition_mut(edition);
            st.extra_details.remove(&id);
            st.detail_pending = Some(id.clone());
            if self
                .worker
                .commands
                .send(GuiCommand::Detail(key.clone()))
                .is_err()
            {
                self.edition_mut(edition).detail_pending = None;
            }
        }
        let state = self.edition_state(edition);
        let current = state
            .catalog
            .as_ref()
            .is_some_and(|c| c.groups.current_device_id == id)
            || state
                .devices
                .as_ref()
                .is_some_and(|l| l.current_device.device_id == id);
        let owned = state
            .catalog
            .as_ref()
            .is_some_and(|c| c.groups.entries().any(|(_, d)| d.device_id == id));
        let detail = state
            .extra_details
            .get(&id)
            .or_else(|| {
                state
                    .catalog
                    .as_ref()
                    .and_then(|c| c.details.get(&id))
                    .map(|d| &d.value)
            })
            .cloned();
        let wallpaper_note = if device.wallpaper_url.is_empty() {
            "未提供桌面壁纸"
        } else if self.center_ui.wallpapers.failed(&wp_key) {
            "壁纸暂时无法加载"
        } else {
            "正在加载桌面壁纸…"
        };
        let fields = detail.as_ref().and_then(|r| r.as_ref().ok());
        let os = fields
            .and_then(|d| {
                d.details
                    .iter()
                    .find(|(k, _)| matches!(k.as_str(), "系统版本" | "系统"))
            })
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| device.platform_label());
        let version = if device.version_name.is_empty() {
            "未提供"
        } else {
            &device.version_name
        };
        let mut connect = false;
        let mut launch_mode = None;
        let mut app_windows_start = false;
        let mut app_windows_retry = false;
        let mut app_windows_disconnect = false;
        let mut edit = None;
        let mut commit_tags = false;
        let mut power = None;
        let mut exit_account = false;
        let detail_err = detail
            .as_ref()
            .and_then(|result| result.as_ref().err())
            .cloned();
        let refresh_err = state
            .catalog
            .as_ref()
            .and_then(|c| c.details.get(&id))
            .and_then(|d| d.refresh_error.as_deref())
            .map(str::to_owned);
        let own_device = state
            .devices
            .as_ref()
            .is_some_and(|list| list.current_device.device_id == id);
        let policy_host = state
            .host
            .clone()
            .filter(|h| !h.is_guest() && !own_device);
        let edition_logout_pending = state.logout_pending;
        let edition_mutation_pending = state.mutation_pending;
        self.alert(ui);
        crate::ui::controls::observe_notice(
            ui.ctx(),
            ("device-detail-error", &key),
            "硬件信息读取失败",
            crate::ui::controls::DialogIcon::Warning,
            detail_err.as_deref(),
        );
        crate::ui::controls::observe_notice(
            ui.ctx(),
            ("device-detail-refresh", &key),
            "硬件信息刷新失败",
            crate::ui::controls::DialogIcon::Warning,
            refresh_err.as_deref(),
        );
        let viewing = self.is_viewing_target(edition, &id);
        crate::ui::controls::page_scroll(("device-details-page", &key)).show(ui, |ui| {
            let width = ui.available_width();
            // Heights and spacing are logical pixels, independent of the viewport.
            let pad = 20.0;
            let hero_h = 220.0;
            let card_h = 116.0;
            let card_y = hero_h - 24.0;
            let has_power = owned && !current && matches!(device.platform, 1 | 4 | 8);
            let power_y = card_y + card_h + 16.0;
            let info_y = if has_power || has_ports || viewing {
                power_y + theme::CONTROL_HEIGHT + 24.0
            } else {
                card_y + card_h + 24.0
            };
            let row_h = 42.0;
            let info_rows = if policy_host.is_some() { 5.0 } else { 4.0 };
            let table_bottom = info_y + 28.0 + row_h * info_rows;
            // 标签直接就地编辑，放在「设备管理」按钮行上面，它不弹对话框。
            let divider_y = table_bottom + 24.0;
            let tags_y = divider_y + 20.0;
            let footer_y = tags_y + theme::CONTROL_HEIGHT + 16.0;
            let body_h = if owned {
                footer_y + theme::CONTROL_HEIGHT + 24.0
            } else {
                table_bottom + 24.0
            };
            let (canvas, _) = ui.allocate_exact_size(vec2(width, body_h), Sense::hover());
            let at = |x: f32, y: f32| canvas.min + vec2(x, y);
            backdrop_painter.set(
                backdrop,
                device_visuals::detail_wallpaper(
                    egui::Rect::from_min_max(canvas.min - vec2(0.0, header.height()), canvas.max),
                    texture.as_ref(),
                    header.height() + card_y - 80.0,
                    header.height() + info_y - 12.0,
                ),
            );
            if texture.is_none() {
                ui.painter().text(
                    at(pad, 18.0),
                    egui::Align2::LEFT_TOP,
                    wallpaper_note,
                    FontId::proportional(crate::ui::theme::COMPACT_TEXT),
                    MUTED,
                );
            }
            let card = egui::Rect::from_min_size(at(pad, card_y), vec2(width - pad * 2.0, card_h));
            ui.painter().rect_filled(card, theme::PANEL_RADIUS, SURFACE);
            ui.painter().rect_stroke(
                card,
                theme::PANEL_RADIUS,
                Stroke::new(1.0, LINE),
                egui::StrokeKind::Inside,
            );
            let tile_side = 88.0;
            let tile = egui::Rect::from_min_size(
                card.min + vec2(20.0, (card_h - tile_side) / 2.0),
                vec2(tile_side, tile_side),
            );
            ui.painter().rect_filled(tile, theme::PANEL_RADIUS, SIDEBAR);
            ui.painter().rect_stroke(
                tile,
                theme::PANEL_RADIUS,
                Stroke::new(1.0, LINE),
                egui::StrokeKind::Inside,
            );
            device_visuals::system_icon(
                ui.painter(),
                tile.shrink(tile_side * 0.16),
                device.platform,
            );
            let title_x = tile.right() + 24.0;
            let mut name = ui.new_child(egui::UiBuilder::new().max_rect(egui::Rect::from_min_max(
                egui::pos2(title_x, card.top() + 16.0),
                egui::pos2(
                    card.right() - if viewing { 196.0 } else { 20.0 },
                    card.top() + 48.0,
                ),
            )));
            name.add(
                egui::Label::new(
                    RichText::new(display_alias(&device))
                        .size(crate::ui::theme::TITLE)
                        .strong(),
                )
                .truncate(),
            );
            let status = self.device_status(&key, &device);
            crate::ui::controls::device_status_badge(
                ui,
                egui::Rect::from_min_size(
                    egui::pos2(title_x, card.top() + 48.0),
                    theme::DEVICE_STATUS_SIZE.into(),
                ),
                status.label(),
                status.color(),
            );
            let mut summary =
                ui.new_child(egui::UiBuilder::new().max_rect(egui::Rect::from_min_max(
                    egui::pos2(title_x, card.top() + 88.0),
                    card.max - vec2(15.0, 5.0),
                )));
            let mut summary_text = format!(
                "{}   |   {os}   |   设备 ID: {id}   |   客户端版本: {version}",
                edition.label()
            );
            if let Some(tags) = self.tags.as_ref().map(|store| store.tags(&wp_key))
                && !tags.is_empty()
            {
                summary_text.push_str("   |   标签: ");
                for (index, tag) in tags.iter().enumerate() {
                    if index > 0 {
                        summary_text.push(' ');
                    }
                    summary_text.push('#');
                    summary_text.push_str(tag);
                }
            }
            summary.add(
                egui::Label::new(
                    RichText::new(&summary_text)
                        .size(crate::ui::theme::COMPACT_TEXT)
                        .color(MUTED),
                )
                .truncate(),
            );
            if viewing {
                let rect = egui::Rect::from_min_size(
                    egui::pos2(card.right() - 176.0, card.top() + 28.0),
                    vec2(156.0, theme::CONTROL_HEIGHT),
                );
                let mut button_ui = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                let issue = self.viewer_action_issue(&key, &device);
                let own_session = self.viewer_for_device(&key).is_some();
                let button = detail_button(
                    &mut button_ui,
                    if own_session {
                        "打开观看窗口"
                    } else if self.needs_takeover(edition, &device) {
                        "接管设备"
                    } else {
                        "连接设备"
                    },
                    Glyph::Monitor,
                    !edition_mutation_pending && !edition_logout_pending && issue.is_none(),
                    rect.size(),
                    ButtonTone::Primary,
                );
                connect = button.clicked();
                if let Some(issue) = issue {
                    button.on_disabled_hover_text(issue);
                }
            }
            let power_actions = [
                if device.is_connected() {
                    crate::account::power::PowerAction::Shutdown
                } else {
                    crate::account::power::PowerAction::Wake
                },
                crate::account::power::PowerAction::Reboot,
            ];
            let power_count = if has_power { power_actions.len() } else { 0 };
            let action_count =
                power_count + 3 * usize::from(has_ports) + 2 * usize::from(viewing);
            let gap = 16.0;
            let button_w = (card.width() - action_count.saturating_sub(1) as f32 * gap)
                / action_count.max(1) as f32;
            if has_power {
                for (i, action) in power_actions.into_iter().enumerate() {
                    let rect = egui::Rect::from_min_size(
                        at(pad + i as f32 * (button_w + gap), power_y),
                        vec2(button_w, theme::CONTROL_HEIGHT),
                    );
                    let mut button_ui = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                    let issue = self.power_available(edition, &device, action).err();
                    let button = detail_button(
                        &mut button_ui,
                        action.label(),
                        if action == crate::account::power::PowerAction::Reboot {
                            Glyph::Restart
                        } else {
                            Glyph::Power
                        },
                        issue.is_none(),
                        rect.size(),
                        ButtonTone::Normal,
                    );
                    if button.clicked() {
                        power = Some(action);
                    }
                    if let Some(issue) = issue {
                        button.on_disabled_hover_text(issue.to_string());
                    }
                }
            }
            if has_ports {
                let file_rect = egui::Rect::from_min_size(
                    at(pad + (power_count + 1) as f32 * (button_w + gap), power_y),
                    vec2(button_w, theme::CONTROL_HEIGHT),
                );
                let transferring = !controller_id.is_empty()
                    && crate::features::file_transfer::service::is_transferring(
                        edition,
                        &controller_id,
                        &id,
                    );
                let file_enabled = !edition_logout_pending
                    && device.is_connected()
                    && device.controllable
                    && device.controlled_support;
                let file_disabled_hint = if edition_logout_pending {
                    "正在退出账号"
                } else if !device.is_connected() {
                    "设备当前不在线"
                } else if !device.controlled_support {
                    "此设备不支持文件传输"
                } else {
                    "此设备暂不允许被控或传输文件"
                };
                let mut file_ui = ui.new_child(egui::UiBuilder::new().max_rect(file_rect));
                let file_button = detail_button(
                    &mut file_ui,
                    "文件传输",
                    Glyph::Files,
                    file_enabled,
                    file_rect.size(),
                    if transferring {
                        ButtonTone::Primary
                    } else {
                        ButtonTone::Normal
                    },
                )
                .on_disabled_hover_text(file_disabled_hint);
                // 点按钮弹下拉：传统传输窗口，或（Linux）挂到临时目录的 FUSE。
                egui::Popup::from_toggle_button_response(&file_button)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.set_min_width(160.0);
                        if ui.button("传统传输窗口").clicked() {
                            files = true;
                            ui.close();
                        }
                        #[cfg(target_os = "linux")]
                        if ui.button("FUSE 挂载").clicked() {
                            fuse_mount = true;
                            ui.close();
                        }
                    });
                let terminal_rect = egui::Rect::from_min_size(
                    at(
                        pad + (power_count + 2) as f32 * (button_w + gap),
                        power_y,
                    ),
                    vec2(button_w, theme::CONTROL_HEIGHT),
                );
                let popup_id = egui::Id::new(("terminal-popup", &key));
                let popup_was_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
                let state =
                    crate::features::terminal::service::snapshot(edition, &controller_id, &id);
                let terminal_active = state.as_ref().is_some_and(|state| {
                    state.phase != crate::features::terminal::service::Phase::Failed
                });
                let mut terminal_ui =
                    ui.new_child(egui::UiBuilder::new().max_rect(terminal_rect));
                let terminal_button = detail_button(
                    &mut terminal_ui,
                    "终端",
                    Glyph::Terminal,
                    !edition_logout_pending
                        && device.is_connected()
                        && device.controllable
                        && device.controlled_support,
                    terminal_rect.size(),
                    if terminal_active {
                        ButtonTone::Primary
                    } else {
                        ButtonTone::Normal
                    },
                );
                if terminal_button.clicked() && !popup_was_open && !terminal_active {
                    terminal_start = true;
                    self.center_ui.terminal_auto_target = None;
                    self.center_ui.terminal_popup_target = None;
                    self.center_ui.terminal_last_touch = None;
                    crate::features::terminal::protocol::zeroize_string(
                        &mut self.center_ui.terminal_unlock_password,
                    );
                    self.center_ui.terminal_rename = None;
                    self.center_ui.terminal_selected_shell.clear();
                }
                let empty_ready = state.as_ref().is_some_and(|state| {
                    state.phase == crate::features::terminal::service::Phase::Ready
                        && state.listed
                        && !state
                            .sessions
                            .iter()
                            .any(|session| session.state != "exited")
                });
                let mut launch_session = None;
                let mut manual_new = false;
                let mut manual_new_elevated = false;
                let mut retry = false;
                let mut kill_session = None;
                let mut rename_submit: Option<(u32, String)> = None;
                let mut unlock_submit: Option<String> = None;
                let mut takeover_confirm: Option<crate::account::api::DeviceInfo> = None;
                let mut clear_error = false;
                egui::Popup::from_toggle_button_response(&terminal_button)
                    .id(popup_id)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        use crate::features::terminal::service::Phase;
                        ui.set_width(390.0);
                        ui.ctx()
                            .request_repaint_after(Duration::from_millis(500));
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("远端终端").size(theme::SECTION).strong(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if crate::ui::controls::close_button(
                                        ui,
                                        "收起面板",
                                        crate::ui::controls::COMPACT_HEIGHT,
                                    )
                                    .clicked()
                                    {
                                        ui.close();
                                    }
                                    if state.is_some() && ui.button("断开连接").clicked() {
                                        terminal_disconnect = true;
                                        ui.close();
                                    }
                                },
                            );
                        });
                        ui.separator();
                        match state.as_ref().map(|s| (&s.phase, s)) {
                            Some((Phase::Failed, state)) => {
                                ui.label(
                                    egui::RichText::new(
                                        state.error.as_deref().unwrap_or("连接终端服务失败"),
                                    )
                                    .small()
                                    .color(RED),
                                );
                                if ui.button("重试").clicked() {
                                    retry = true;
                                }
                            }
                            Some((Phase::TakeoverRequired(target_dev), _)) => {
                                ui.label(
                                    egui::RichText::new("目标设备正在被其他设备控制，是否接管控制权以使用远程终端？")
                                        .small()
                                        .color(AMBER),
                                );
                                ui.horizontal(|ui| {
                                    if ui
                                        .add(crate::ui::controls::primary("确认接管"))
                                        .clicked()
                                    {
                                        takeover_confirm = Some(target_dev.clone());
                                    }
                                    if ui
                                        .add(crate::ui::controls::secondary("取消"))
                                        .clicked()
                                    {
                                        terminal_disconnect = true;
                                        ui.close();
                                    }
                                });
                            }
                            Some((Phase::Locked { error, unlock_pending }, _)) => {
                                ui.label(
                                    egui::RichText::new("被控端处于锁屏状态，需验证系统登录密码后方可打开终端（不会解锁被控端物理屏幕）。")
                                        .small()
                                        .color(MUTED),
                                );
                                if let Some(err) = error {
                                    ui.label(egui::RichText::new(err).small().color(RED));
                                }
                                let edit_resp = ui.add_enabled(
                                    !*unlock_pending,
                                    egui::TextEdit::singleline(
                                        &mut self.center_ui.terminal_unlock_password,
                                    )
                                    .password(true)
                                    .hint_text("输入被控端系统登录密码"),
                                );
                                let enter = edit_resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                ui.horizontal(|ui| {
                                    let btn = ui.add_enabled(
                                        !*unlock_pending
                                            && !self.center_ui.terminal_unlock_password.is_empty(),
                                        crate::ui::controls::primary(if *unlock_pending {
                                            "正在验证…"
                                        } else {
                                            "验证解锁"
                                        }),
                                    );
                                    if (btn.clicked() || enter)
                                        && !*unlock_pending
                                        && !self.center_ui.terminal_unlock_password.is_empty()
                                    {
                                        unlock_submit = Some(std::mem::take(
                                            &mut self.center_ui.terminal_unlock_password,
                                        ));
                                    }
                                });
                                ui.ctx().request_repaint_after(Duration::from_millis(200));
                            }
                            Some((Phase::CheckingEnv, _)) => {
                                ui.horizontal(|ui| {
                                    ui.add(egui::Spinner::new().size(16.0));
                                    ui.label("正在检查对端终端环境…");
                                });
                                ui.ctx().request_repaint_after(Duration::from_millis(200));
                            }
                            Some((Phase::Ready, state)) if state.listed => {
                                if let Some(err) = &state.error {
                                    ui.horizontal(|ui| {
                                        ui.label(egui::RichText::new(err).small().color(RED));
                                        if ui.small_button("忽略").clicked() {
                                            clear_error = true;
                                        }
                                    });
                                }
                                if state.sessions.is_empty() {
                                    ui.label(
                                        egui::RichText::new("对端没有活跃终端会话")
                                            .small()
                                            .color(MUTED),
                                    );
                                }
                                for session in &state.sessions {
                                    let native = state.native_meta.get(&session.session_id);
                                    let (state_label, color) = match session.state.as_str() {
                                        "running" => ("运行中", GREEN),
                                        "detached" => ("已分离", MUTED),
                                        "exited" => ("已退出", RED),
                                        _ => ("未知", MUTED),
                                    };
                                    let is_renaming = self
                                        .center_ui
                                        .terminal_rename
                                        .as_ref()
                                        .is_some_and(|(sid, _)| *sid == session.session_id);
                                    if is_renaming {
                                        let mut cancel_rename = false;
                                        if let Some((_, draft)) = &mut self.center_ui.terminal_rename {
                                            ui.horizontal(|ui| {
                                                let resp = ui.add(
                                                    egui::TextEdit::singleline(draft)
                                                        .desired_width(190.0)
                                                        .hint_text("输入新会话名称"),
                                                );
                                                let enter = resp.lost_focus()
                                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                                if (ui
                                                    .add(crate::ui::controls::secondary("保存"))
                                                    .clicked()
                                                    || enter)
                                                    && !draft.trim().is_empty()
                                                {
                                                    rename_submit =
                                                        Some((session.session_id, draft.clone()));
                                                }
                                                if ui
                                                    .add(crate::ui::controls::secondary("取消"))
                                                    .clicked()
                                                {
                                                    cancel_rename = true;
                                                }
                                            });
                                        }
                                        if cancel_rename {
                                            self.center_ui.terminal_rename = None;
                                        }
                                    } else {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(if session.name.is_empty() {
                                                    "未命名"
                                                } else {
                                                    &session.name
                                                })
                                                .strong(),
                                            );
                                            if native.is_some_and(|m| m.elevated) {
                                                ui.label(
                                                    egui::RichText::new("管理员")
                                                        .small()
                                                        .color(AMBER),
                                                );
                                            }
                                            if let Some(exit_code) = native.and_then(|m| m.exit_code) {
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "{state_label} ({exit_code})"
                                                    ))
                                                    .small()
                                                    .color(color),
                                                );
                                            } else {
                                                ui.label(
                                                    egui::RichText::new(state_label)
                                                        .small()
                                                        .color(color),
                                                );
                                            }
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui
                                                        .add_enabled(
                                                            session.state != "exited",
                                                            crate::ui::controls::secondary("连接"),
                                                        )
                                                        .clicked()
                                                    {
                                                        launch_session = Some(session.session_id);
                                                    }
                                                    if ui
                                                        .add_enabled(
                                                            session.state != "exited",
                                                            crate::ui::controls::secondary("重命名"),
                                                        )
                                                        .clicked()
                                                    {
                                                        self.center_ui.terminal_rename = Some((
                                                            session.session_id,
                                                            session.name.clone(),
                                                        ));
                                                    }
                                                    if ui
                                                        .add(crate::ui::controls::secondary("结束"))
                                                        .clicked()
                                                    {
                                                        kill_session = Some(session.session_id);
                                                    }
                                                },
                                            );
                                        });
                                    }
                                    let shell_display = native
                                        .and_then(|m| m.shell_label.as_deref())
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or(if session.shell.is_empty() {
                                            "未知 shell"
                                        } else {
                                            session.shell.as_str()
                                        });
                                    let subtitle = match native
                                        .and_then(|m| m.title.as_deref())
                                        .filter(|t| !t.is_empty() && *t != session.name)
                                    {
                                        Some(title) => format!(
                                            "{shell_display} · 编号 {} · {title}",
                                            session.session_id
                                        ),
                                        None => {
                                            format!("{shell_display} · 编号 {}", session.session_id)
                                        }
                                    };
                                    ui.label(egui::RichText::new(subtitle).small().color(MUTED));
                                }
                                ui.separator();
                                if !state.available_shells.is_empty() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(egui::RichText::new("Shell:").small().color(MUTED));
                                        if ui
                                            .selectable_label(
                                                self.center_ui.terminal_selected_shell.is_empty(),
                                                "默认",
                                            )
                                            .clicked()
                                        {
                                            self.center_ui.terminal_selected_shell.clear();
                                        }
                                        for opt in &state.available_shells {
                                            let selected =
                                                self.center_ui.terminal_selected_shell == opt.id;
                                            if ui.selectable_label(selected, &opt.label).clicked() {
                                                self.center_ui.terminal_selected_shell =
                                                    opt.id.clone();
                                            }
                                        }
                                    });
                                }
                                ui.horizontal(|ui| {
                                    if ui
                                        .add(crate::ui::controls::secondary("新建终端"))
                                        .clicked()
                                    {
                                        manual_new = true;
                                    }
                                    if state.elevation_allowed {
                                        let reason = state
                                            .elevation_reason
                                            .as_deref()
                                            .unwrap_or("对端当前不支持管理员终端");
                                        if ui
                                            .add_enabled(
                                                state.elevation_available,
                                                crate::ui::controls::secondary("管理员终端"),
                                            )
                                            .on_disabled_hover_text(reason)
                                            .clicked()
                                        {
                                            manual_new_elevated = true;
                                        }
                                    }
                                });
                            }
                            _ => {
                                ui.horizontal(|ui| {
                                    ui.add(egui::Spinner::new().size(16.0));
                                    ui.label("正在连接并读取对端终端…");
                                });
                                ui.ctx().request_repaint_after(Duration::from_millis(200));
                            }
                        }
                    });
                let popup_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
                if popup_open && state.is_some() {
                    self.center_ui.terminal_popup_target = Some(key.clone());
                    if self
                        .center_ui
                        .terminal_last_touch
                        .is_none_or(|touched| touched.elapsed() >= Duration::from_secs(2))
                    {
                        self.center_ui.terminal_last_touch = Some(Instant::now());
                        crate::features::terminal::service::touch(edition, &controller_id, &id);
                    }
                } else if !popup_open {
                    self.center_ui.terminal_popup_target = None;
                    self.center_ui.terminal_last_touch = None;
                    if !self.center_ui.terminal_unlock_password.is_empty() {
                        crate::features::terminal::protocol::zeroize_string(
                            &mut self.center_ui.terminal_unlock_password,
                        );
                    }
                    self.center_ui.terminal_rename = None;
                }
                if let Some(target_dev) = takeover_confirm {
                    let approval =
                        crate::session::controller::takeover::Approval::confirmed(&target_dev);
                    crate::features::terminal::service::takeover_device(
                        edition,
                        &controller_id,
                        &id,
                        approval,
                    );
                }
                if let Some(pwd) = unlock_submit {
                    crate::features::terminal::service::unlock(edition, &controller_id, &id, pwd);
                }
                if let Some(sid) = kill_session {
                    crate::features::terminal::service::kill(edition, &controller_id, &id, sid);
                }
                if let Some((sid, new_name)) = rename_submit {
                    self.center_ui.terminal_rename = None;
                    crate::features::terminal::service::rename(
                        edition,
                        &controller_id,
                        &id,
                        sid,
                        new_name,
                    );
                }
                if clear_error {
                    crate::features::terminal::service::clear_error(edition, &controller_id, &id);
                }
                let is_auto = self.center_ui.terminal_auto_target.as_ref() == Some(&key);
                let selected_shell = (!self.center_ui.terminal_selected_shell.is_empty())
                    .then(|| self.center_ui.terminal_selected_shell.clone());
                if manual_new
                    || manual_new_elevated
                    || (popup_open
                        && empty_ready
                        && !is_auto
                        && self.center_ui.terminal_rename.is_none())
                {
                    self.center_ui.terminal_auto_target = Some(key.clone());
                    self.launch_remote_terminal(
                        edition,
                        &id,
                        None,
                        selected_shell.as_deref(),
                        manual_new_elevated,
                    );
                } else if !popup_open && is_auto {
                    self.center_ui.terminal_auto_target = None;
                }
                if let Some(session) = launch_session {
                    self.center_ui.terminal_auto_target = Some(key.clone());
                    self.launch_remote_terminal(edition, &id, Some(session), None, false);
                }
                terminal_retry |= retry;
                let rect = egui::Rect::from_min_size(
                    at(pad + power_count as f32 * (button_w + gap), power_y),
                    vec2(button_w, theme::CONTROL_HEIGHT),
                );
                let mut button_ui = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                let service = (!controller_id.is_empty()).then(|| {
                    crate::features::port_mapping::service::status(edition, &controller_id, &id)
                }).flatten();
                let running = service.as_ref().is_some_and(|s| s.enabled);
                ui.ctx().request_repaint_after(Duration::from_millis(200));
                let available = !edition_logout_pending
                    && (service.is_some()
                        || (device.is_connected()
                            && device.controllable
                            && device.controlled_support));
                ports = detail_button(
                    &mut button_ui,
                    "端口转发",
                    Glyph::PortMapping,
                    available,
                    rect.size(),
                    if running {
                        ButtonTone::Primary
                    } else {
                        ButtonTone::Normal
                    },
                )
                .on_disabled_hover_text("设备需要在线且允许连接")
                .clicked();
            }
            if viewing {
                let rect = egui::Rect::from_min_size(
                    at(
                        pad + (power_count + 3 * usize::from(has_ports)) as f32 * (button_w + gap),
                        power_y,
                    ),
                    vec2(button_w, theme::CONTROL_HEIGHT),
                );
                let mut button_ui = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                let issue = self.viewer_action_issue(&key, &device);
                let button = detail_button(
                    &mut button_ui,
                    "仅音频",
                    Glyph::Headphones,
                    !edition_mutation_pending && !edition_logout_pending && issue.is_none(),
                    rect.size(),
                    ButtonTone::Normal,
                );
                if button.clicked() {
                    launch_mode = Some(LaunchMode::AudioOnly);
                }
                if let Some(issue) = issue {
                    button.on_disabled_hover_text(issue);
                }

                let app_rect = egui::Rect::from_min_size(
                    at(
                        pad + (power_count + 3 * usize::from(has_ports) + 1) as f32
                            * (button_w + gap),
                        power_y,
                    ),
                    vec2(button_w, theme::CONTROL_HEIGHT),
                );
                let mut app_ui = ui.new_child(egui::UiBuilder::new().max_rect(app_rect));
                let app_service =
                    crate::features::window_atlas::service::snapshot(edition, &controller_id, &id);
                let app_active = app_service.as_ref().is_some_and(|s| {
                    matches!(
                        s.phase,
                        crate::features::window_atlas::service::Phase::Connecting
                            | crate::features::window_atlas::service::Phase::Ready
                    )
                });
                let app_issue = if edition_logout_pending {
                    Some("正在退出账号".to_owned())
                } else if edition_mutation_pending {
                    Some("正在处理设备操作".to_owned())
                } else if app_service.is_none() {
                    self.connection_issue(edition, &device).err()
                } else {
                    None
                };
                let app_button = detail_button(
                    &mut app_ui,
                    "应用窗口",
                    Glyph::Monitor,
                    app_issue.is_none(),
                    app_rect.size(),
                    if app_active {
                        ButtonTone::Primary
                    } else {
                        ButtonTone::Normal
                    },
                );
                if app_button.clicked() && !app_active {
                    app_windows_start = true;
                }
                let app_popup_id = egui::Id::new(("app-windows-popup", &key));
                if self.center_ui.open_atlas_popup.as_ref() == Some(&key) {
                    self.center_ui.open_atlas_popup = None;
                    egui::Popup::open_id(ui.ctx(), app_popup_id);
                }
                let app_button = if let Some(issue) = app_issue {
                    app_button.on_disabled_hover_text(issue)
                } else {
                    app_button
                };
                egui::Popup::from_toggle_button_response(&app_button)
                    .id(app_popup_id)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.set_width(360.0);
                        ui.ctx().request_repaint_after(Duration::from_millis(200));
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);
                        match &app_service {
                            Some(state)
                                if state.phase
                                    == crate::features::window_atlas::service::Phase::Failed =>
                            {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("应用窗口")
                                            .size(theme::SECTION)
                                            .strong(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if crate::ui::controls::close_button(
                                                ui,
                                                "收起面板",
                                                crate::ui::controls::COMPACT_HEIGHT,
                                            )
                                            .clicked()
                                            {
                                                ui.close();
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                                ui.label(
                                    egui::RichText::new(
                                        state.error.as_deref().unwrap_or("连接应用窗口失败"),
                                    )
                                    .small()
                                    .color(RED),
                                );
                                ui.horizontal(|ui| {
                                    if ui.button("重试").clicked() {
                                        app_windows_retry = true;
                                    }
                                    if ui.button("断开连接").clicked() {
                                        app_windows_disconnect = true;
                                        ui.close();
                                    }
                                });
                            }
                            Some(state)
                                if state.phase
                                    == crate::features::window_atlas::service::Phase::Ready
                                    && state.control.is_some() =>
                            {
                                let control = state.control.as_ref().unwrap();
                                let ctrl_snap = control.snapshot();
                                let atlas = control.window_atlas();
                                let atlas_state = atlas.snapshot();
                                let shared_ids: std::collections::HashSet<u64> = atlas_state
                                    .layout
                                    .as_ref()
                                    .map(|l| l.slots.iter().map(|s| s.window_id).collect())
                                    .unwrap_or_default();
                                let audio = control.audio();
                                let mut audio_settings = audio.settings();

                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("应用窗口")
                                            .size(theme::SECTION)
                                            .strong(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if crate::ui::controls::close_button(
                                                ui,
                                                "收起面板",
                                                crate::ui::controls::COMPACT_HEIGHT,
                                            )
                                            .clicked()
                                            {
                                                ui.close();
                                            }
                                            if ui.button("断开连接").clicked() {
                                                app_windows_disconnect = true;
                                                ui.close();
                                            }
                                            if ui
                                                .button(if audio_settings.muted {
                                                    "已静音"
                                                } else {
                                                    "声音开启"
                                                })
                                                .clicked()
                                            {
                                                audio_settings.muted = !audio_settings.muted;
                                                audio.set_settings(audio_settings);
                                            }
                                            if ui
                                                .add_enabled(
                                                    ctrl_snap.window_atlas_supported
                                                        && !atlas_state.loading,
                                                    egui::Button::new(if atlas_state.loading {
                                                        "刷新中…"
                                                    } else {
                                                        "刷新列表"
                                                    }),
                                                )
                                                .clicked()
                                            {
                                                atlas.request_window_list();
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                                if let Some(err) = atlas_state.last_error.as_deref() {
                                    ui.label(egui::RichText::new(err).small().color(RED));
                                } else if !ctrl_snap.window_atlas_supported {
                                    ui.label(
                                        egui::RichText::new(
                                            "正在等待能力协商，或对端不支持应用窗口模式（需要 Windows 版 OpenUUYC）",
                                        )
                                        .small()
                                        .color(MUTED),
                                    );
                                }
                                if atlas_state.windows.is_empty() {
                                    ui.label(
                                        egui::RichText::new(
                                            if atlas_state.loading
                                                || !ctrl_snap.window_atlas_supported
                                            {
                                                "正在读取远端窗口列表…"
                                            } else {
                                                "暂无可拉出的桌面窗口"
                                            },
                                        )
                                        .small()
                                        .color(MUTED),
                                    );
                                } else {
                                    egui::ScrollArea::vertical()
                                        .id_salt(("app-windows-popup-list", &id))
                                        .max_height(260.0)
                                        .show(ui, |ui| {
                                            for entry in &atlas_state.windows {
                                                let mut active =
                                                    shared_ids.contains(&entry.window_id);
                                                let label = if entry.title.is_empty() {
                                                    entry.app_name.clone()
                                                } else {
                                                    format!(
                                                        "{} · {}",
                                                        entry.title, entry.app_name
                                                    )
                                                };
                                                if app_window_switch_row(ui, &label, &mut active)
                                                    .changed()
                                                {
                                                    if active {
                                                        atlas.add_window(entry.window_id);
                                                    } else {
                                                        atlas.remove_window(entry.window_id);
                                                    }
                                                }
                                            }
                                        });
                                }
                            }
                            Some(_) => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("应用窗口")
                                            .size(theme::SECTION)
                                            .strong(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if crate::ui::controls::close_button(
                                                ui,
                                                "收起面板",
                                                crate::ui::controls::COMPACT_HEIGHT,
                                            )
                                            .clicked()
                                            {
                                                ui.close();
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                                ui.horizontal(|ui| {
                                    ui.add(egui::Spinner::new().size(16.0));
                                    ui.label("正在连接应用窗口…");
                                });
                            }
                            None => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("应用窗口")
                                            .size(theme::SECTION)
                                            .strong(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if crate::ui::controls::close_button(
                                                ui,
                                                "收起面板",
                                                crate::ui::controls::COMPACT_HEIGHT,
                                            )
                                            .clicked()
                                            {
                                                ui.close();
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                                ui.label(
                                    egui::RichText::new("尚未连接应用窗口")
                                        .small()
                                        .color(MUTED),
                                );
                                if ui.button("立即连接").clicked() {
                                    app_windows_start = true;
                                }
                            }
                        }
                    });
            }
            let left = card.left() + 12.0;
            let middle = card.center().x;
            let right = middle + 24.0;
            let left_w = middle - left - 24.0;
            let right_w = card.right() - right - 12.0;
            ui.painter().text(
                egui::pos2(left, canvas.top() + info_y),
                egui::Align2::LEFT_TOP,
                "硬件信息",
                FontId::proportional(crate::ui::theme::SECTION),
                TEXT,
            );
            ui.painter().text(
                egui::pos2(right, canvas.top() + info_y),
                egui::Align2::LEFT_TOP,
                "设备信息",
                FontId::proportional(crate::ui::theme::SECTION),
                TEXT,
            );
            let hardware = [
                ("主板", Glyph::Board),
                ("处理器", Glyph::Chip),
                ("总内存", Glyph::Memory),
                ("显卡", Glyph::Gpu),
            ];
            for (i, (key, glyph)) in hardware.into_iter().enumerate() {
                let value = fields
                    .and_then(|d| d.details.iter().find(|(k, _)| k == key))
                    .map(|(_, v)| v.as_str())
                    .unwrap_or(if detail.is_none() {
                        "正在读取…"
                    } else {
                        "未提供"
                    });
                let rect = egui::Rect::from_min_size(
                    egui::pos2(left, canvas.top() + info_y + 28.0 + i as f32 * row_h),
                    vec2(left_w, row_h),
                );
                specification(
                    ui,
                    rect,
                    if key == "总内存" { "内存" } else { key },
                    value,
                    glyph,
                    false,
                );
            }
            let edition_value = format!("{}（{}）", edition.label(), edition.brand_name());
            for (i, (label, value, glyph, copy)) in [
                ("操作系统", os.as_str(), Glyph::System, false),
                ("设备 ID", id.as_str(), Glyph::Monitor, true),
                ("客户端版本", version, Glyph::Version, false),
                ("服务版本", edition_value.as_str(), Glyph::Version, false),
            ]
            .into_iter()
            .enumerate()
            {
                let rect = egui::Rect::from_min_size(
                    egui::pos2(right, canvas.top() + info_y + 28.0 + i as f32 * row_h),
                    vec2(right_w, row_h),
                );
                specification(ui, rect, label, value, glyph, copy);
            }
            // 「设备信息」最后一栏：这台设备能不能控制本机。
            if let Some(host) = policy_host {
                use crate::features::host::policy::DevicePolicy;
                let current = host.device_policies().get(&id).copied().unwrap_or_default();
                let mut selected = current;
                let rect = egui::Rect::from_min_size(
                    egui::pos2(right, canvas.top() + info_y + 28.0 + 4.0 * row_h),
                    vec2(right_w, row_h),
                );
                let mut row = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(egui::Layout::left_to_right(Align::Center)),
                );
                row.label(
                    RichText::new("允许控制本机")
                        .size(crate::ui::theme::COMPACT_TEXT)
                        .color(MUTED),
                )
                .on_hover_text(
                    "这台设备能否远程控制本机；跟随全局即按被控设置里的「允许被控」，设为允许则在那个开关关掉时也放行",
                );
                row.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    egui::ComboBox::from_id_salt(("device-policy", &key))
                        .width(132.0)
                        .selected_text(selected.label())
                        .show_ui(ui, |ui| {
                            for item in DevicePolicy::ALL {
                                ui.selectable_value(&mut selected, item, item.label());
                            }
                        });
                });
                if selected != current {
                    match host.set_device_policy(&id, selected) {
                        Ok(()) => self.save_host_settings(edition),
                        Err(error) => self.status = StatusMessage::error(error.to_string()),
                    }
                }
            }
            ui.painter().line_segment(
                [
                    egui::pos2(middle, canvas.top() + info_y),
                    egui::pos2(middle, canvas.top() + table_bottom),
                ],
                Stroke::new(1.0, LINE),
            );
            if owned {
                ui.painter().hline(
                    card.left()..=card.right(),
                    canvas.top() + divider_y,
                    Stroke::new(1.0, LINE),
                );
                // 标签就地编辑：回车或失焦落盘，离开详情页时由 reconcile 兜底。
                ui.painter().text(
                    egui::pos2(
                        card.left() + 8.0,
                        canvas.top() + tags_y + theme::CONTROL_HEIGHT / 2.0,
                    ),
                    egui::Align2::LEFT_CENTER,
                    "标签",
                    FontId::proportional(crate::ui::theme::SECTION),
                    TEXT,
                );
                let mut tag_row = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_min_size(
                            at(pad + 108.0, tags_y),
                            vec2(card.width() - 116.0, theme::CONTROL_HEIGHT),
                        ))
                        .layout(egui::Layout::left_to_right(Align::Center)),
                );
                let field_width = (card.width() * 0.4).clamp(200.0, 420.0);
                let enabled = self.tags.is_some();
                let draft = self.tag_draft(&key);
                let response = tag_row
                    .add_enabled_ui(enabled, |ui| {
                        ui.add_sized(
                            [field_width, theme::CONTROL_HEIGHT],
                            singleline_input(draft).hint_text("用空格或逗号分隔，例如：家里 主力机"),
                        )
                    })
                    .inner;
                tag_row.label(
                    RichText::new("回车或点到别处即保存；不上传账号，只在本机与同步目录之间交换")
                        .size(crate::ui::theme::TINY)
                        .color(MUTED),
                );
                let entered = response.has_focus()
                    && tag_row.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                commit_tags = response.lost_focus() || entered;
                ui.painter().text(
                    egui::pos2(
                        card.left() + 8.0,
                        canvas.top() + footer_y + theme::CONTROL_HEIGHT / 2.0,
                    ),
                    egui::Align2::LEFT_CENTER,
                    "设备管理",
                    FontId::proportional(crate::ui::theme::SECTION),
                    TEXT,
                );
                let mut footer = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_min_size(
                            at(pad + 108.0, footer_y),
                            vec2(card.width() - 116.0, theme::CONTROL_HEIGHT),
                        ))
                        .layout(egui::Layout::left_to_right(Align::Center)),
                );
                footer.spacing_mut().item_spacing.x = 16.0;
                footer.add_enabled_ui(!edition_mutation_pending && !edition_logout_pending, |ui| {
                    if detail_button(
                        ui,
                        "重命名设备",
                        Glyph::Edit,
                        true,
                        vec2(144.0, theme::CONTROL_HEIGHT),
                        ButtonTone::Normal,
                    )
                    .clicked()
                    {
                        edit = Some(EditAction::Rename);
                    }
                    if has_diagnostics {
                        let label =
                            super::remote_diagnostics::button_label(diagnostic_state.as_ref());
                        let can_start = device.is_connected()
                            && device.controllable
                            && device.controlled_support;
                        let button = detail_button(
                            ui,
                            &label,
                            Glyph::Diagnostics,
                            can_start || diagnostic_state.is_some(),
                            vec2(144.0, theme::CONTROL_HEIGHT),
                            ButtonTone::Normal,
                        )
                        .on_hover_text("获取远端 OpenUUYC 诊断包；点击查看进度和结果")
                        .on_disabled_hover_text("设备在线且允许被控时可获取远端诊断包");
                        if let Some(state) = &diagnostic_state
                            && state.busy
                            && state.progress.total > 0
                        {
                            crate::ui::controls::task_button_progress(
                                ui,
                                button.rect,
                                state.progress.fraction(),
                            );
                        }
                        diagnostics |= super::remote_diagnostics::popup(
                            &button,
                            edition,
                            &controller_id,
                            &id,
                            diagnostic_state.as_ref(),
                            can_start,
                        );
                        ui.ctx().request_repaint_after(Duration::from_millis(200));
                    }
                    if current {
                        if detail_button(
                            ui,
                            "退出本机账号",
                            Glyph::Trash,
                            true,
                            vec2(144.0, theme::CONTROL_HEIGHT),
                            ButtonTone::Danger,
                        )
                        .clicked()
                        {
                            exit_account = true;
                        }
                    } else if detail_button(
                        ui,
                        "从账号移除",
                        Glyph::Trash,
                        true,
                        vec2(144.0, theme::CONTROL_HEIGHT),
                        ButtonTone::Danger,
                    )
                    .clicked()
                    {
                        edit = Some(EditAction::Remove);
                    }
                });
            }
        });
        if diagnostics {
            self.fetch_diagnostics(edition, device.clone());
        }
        if ports {
            self.open_port_mapping(key.clone());
        }
        if files {
            self.open_file_transfer(key.clone());
        }
        if terminal_disconnect {
            if let Some(done) =
                crate::features::terminal::service::stop(edition, &controller_id, &id)
            {
                let _ = self
                    .worker
                    .commands
                    .send(super::GuiCommand::TerminalStopped { edition, done });
            }
            self.center_ui.terminal_popup_target = None;
            self.center_ui.terminal_last_touch = None;
            self.center_ui.terminal_auto_target = None;
        } else if terminal_retry {
            let _ = crate::features::terminal::service::stop(edition, &controller_id, &id);
            self.center_ui.terminal_popup_target = None;
            self.center_ui.terminal_last_touch = None;
            self.start_terminal_service(edition, device.clone());
        } else if terminal_start {
            self.start_terminal_service(edition, device.clone());
        }
        #[cfg(target_os = "linux")]
        if fuse_mount {
            self.mount_file_transfer_fuse(key.clone());
        }
        if app_windows_disconnect {
            self.disconnect_app_windows(&key);
        }
        if app_windows_retry {
            self.disconnect_app_windows(&key);
            self.start_app_windows_with_takeover(edition, device.clone(), None);
        } else if app_windows_start {
            self.start_app_windows_with_takeover(edition, device.clone(), None);
        }
        if connect || launch_mode.is_some() {
            self.selected_device = Some(key);
            self.start_viewer_mode(launch_mode.unwrap_or(LaunchMode::Desktop));
        }
        if commit_tags {
            self.flush_tag_draft();
        }
        if let Some(action) = edit {
            self.center_ui.edit = Some(DeviceEdit {
                edition,
                alias: device.alias.clone(),
                device: device.clone(),
                action,
                focus: true,
            });
        }
        if let Some(action) = power {
            self.begin_power(edition, device, action);
        }
        if exit_account {
            self.logout(edition);
        }
    }
}
