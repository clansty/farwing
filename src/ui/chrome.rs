//! Shared borderless window chrome and native fallback background.
use super::controls::{ViewerCaptionIcon as TitleIcon, viewer_caption_button as title_icon_button};
#[cfg(windows)]
use super::gfx::window_hwnd;
use winit::window::{ResizeDirection, Window};

#[cfg(windows)]
#[path = "chrome_native_windows.rs"]
mod native;
#[cfg(not(windows))]
#[path = "chrome_native_linux.rs"]
mod native;

pub(crate) use native::{
    WindowMoveState, WindowResizeState, cancel_pointer_operation, configure_dwm_window,
    set_fullscreen, update_nonmodal_window_move, update_nonmodal_window_resize,
};
// Windows positions borderless windows itself and keeps them below the work
// area's top; X11 and Wayland window managers do that on their own.
#[cfg(windows)]
pub(crate) use native::constrain_drag_position;

pub(crate) struct TitleBarAlert {
    pub source: String,
    pub duration: String,
    pub can_disconnect: bool,
}

#[derive(Default)]
pub(crate) struct TitleBarAction {
    pub close: bool,
    pub disconnect: bool,
}

fn title_bar_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(crate::ui::theme::SIDEBAR)
        .inner_margin(crate::ui::theme::WINDOW_TITLE_MARGIN)
        .stroke(egui::Stroke::new(
            crate::ui::theme::WINDOW_TITLE_STROKE,
            crate::ui::theme::LINE,
        ))
}

pub(crate) fn title_bar_height() -> f32 {
    crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT + title_bar_frame().total_margin().sum().y
}

pub(crate) fn title_bar_panel<R>(
    ui: &mut egui::Ui,
    id: &'static str,
    height: f32,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    title_bar_panel_alert(ui, id, height, false, contents)
}

pub(crate) fn title_bar_panel_alert<R>(
    ui: &mut egui::Ui,
    id: &'static str,
    height: f32,
    alert: bool,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let clip = ui.clip_rect();
    let bottom = ui.available_rect_before_wrap().top() + height;
    // The native video child starts exactly at this boundary. Frame-edge
    // antialiasing must not escape into its first row at fractional DPI.
    ui.set_clip_rect(clip.intersect(egui::Rect::from_min_max(
        clip.min,
        egui::pos2(clip.right(), bottom),
    )));
    let result = egui::Panel::top(id)
        .frame(if alert {
            title_bar_frame()
                .fill(crate::ui::theme::CONTROLLED_TITLE_BG)
                .stroke(egui::Stroke::new(
                    crate::ui::theme::WINDOW_TITLE_STROKE,
                    crate::ui::theme::CONTROLLED_TITLE_LINE,
                ))
        } else {
            title_bar_frame()
        })
        .exact_size(height)
        .show(ui, contents);
    ui.set_clip_rect(clip);
    result
}

pub(crate) fn window_title_bar(
    ui: &mut egui::Ui,
    window: &Window,
    alias: &str,
    move_state: Option<&mut WindowMoveState>,
    tooltips: bool,
) -> bool {
    window_title_bar_alert(ui, window, alias, move_state, tooltips, None).close
}

/// 同 [`window_title_bar`]，只是标题那一格让调用方自己画。
///
/// 播放器窗口要在这儿放设备切换菜单（Windows 的 caption 也是这么做的），而设备列表
/// 只有它自己知道。除了这一格，拖动、品牌图标、窗口按钮都照旧。
///
/// 目前只有 Linux 的播放器用它：Windows 播放器整条 caption 都是自己画的
/// （`windows_presenter/chrome.rs`），不经过 [`window_title_bar`]。
#[cfg_attr(windows, allow(dead_code, reason = "Windows 播放器自己画 caption"))]
pub(crate) fn window_title_bar_with_identity(
    ui: &mut egui::Ui,
    window: &Window,
    alias: &str,
    move_state: Option<&mut WindowMoveState>,
    tooltips: bool,
    identity: &mut dyn FnMut(&mut egui::Ui),
) -> bool {
    window_title_bar_impl(
        ui,
        window,
        alias,
        move_state,
        tooltips,
        None,
        Some(identity),
    )
    .close
}

pub(crate) fn window_title_bar_alert(
    ui: &mut egui::Ui,
    window: &Window,
    alias: &str,
    move_state: Option<&mut WindowMoveState>,
    tooltips: bool,
    alert: Option<&TitleBarAlert>,
) -> TitleBarAction {
    window_title_bar_impl(ui, window, alias, move_state, tooltips, alert, None)
}

