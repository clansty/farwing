//! Shared icons and interaction states for the player caption.
use crate::ui::theme;

pub(crate) fn viewer_fullscreen_handle(ui: &mut egui::Ui) -> (egui::Response, egui::Rect) {
    let (hit_rect, response) = ui.allocate_exact_size(
        theme::VIEWER_FULLSCREEN_HANDLE_HIT_SIZE,
        egui::Sense::click(),
    );
    let line = egui::Rect::from_center_size(
        egui::pos2(
            hit_rect.center().x,
            hit_rect.top() + theme::VIEWER_FULLSCREEN_HANDLE_CENTER_Y,
        ),
        theme::VIEWER_FULLSCREEN_HANDLE_SIZE,
    );
    let hovered = response.hovered()
        && ui.input(|i| i.pointer.hover_pos().is_some_and(|p| hit_rect.contains(p)));
    // A dark outline keeps the small handle legible over bright desktop content.
    ui.painter().rect(
        line,
        theme::CONTROL_RADIUS,
        if hovered { theme::TEXT } else { theme::MUTED },
        egui::Stroke::new(1.0, theme::VIEWER_SCRIM),
        egui::StrokeKind::Outside,
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "展开全屏操作栏")
    });
    (response, hit_rect)
}

#[derive(Clone, Copy)]
pub(crate) enum ViewerCaptionIcon {
    Plugins,
    Annotation,
    OneToOne,
    Mouse,
    Microphone,
    Clipboard,
    Privacy,
    Quality,
    /// 进入全屏。窗口化时在标题栏最右边（键盘、触屏、游戏模式都能点到），全屏后
    /// 换成 [`ViewerCaptionIcon::ExitFullscreen`] 留在浮条里。
    Fullscreen,
    /// 退出全屏，只出现在全屏浮条里。Linux 播放器不画它——浮条里的窗口按钮在全屏
    /// 时本来就是这个作用——所以非 Windows 的构建里它是死代码。
    #[cfg_attr(not(windows), allow(dead_code))]
    ExitFullscreen,
    Minimize,
    Maximize,
    Restore,
    Close,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ViewerCaptionState {
    Off,
    Standby { warning: bool },
    Active,
}

pub(crate) fn viewer_caption_button(
    ui: &mut egui::Ui,
    icon: ViewerCaptionIcon,
    selected: bool,
    tooltip: &str,
) -> egui::Response {
    viewer_caption_button_state(
        ui,
        icon,
        if selected {
            ViewerCaptionState::Active
        } else {
            ViewerCaptionState::Off
        },
        tooltip,
    )
}

pub(crate) fn viewer_caption_button_state(
    ui: &mut egui::Ui,
    icon: ViewerCaptionIcon,
    state: ViewerCaptionState,
    tooltip: &str,
) -> egui::Response {
    let width = if matches!(
        icon,
        ViewerCaptionIcon::Fullscreen | ViewerCaptionIcon::ExitFullscreen
    ) {
        theme::VIEWER_FULLSCREEN_BUTTON_WIDTH
    } else {
        theme::VIEWER_CAPTION_BUTTON
    };
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, theme::VIEWER_CAPTION_BUTTON),
        egui::Sense::click(),
    );
    let fill = if !ui.is_enabled() {
        egui::Color32::TRANSPARENT
    } else if matches!(icon, ViewerCaptionIcon::Close) && response.hovered() {
        crate::ui::theme::DANGER_FILL
    } else if matches!(state, ViewerCaptionState::Active) {
        crate::ui::theme::SELECTED
    } else if response.hovered() {
        theme::HOVER
    } else {
        egui::Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, theme::CONTROL_RADIUS, fill);
    if ui.is_enabled()
        && let ViewerCaptionState::Standby { warning } = state
    {
        ui.painter().rect_stroke(
            rect.shrink(0.5),
            theme::CONTROL_RADIUS,
            egui::Stroke::new(
                1.0,
                if warning {
                    theme::AMBER
                } else {
                    theme::BORDER_FOCUS
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    let color = if !ui.is_enabled() {
        theme::DISABLED
    } else if matches!(state, ViewerCaptionState::Active) {
        crate::ui::theme::ACCENT
    } else if matches!(state, ViewerCaptionState::Standby { warning: true }) {
        theme::AMBER
    } else if matches!(state, ViewerCaptionState::Standby { warning: false }) || response.hovered()
    {
        theme::TEXT
    } else {
        crate::ui::theme::MUTED
    };
    paint_caption_icon(ui.painter(), rect, icon, color);
    if ui.is_enabled()
        && let ViewerCaptionState::Standby { warning } = state
    {
        ui.painter().circle_filled(
            rect.right_top() + egui::vec2(-5.0, 5.0),
            2.0,
            if warning {
                theme::AMBER
            } else {
                theme::ACCENT
            },
        );
    }
    let response = if ui.is_enabled() {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    };
    let accessible_label = if tooltip.is_empty() {
        match icon {
            ViewerCaptionIcon::Minimize => "最小化",
            ViewerCaptionIcon::Fullscreen => "全屏",
            ViewerCaptionIcon::ExitFullscreen => "退出全屏",
            ViewerCaptionIcon::Close => "关闭",
            _ => "窗口操作",
        }
    } else {
        tooltip
    };
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), accessible_label)
    });
    if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    }
}