fn window_title_bar_impl(
    ui: &mut egui::Ui,
    window: &Window,
    alias: &str,
    move_state: Option<&mut WindowMoveState>,
    tooltips: bool,
    alert: Option<&TitleBarAlert>,
    identity: Option<&mut dyn FnMut(&mut egui::Ui)>,
) -> TitleBarAction {
    ui.set_min_height(crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT);
    let rect = egui::Rect::from_min_size(
        ui.available_rect_before_wrap().min,
        egui::vec2(
            ui.available_width(),
            crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT,
        ),
    );
    let can_maximize = window.fullscreen().is_some()
        || (window.is_resizable()
            && window
                .enabled_buttons()
                .contains(winit::window::WindowButtons::MAXIMIZE));
    let (caption_rect, controls_rect) = title_regions(rect, can_maximize);
    let disconnect_button = (!identity.is_some() && alert.is_some_and(|a| a.can_disconnect))
        .then(|| layout_title_disconnect_button(ui, rect, caption_rect, controls_rect));
    let right_edge = disconnect_button
        .as_ref()
        .map_or(controls_rect.left(), |(button_rect, _)| {
            (button_rect.left() - 4.0).max(caption_rect.left())
        });
    // 调用方自己画标题那一格时（播放器的设备切换按钮），拖动区和 Windows 的
    // `player-title-drag` 一样从那一格右边开始，免得按住设备按钮一拖就拖动了窗口；
    // 那一格要先画出来才知道有多宽，所以拖动区放到后面登记（两者不重叠，先后无所谓）。
    // 右侧的「断开当前被控」按钮同理留在拖动区之外，避免点击或误拖触发拖动窗口。
    let mut move_state = move_state;
    let has_identity = identity.is_some();
    if !has_identity {
        title_drag(
            ui,
            window,
            egui::Rect::from_min_max(
                caption_rect.min,
                egui::pos2(right_edge, caption_rect.bottom()),
            ),
            move_state.take(),
        );
    }
    let brand_rect = if alert.is_some() {
        egui::Rect::from_min_max(
            caption_rect.min,
            egui::pos2(
                (caption_rect.left()
                    + crate::ui::theme::CONTROLLED_TITLE_BRAND_MAX.min(rect.width() * 0.25))
                .min(right_edge),
                caption_rect.bottom(),
            ),
        )
    } else {
        caption_rect
    };
    // 让调用方画标题时（设备切换按钮），这一格也要像 Windows 的 caption 那样封顶，
    // 否则长别名会一直画到屏标签那一行上。
    let brand_rect = if identity.is_some() {
        egui::Rect::from_min_max(
            brand_rect.min,
            egui::pos2(
                (brand_rect.left()
                    + crate::ui::theme::VIEWER_IDENTITY_MAX_WIDTH.min(brand_rect.width()))
                .min(brand_rect.right()),
                brand_rect.max.y,
            ),
        )
    } else {
        brand_rect
    };
    let mut caption = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(brand_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    caption.set_clip_rect(brand_rect);
    paint_brand_logo(&mut caption);
    match identity {
        Some(draw) => {
            draw(&mut caption);
            let start = caption
                .min_rect()
                .right()
                .clamp(caption_rect.left(), caption_rect.right());
            title_drag(
                ui,
                window,
                egui::Rect::from_min_max(egui::pos2(start, caption_rect.top()), caption_rect.max),
                move_state.take(),
            );
        }
        None => {
            caption.add(
                egui::Label::new(
                    egui::RichText::new(alias)
                        .size(crate::ui::theme::SMALL)
                        .color(crate::ui::theme::TEXT),
                )
                .truncate()
                .show_tooltip_when_elided(tooltips),
            );
        }
    }
    if let Some(alert) = alert {
        let margin = crate::ui::theme::WINDOW_TITLE_MARGIN;
        let centered = rect.translate(egui::vec2(
            (f32::from(margin.right) - f32::from(margin.left)) * 0.5,
            0.0,
        ));
        let inset = (brand_rect.right() - centered.left()).max(centered.right() - right_edge)
            + crate::ui::theme::CONTROLLED_TITLE_GAP;
        let symmetric = centered.shrink2(egui::vec2(inset, 0.0));
        let available = egui::Rect::from_min_max(
            egui::pos2(
                brand_rect.right() + crate::ui::theme::CONTROLLED_TITLE_GAP,
                rect.top(),
            ),
            egui::pos2(
                right_edge - crate::ui::theme::CONTROLLED_TITLE_GAP,
                rect.bottom(),
            ),
        );
        if let Some(alert_rect) = paint_title_alert(ui, alert, symmetric, available)
            && tooltips
            && ui.rect_contains_pointer(alert_rect)
        {
            ui.interact(
                alert_rect,
                ui.id().with("controlled-title-alert-tip"),
                egui::Sense::hover(),
            )
            .on_hover_text(format!("{} · {}", alert.source, alert.duration));
        }
    }
    let disconnect = disconnect_button
        .is_some_and(|(button_rect, text)| {
            let sep_x = controls_rect.left() - 2.0;
            if sep_x > button_rect.right() {
                ui.painter().line_segment(
                    [
                        egui::pos2(sep_x, rect.center().y - 8.0),
                        egui::pos2(sep_x, rect.center().y + 8.0),
                    ],
                    egui::Stroke::new(1.0, crate::ui::theme::CONTROLLED_TITLE_LINE),
                );
            }
            paint_title_disconnect_button(ui, button_rect, text, tooltips)
        });
    let mut controls = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(controls_rect.shrink2(egui::vec2(4.0, 0.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    controls.spacing_mut().item_spacing.x = 4.0;
    let close = window_buttons_impl(&mut controls, window, tooltips);
    ui.allocate_rect(rect, egui::Sense::hover());
    TitleBarAction { close, disconnect }
}

fn layout_title_disconnect_button(
    ui: &egui::Ui,
    rect: egui::Rect,
    caption_rect: egui::Rect,
    controls_rect: egui::Rect,
) -> (egui::Rect, std::sync::Arc<egui::Galley>) {
    let text = ui.painter().layout_no_wrap(
        "断开当前被控".to_owned(),
        egui::FontId::proportional(crate::ui::theme::SMALL),
        crate::ui::theme::CONTROLLED_TITLE_TEXT,
    );
    let button_right = (controls_rect.left() - 10.0).max(caption_rect.left());
    let max_width = (button_right - caption_rect.left()).max(0.0);
    let button_width = (text.size().x + 20.0).min(max_width);
    let button_rect = egui::Rect::from_center_size(
        egui::pos2(button_right - button_width * 0.5, rect.center().y),
        egui::vec2(button_width, crate::ui::theme::COMPACT_HEIGHT),
    );
    (button_rect, text)
}

fn paint_title_disconnect_button(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    text: std::sync::Arc<egui::Galley>,
    tooltips: bool,
) -> bool {
    if rect.width() <= 0.0 {
        return false;
    }
    let response = ui
        .interact(
            rect,
            ui.id().with("title-bar-disconnect"),
            egui::Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = response.hovered() || response.has_focus();
    let (fill, stroke_color) = if response.is_pointer_button_down_on() {
        (
            egui::Color32::from_rgb(138, 46, 58),
            crate::ui::theme::CONTROLLED_TITLE_LINE,
        )
    } else if hovered {
        (
            crate::ui::theme::DANGER_FILL,
            crate::ui::theme::RED.gamma_multiply(0.7),
        )
    } else {
        (
            egui::Color32::from_rgb(118, 42, 53),
            crate::ui::theme::CONTROLLED_TITLE_LINE,
        )
    };
    ui.painter().rect(
        rect,
        crate::ui::theme::CONTROL_RADIUS,
        fill,
        egui::Stroke::new(1.0, stroke_color),
        egui::StrokeKind::Inside,
    );
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    painter.galley(
        rect.center() - text.size() * 0.5,
        text,
        crate::ui::theme::CONTROLLED_TITLE_TEXT,
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "断开当前被控")
    });
    if tooltips {
        response.on_hover_text("断开当前远程控制连接").clicked()
    } else {
        response.clicked()
    }
}

/// 标题栏上能拖动窗口的那一片。
fn title_drag(
    ui: &mut egui::Ui,
    window: &Window,
    area: egui::Rect,
    move_state: Option<&mut WindowMoveState>,
) {
    let drag = ui.interact(
        area,
        ui.id().with("window-title-drag"),
        egui::Sense::click_and_drag(),
    );
    if let Some(state) = move_state {
        update_nonmodal_window_move(ui.ctx(), window, &drag, state);
    } else if handle_title_drag(window, &drag) {
        let _ = window.drag_window();
    }
}

pub(crate) fn paint_title_alert(
    ui: &egui::Ui,
    alert: &TitleBarAlert,
    symmetric: egui::Rect,
    available: egui::Rect,
) -> Option<egui::Rect> {
    if available.width() <= 0.0 {
        return None;
    }
    let color = crate::ui::theme::CONTROLLED_TITLE_TEXT;
    let font = egui::FontId::proportional(crate::ui::theme::COMPACT_TEXT);
    let suffix =
        ui.painter()
            .layout_no_wrap(format!("  ·  {}", alert.duration), font.clone(), color);
    let unwrapped = ui
        .painter()
        .layout_no_wrap(alert.source.clone(), font.clone(), color);
    let rect = if symmetric.width() > 0.0
        && unwrapped.size().x + suffix.size().x <= symmetric.width()
    {
        symmetric
    } else {
        available
    };
    let width = (rect.width() - suffix.size().x).max(0.0);
    let mut job = egui::text::LayoutJob::simple(alert.source.clone(), font, color, width);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let source = ui.painter().layout_job(job);
    let total = source.size().x + suffix.size().x;
    let x = (rect.center().x - total / 2.0).max(rect.left());
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    painter.galley(
        egui::pos2(x, rect.center().y - source.size().y / 2.0),
        source.clone(),
        color,
    );
    painter.galley(
        egui::pos2(x + source.size().x, rect.center().y - suffix.size().y / 2.0),
        suffix,
        color,
    );
    Some(egui::Rect::from_min_max(
        egui::pos2(x, rect.top()),
        egui::pos2((x + total).min(rect.right()), rect.bottom()),
    ))
}

fn title_regions(rect: egui::Rect, maximize: bool) -> (egui::Rect, egui::Rect) {
    let width = crate::ui::theme::WINDOW_CONTROLS_WIDTH
        - if maximize {
            0.0
        } else {
            crate::ui::theme::VIEWER_CAPTION_BUTTON + 4.0
        };
    let controls_left = (rect.right() - width).max(rect.left());
    (
        egui::Rect::from_min_max(rect.min, egui::pos2(controls_left, rect.bottom())),
        egui::Rect::from_min_max(egui::pos2(controls_left, rect.top()), rect.max),
    )
}

pub(crate) fn paint_brand_logo(ui: &mut egui::Ui) {
    let key = egui::Id::new("window-brand-logo");
    let texture = ui
        .ctx()
        .data(|data| data.get_temp::<egui::TextureHandle>(key))
        .unwrap_or_else(|| {
            let texture = crate::ui::branding::load_texture(ui.ctx());
            ui.ctx()
                .data_mut(|data| data.insert_temp(key, texture.clone()));
            texture
        });
    let (rect, _) = ui.allocate_exact_size(
        egui::Vec2::splat(crate::ui::theme::WINDOW_LOGO_SIZE),
        egui::Sense::hover(),
    );
    crate::ui::branding::paint(ui.painter(), rect, &texture);
}

pub(crate) fn handle_title_drag(window: &Window, response: &egui::Response) -> bool {
    if window.fullscreen().is_some() {
        return false;
    }
    if response.double_clicked() {
        if window.is_resizable()
            && window
                .enabled_buttons()
                .contains(winit::window::WindowButtons::MAXIMIZE)
        {
            window.set_maximized(!window.is_maximized());
        }
        false
    } else {
        response.drag_started()
    }
}

pub(crate) fn window_buttons(ui: &mut egui::Ui, window: &Window) -> bool {
    window_buttons_impl(ui, window, true)
}
fn window_buttons_impl(ui: &mut egui::Ui, window: &Window, tooltips: bool) -> bool {
    let expanded = window.is_maximized() || window.fullscreen().is_some();
    let minimize = title_icon_button(
        ui,
        TitleIcon::Minimize,
        false,
        if tooltips { "最小化" } else { "" },
    );
    if minimize.clicked() {
        window.set_minimized(true);
    }
    if window.fullscreen().is_some()
        || (window.is_resizable()
            && window
                .enabled_buttons()
                .contains(winit::window::WindowButtons::MAXIMIZE))
    {
        let maximize = title_icon_button(
            ui,
            if expanded {
                TitleIcon::Restore
            } else {
                TitleIcon::Maximize
            },
            false,
            if !tooltips {
                ""
            } else if expanded {
                "还原"
            } else {
                "最大化"
            },
        );
        if maximize.clicked() {
            if window.fullscreen().is_some() {
                set_fullscreen(window, None);
            } else {
                if window.is_resizable()
                    && window
                        .enabled_buttons()
                        .contains(winit::window::WindowButtons::MAXIMIZE)
                {
                    window.set_maximized(!window.is_maximized());
                }
            }
        }
    }
    title_icon_button(
        ui,
        TitleIcon::Close,
        false,
        if tooltips { "关闭" } else { "" },
    )
    .clicked()
}

pub(crate) fn resize_regions(
    ui: &mut egui::Ui,
    window: &Window,
    mut handle: impl FnMut(&egui::Response, ResizeDirection),
) -> bool {
    if !window.is_resizable() || window.is_maximized() || window.fullscreen().is_some() {
        return false;
    }
    let rect = ui.max_rect();
    // Page panels own the background layer. Keep the narrow resize handles
    // above them so a central panel cannot swallow border gestures.
    let resize_ui = ui.new_child(egui::UiBuilder::new().max_rect(rect).layer_id(
        egui::LayerId::new(egui::Order::Foreground, ui.id().with("window-resize")),
    ));
    let edge = 6.0;
    let corner = 12.0;
    let regions = [
        (
            egui::Rect::from_min_max(
                rect.min,
                egui::pos2(rect.min.x + corner, rect.min.y + corner),
            ),
            ResizeDirection::NorthWest,
            egui::CursorIcon::ResizeNwSe,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(rect.max.x - corner, rect.min.y),
                egui::pos2(rect.max.x, rect.min.y + edge),
            ),
            ResizeDirection::NorthEast,
            egui::CursorIcon::ResizeNeSw,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(rect.max.x - edge, rect.min.y + edge),
                egui::pos2(rect.max.x, rect.min.y + corner),
            ),
            ResizeDirection::NorthEast,
            egui::CursorIcon::ResizeNeSw,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(rect.min.x, rect.max.y - corner),
                egui::pos2(rect.min.x + corner, rect.max.y),
            ),
            ResizeDirection::SouthWest,
            egui::CursorIcon::ResizeNeSw,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(rect.max.x - corner, rect.max.y - corner),
                rect.max,
            ),
            ResizeDirection::SouthEast,
            egui::CursorIcon::ResizeNwSe,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(rect.min.x + corner, rect.min.y),
                egui::pos2(rect.max.x - corner, rect.min.y + edge),
            ),
            ResizeDirection::North,
            egui::CursorIcon::ResizeVertical,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(rect.min.x + corner, rect.max.y - edge),
                egui::pos2(rect.max.x - corner, rect.max.y),
            ),
            ResizeDirection::South,
            egui::CursorIcon::ResizeVertical,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(rect.min.x, rect.min.y + corner),
                egui::pos2(rect.min.x + edge, rect.max.y - corner),
            ),
            ResizeDirection::West,
            egui::CursorIcon::ResizeHorizontal,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(rect.max.x - edge, rect.min.y + corner),
                egui::pos2(rect.max.x, rect.max.y - corner),
            ),
            ResizeDirection::East,
            egui::CursorIcon::ResizeHorizontal,
        ),
    ];
    for (index, (region, direction, cursor)) in regions.into_iter().enumerate() {
        let response = resize_ui
            .interact(region, ui.id().with(("resize", index)), egui::Sense::drag())
            .on_hover_cursor(cursor);
        handle(&response, direction);
    }
    true
}