fn paint_caption_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    icon: ViewerCaptionIcon,
    color: egui::Color32,
) {
    let center = rect.center();
    let stroke = egui::Stroke::new(theme::ICON_STROKE, color);
    match icon {
        ViewerCaptionIcon::Microphone => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center + egui::vec2(0.0, -3.0), egui::vec2(6.0, 10.0)),
                3.0,
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.line(
                vec![
                    center + egui::vec2(-6.0, -2.0),
                    center + egui::vec2(-6.0, 1.0),
                    center + egui::vec2(-3.0, 4.0),
                    center + egui::vec2(3.0, 4.0),
                    center + egui::vec2(6.0, 1.0),
                    center + egui::vec2(6.0, -2.0),
                ],
                stroke,
            );
            painter.line_segment(
                [center + egui::vec2(0.0, 4.0), center + egui::vec2(0.0, 8.0)],
                stroke,
            );
            painter.line_segment(
                [
                    center + egui::vec2(-4.0, 8.0),
                    center + egui::vec2(4.0, 8.0),
                ],
                stroke,
            );
        }
        ViewerCaptionIcon::Annotation => super::annotation::paint_annotation_icon(
            painter,
            egui::Rect::from_center_size(center, egui::vec2(16., 16.)),
            super::AnnotationIcon::Pen,
            color,
        ),
        ViewerCaptionIcon::Plugins => crate::plugins::paint_plugin_icon(painter, rect, color),
        ViewerCaptionIcon::OneToOne => {
            for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = center + egui::vec2(x * 7.0, y * 6.0);
                painter.line(
                    vec![
                        corner - egui::vec2(x * 4.0, 0.0),
                        corner,
                        corner - egui::vec2(0.0, y * 4.0),
                    ],
                    stroke,
                );
            }
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(3.0, 3.0)),
                0.0,
                stroke,
                egui::StrokeKind::Inside,
            );
        }
        ViewerCaptionIcon::Mouse => {
            let body = egui::Rect::from_center_size(center, egui::vec2(11.0, 16.0));
            painter.rect_stroke(body, 5.0, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [
                    center + egui::vec2(0.0, -6.0),
                    center + egui::vec2(0.0, -2.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    center + egui::vec2(-4.5, -1.0),
                    center + egui::vec2(4.5, -1.0),
                ],
                stroke,
            );
        }
        ViewerCaptionIcon::Clipboard => {
            // 一块带夹子的板子，缩到 12px 也还认得出。
            let board =
                egui::Rect::from_center_size(center + egui::vec2(0.0, 1.0), egui::vec2(11.0, 13.0));
            painter.rect_stroke(board, 2.0, stroke, egui::StrokeKind::Inside);
            painter.rect_filled(
                egui::Rect::from_center_size(
                    egui::pos2(center.x, board.top() + 1.0),
                    egui::vec2(5.5, 3.5),
                ),
                1.0,
                color,
            );
        }
        ViewerCaptionIcon::Privacy => {
            // Crisp shield silhouette + hidden eye slash representing Privacy Screen & Security.
            painter.add(egui::Shape::closed_line(
                vec![
                    center + egui::vec2(0.0, -7.5),
                    center + egui::vec2(6.5, -4.8),
                    center + egui::vec2(5.5, 2.2),
                    center + egui::vec2(0.0, 7.5),
                    center + egui::vec2(-5.5, 2.2),
                    center + egui::vec2(-6.5, -4.8),
                ],
                stroke,
            ));
            painter.circle_stroke(center + egui::vec2(0.0, -0.3), 2.2, stroke);
            painter.line_segment(
                [
                    center + egui::vec2(-3.6, 3.3),
                    center + egui::vec2(3.6, -3.9),
                ],
                stroke,
            );
        }
        ViewerCaptionIcon::Quality => {
            for (offset, knob) in [(-5.0, -3.0), (0.0, 4.0), (5.0, -1.0)] {
                painter.line_segment(
                    [
                        egui::pos2(center.x - 7.0, center.y + offset),
                        egui::pos2(center.x + 7.0, center.y + offset),
                    ],
                    stroke,
                );
                painter.circle_filled(egui::pos2(center.x + knob, center.y + offset), 2.0, color);
            }
        }
        ViewerCaptionIcon::Fullscreen | ViewerCaptionIcon::ExitFullscreen => {
            // 四个直角，就是常见的「进入/退出全屏」样子。进入时直角在外、笔朝里收；
            // 退出时直角往里缩、笔朝外画，两者一眼能分开。
            let exiting = matches!(icon, ViewerCaptionIcon::ExitFullscreen);
            let (distance, direction, reach) = if exiting {
                (egui::vec2(3.0, 2.0), 1.0, 4.0)
            } else {
                (egui::vec2(6.5, 6.5), -1.0, 4.5)
            };
            for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = center + egui::vec2(distance.x * x, distance.y * y);
                painter.line_segment(
                    [corner, corner + egui::vec2(reach * direction * x, 0.0)],
                    stroke,
                );
                painter.line_segment(
                    [corner, corner + egui::vec2(0.0, reach * direction * y)],
                    stroke,
                );
            }
        }
        ViewerCaptionIcon::Minimize => {
            painter.line_segment(
                [
                    egui::pos2(center.x - 6.0, center.y + 4.0),
                    egui::pos2(center.x + 6.0, center.y + 4.0),
                ],
                stroke,
            );
        }
        ViewerCaptionIcon::Maximize => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(11.0, 9.0)),
                0.5,
                stroke,
                egui::StrokeKind::Inside,
            );
        }
        ViewerCaptionIcon::Restore => {
            let back = egui::Rect::from_min_size(
                egui::pos2(center.x - 4.0, center.y - 6.0),
                egui::vec2(9.0, 8.0),
            );
            let front = back.translate(egui::vec2(-2.5, 2.5));
            let inset = 0.5;
            painter.line(
                vec![
                    egui::pos2(back.left() + inset, front.top()),
                    egui::pos2(back.left() + inset, back.top() + inset),
                    egui::pos2(back.right() - inset, back.top() + inset),
                    egui::pos2(back.right() - inset, back.bottom() - inset),
                    egui::pos2(front.right(), back.bottom() - inset),
                ],
                stroke,
            );
            painter.rect_stroke(front, 0.5, stroke, egui::StrokeKind::Inside);
        }
        ViewerCaptionIcon::Close => {
            painter.line_segment(
                [center - egui::vec2(5.0, 5.0), center + egui::vec2(5.0, 5.0)],
                stroke,
            );
            painter.line_segment(
                [
                    center + egui::vec2(-5.0, 5.0),
                    center + egui::vec2(5.0, -5.0),
                ],
                stroke,
            );
        }
    }
}