pub(crate) fn title_bar_height_pixels(window: &Window) -> u32 {
    if window.fullscreen().is_some() {
        0
    } else {
        // Include the egui frame's padding and stroke. Round outward so a
        // fractional-DPI border cannot paint over the first video row.
        title_bar_height_at_scale(window.scale_factor())
    }
}

fn title_bar_height_at_scale(scale: f64) -> u32 {
    (f64::from(title_bar_height()) * scale).ceil().max(1.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnect_button_sits_right_before_window_controls_and_handles_clicks() {
        let ctx = egui::Context::default();
        crate::ui::fonts::install(&ctx);
        let rect = egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1180.0, crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT),
        );
        let (caption_rect, controls_rect) = title_regions(rect, true);
        let mut button_rect = egui::Rect::NOTHING;
        let mut clicked = false;

        // 第一帧先布局并拿到按钮位置，第二帧再往中心点注入点击。
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |ui| {
                let (r, text) = layout_title_disconnect_button(ui, rect, caption_rect, controls_rect);
                button_rect = r;
                clicked = paint_title_disconnect_button(ui, r, text, true);
            },
        );
        output.textures_delta.clear();
        assert!(!clicked);
        assert!(button_rect.width() >= 20.0);
        assert!(button_rect.right() < controls_rect.left());
        assert!(button_rect.left() > caption_rect.left());

        let pos = button_rect.center();
        for pressed in [true, false] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    let (r, text) =
                        layout_title_disconnect_button(ui, rect, caption_rect, controls_rect);
                    clicked = paint_title_disconnect_button(ui, r, text, true);
                },
            );
            output.textures_delta.clear();
        }
        assert!(clicked);
    }
}
