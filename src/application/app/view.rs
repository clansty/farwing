//! Device-center presentation. Network/account ownership remains in app.rs.
use super::*;
use crate::ui::theme::{
    self, ACCENT as BLUE, AMBER, BG, GREEN, LINE, MUTED, RED, SIDEBAR, SURFACE, TEXT,
};
use egui::{Align, Color32, FontId, RichText, Sense, Stroke, vec2};

mod about;
mod assist;
mod assist_components;
// Installing the service and drivers is part of the Windows setup.
#[cfg(windows)]
mod components;
mod device_card;
mod device_details;
mod device_visuals;
mod devices;
mod diagnostic_export;
mod diagnostics_panel;
mod host_assist;
mod host_settings;
mod logs;
mod mcp;
mod port_mapping;
mod power;
mod remote_diagnostics;
mod startup;
mod terminal_control;
mod terminal_sessions;
#[cfg(target_os = "linux")]
mod unattended_linux;
mod update_dialog;
mod wol_setup;

fn singleline_input(value: &mut String) -> egui::TextEdit<'_> {
    crate::ui::controls::singleline(value, crate::ui::controls::HEIGHT)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Mine,
    Assist,
    Favorites,
    Management,
    DeviceDetails,
    Settings,
    Diagnostics,
    Shortcuts,
    Logs,
    Plugins,
    Mcp,
    TerminalSessions,
    About,
}
impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Mine => "我的设备",
            Self::Assist => "远程协助",
            Self::Favorites => "收藏设备",
            Self::Management => "全部设备",
            Self::DeviceDetails => "设备详情",
            Self::Settings => "连接设置",
            Self::Diagnostics => "本机诊断",
            Self::Shortcuts => "快捷键设置",
            Self::Logs => "日志设置",
            Self::Plugins => "插件管理",
            Self::Mcp => "MCP 服务",
            Self::TerminalSessions => "终端会话",
            Self::About => "关于",
        }
    }
}

#[derive(Default)]
pub(super) struct CenterUi {
    #[cfg(windows)]
    pub(super) components: components::Manager,
    page: Page,
    device_lists: [devices::ListUi; 2],
    detail_key: Option<DeviceKey>,
    detail_parent: Page,
    settings_edition: Edition,
    assist_edition: Edition,
    diagnostics_edition: Edition,
    guest_assist_edition: Edition,
    wallpapers: crate::application::wallpaper::Wallpapers,
    edit: Option<DeviceEdit>,
    power: Option<power::PowerConfirmation>,
    legal_document: Option<about::LegalDocument>,
    stream_easter_egg: crate::features::stream_control::easter_egg::Unlock,
    logs: logs::LogUi,
    diagnostics: diagnostics_panel::ViewState,
    wol_setup: wol_setup::ViewState,
    device_card: device_card::ViewState,
    startup: startup::ViewState,
    #[cfg(target_os = "linux")]
    login_screen: unattended_linux::ViewState,
    host_assist_password: Option<host_assist::PasswordEditor>,
    #[cfg(windows)]
    host_assist_window_protection: Option<host_assist::WindowProtectionEditor>,
    #[cfg(windows)]
    admin_terminal_auth: Option<host_settings::AdminTerminalAuthDialog>,
    host_assist_settings_edition: Option<Edition>,
    host_assist_show_code: bool,
    pub(super) guest_assist_open: bool,
    /// 远端终端面板本次打开后是否已经自动新建过，避免空列表时反复开窗。
    pub(super) terminal_auto_target: Option<DeviceKey>,
    /// 当前打开着终端面板的设备，用来告诉服务观察者还在。
    pub(super) terminal_popup_target: Option<DeviceKey>,
    /// 上一次给终端服务续期的时刻；面板开着时每两秒一次。
    pub(super) terminal_last_touch: Option<Instant>,
    /// 远端终端锁屏密码输入框缓冲（关闭弹窗或提交后即刻 zeroize）。
    pub(super) terminal_unlock_password: String,
    /// 远端终端正在内联重命名的 `(session_id, draft_name)`。
    pub(super) terminal_rename: Option<(u32, String)>,
    /// 新建远端终端时选择的 Shell ID（空串表示使用对端默认 Shell）。
    pub(super) terminal_selected_shell: String,
    /// 从设备列表「应用窗口」跳转到详情页时自动展开应用窗口面板。
    pub(super) open_atlas_popup: Option<DeviceKey>,
    pub(super) shortcuts: crate::application::viewer_shortcuts::Editor,

    plugins: crate::plugins::Manager,
    mcp: mcp::McpPageState,
}

struct DeviceEdit {
    edition: Edition,
    device: DeviceInfo,
    alias: String,
    action: EditAction,
    focus: bool,
}
enum EditAction {
    Rename,
    Remove,
}

/// 详情页标签输入框的草稿：一台设备一份，切设备就换掉。
pub(super) struct TagDraft {
    id: String,
    text: String,
}

impl CenterUi {
    pub(super) fn new() -> Self {
        let [mine, management] = devices::load_sort_configs();
        Self {
            device_lists: [
                devices::ListUi::with_sort(mine),
                devices::ListUi::with_sort(management),
            ],
            ..Self::default()
        }
    }

    pub(super) fn set_active_edition(&mut self, edition: Edition) {
        self.settings_edition = edition;
        self.assist_edition = edition;
        self.diagnostics_edition = edition;
        self.guest_assist_edition = edition;
    }

    pub(super) fn sync_edition_tabs(&mut self, settings: EditionSettings) {
        let fallback = settings.first_enabled();
        for slot in [
            &mut self.settings_edition,
            &mut self.assist_edition,
            &mut self.diagnostics_edition,
            &mut self.guest_assist_edition,
        ] {
            if !settings.is_enabled(*slot) {
                *slot = fallback;
            }
        }
    }

    pub(super) fn active_settings_edition(&self, settings: Option<EditionSettings>) -> Edition {
        match settings {
            Some(s) if s.is_enabled(self.settings_edition) => self.settings_edition,
            Some(s) => s.first_enabled(),
            None => self.settings_edition,
        }
    }

    pub(super) fn active_assist_edition(&self, settings: Option<EditionSettings>) -> Edition {
        match settings {
            Some(s) if s.is_enabled(self.assist_edition) => self.assist_edition,
            Some(s) => s.first_enabled(),
            None => self.assist_edition,
        }
    }

    pub(super) fn active_diagnostics_edition(&self, settings: Option<EditionSettings>) -> Edition {
        match settings {
            Some(s) if s.is_enabled(self.diagnostics_edition) => self.diagnostics_edition,
            Some(s) => s.first_enabled(),
            None => self.diagnostics_edition,
        }
    }

    pub(super) fn active_guest_assist_edition(&self, settings: Option<EditionSettings>) -> Edition {
        match settings {
            Some(s) if s.is_enabled(self.guest_assist_edition) => self.guest_assist_edition,
            Some(s) => s.first_enabled(),
            None => self.guest_assist_edition,
        }
    }

    pub(super) fn clear_host_assist(&mut self) {
        self.host_assist_password = None;
        #[cfg(windows)]
        {
            self.host_assist_window_protection = None;
            self.admin_terminal_auth = None;
        }
        self.host_assist_settings_edition = None;
        self.host_assist_show_code = false;
    }
    pub(super) fn open_details(&mut self, key: DeviceKey) {
        if self.page != Page::DeviceDetails {
            self.detail_parent = self.page;
        }
        self.detail_key = Some(key);
        self.page = Page::DeviceDetails;
    }
    pub(super) fn close_details(&mut self) {
        if self.page == Page::DeviceDetails {
            self.page = self.detail_parent;
        }
        self.detail_key = None;
        self.edit = None;
        self.power = None;
        self.terminal_auto_target = None;
        self.terminal_popup_target = None;
        self.terminal_last_touch = None;
        crate::features::terminal::protocol::zeroize_string(&mut self.terminal_unlock_password);
        self.terminal_rename = None;
        self.terminal_selected_shell.clear();
        self.open_atlas_popup = None;
    }
    pub(super) fn close_details_for(&mut self, edition: Edition) {
        if self.detail_key.as_ref().is_some_and(|k| k.edition == edition) {
            self.close_details();
        }
        if self.edit.as_ref().is_some_and(|e| e.edition == edition) {
            self.edit = None;
        }
        if self.host_assist_settings_edition == Some(edition) {
            self.host_assist_settings_edition = None;
        }
    }
    pub(super) fn finish_device_operation(&mut self) {
        self.edit = None;
        self.power = None;
    }
    pub(super) fn clear_wallpapers_for(&mut self, edition: Edition) {
        let _ = edition;
        self.wallpapers.clear();
    }
    pub(super) fn clear_tag_filters(&mut self) {
        for list in &mut self.device_lists {
            list.clear_tags();
        }
    }
}

#[derive(Clone, Copy)]
enum Icon {
    Monitor,
    Settings,
    Refresh,
    Close,
    Info,
    Assist,
    Star,
    Edit,
    Logout,
    Logs,
    Plugins,
    Mcp,
    Keyboard,
    Diagnostics,
    Terminal,
}

pub(super) fn configure_visuals(ctx: &egui::Context) {
    theme::configure(ctx);
}

fn paint_icon(p: &egui::Painter, rect: egui::Rect, icon: Icon, color: Color32) {
    let c = rect.center();
    let q = |x, y| c + vec2(x, y);
    let s = Stroke::new(1.5, color);
    match icon {
        Icon::Diagnostics => {
            p.add(egui::Shape::line(
                vec![
                    q(-10.0, 0.0),
                    q(-5.0, 0.0),
                    q(-2.0, -8.0),
                    q(2.0, 8.0),
                    q(5.0, 0.0),
                    q(10.0, 0.0),
                ],
                s,
            ));
        }
        Icon::Keyboard => crate::ui::controls::paint_keyboard(p, rect, color),
        Icon::Terminal => {
            p.rect_stroke(
                egui::Rect::from_center_size(c, vec2(18.0, 14.0)),
                2.0,
                s,
                egui::StrokeKind::Inside,
            );
            p.add(egui::Shape::line(
                vec![q(-5.0, -3.0), q(-1.0, 0.0), q(-5.0, 3.0)],
                s,
            ));
            p.line_segment([q(1.0, 3.0), q(5.0, 3.0)], s);
        }
        Icon::Plugins => {
            crate::plugins::paint_plugin_icon(p, rect, color);
        }
        Icon::Mcp => {
            p.circle_stroke(q(0.0, -6.5), 2.5, s);
            p.circle_stroke(q(-6.5, 5.5), 2.5, s);
            p.circle_stroke(q(6.5, 5.5), 2.5, s);
            p.line_segment([q(-1.5, -4.2), q(-5.0, 3.2)], s);
            p.line_segment([q(1.5, -4.2), q(5.0, 3.2)], s);
            p.line_segment([q(-4.0, 5.5), q(4.0, 5.5)], s);
        }
        Icon::Logs => {
            p.rect_stroke(
                egui::Rect::from_center_size(c, vec2(15.0, 19.0)),
                2.0,
                s,
                egui::StrokeKind::Inside,
            );
            for y in [-5.0, 0.0, 5.0] {
                p.line_segment([q(-4.0, y), q(4.0, y)], s);
            }
        }
        Icon::Assist => {
            p.circle_stroke(q(-4.0, -5.0), 3.0, s);
            p.circle_stroke(q(6.0, -3.0), 2.5, s);
            p.add(egui::Shape::line(
                vec![
                    q(-10.0, 7.0),
                    q(-8.0, 1.0),
                    q(-3.0, 0.0),
                    q(2.0, 3.0),
                    q(3.0, 7.0),
                ],
                s,
            ));
            p.add(egui::Shape::line(
                vec![q(5.0, 2.0), q(9.0, 3.0), q(11.0, 7.0)],
                s,
            ));
        }
        Icon::Star => {
            let points = (0..10)
                .map(|i| {
                    let angle =
                        -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                    let radius = if i % 2 == 0 { 10.0 } else { 4.5 };
                    q(angle.cos() * radius, angle.sin() * radius)
                })
                .collect();
            p.add(egui::Shape::closed_line(points, s));
        }
        Icon::Edit => {
            p.add(egui::Shape::closed_line(
                vec![
                    q(-8.0, 8.0),
                    q(-6.0, 2.0),
                    q(5.0, -9.0),
                    q(9.0, -5.0),
                    q(-2.0, 6.0),
                ],
                s,
            ));
        }
        Icon::Monitor => {
            p.rect_stroke(
                egui::Rect::from_center_size(q(0.0, -2.0), vec2(20.0, 14.0)),
                2.0,
                s,
                egui::StrokeKind::Inside,
            );
            p.line_segment([q(0.0, 5.0), q(0.0, 9.0)], s);
            p.line_segment([q(-5.0, 9.0), q(5.0, 9.0)], s);
        }
        Icon::Settings => {
            for (y, knob) in [(-6.0, -3.0), (0.0, 4.0), (6.0, -1.0)] {
                p.line_segment([q(-9.0, y), q(9.0, y)], s);
                p.circle_filled(q(knob, y), 2.5, color);
            }
        }
        Icon::Refresh => {
            let points = (0..=32)
                .map(|i| {
                    let angle = std::f32::consts::FRAC_PI_4
                        + i as f32 / 32.0 * (std::f32::consts::TAU - std::f32::consts::FRAC_PI_4);
                    q(-2.0, 0.0) + vec2(angle.cos(), angle.sin()) * 8.0
                })
                .collect();
            p.add(egui::Shape::line(points, s));
            p.add(egui::Shape::line(
                vec![q(2.0, -4.0), q(6.0, 0.0), q(10.0, -4.0)],
                s,
            ));
        }
        Icon::Close => {
            crate::ui::controls::paint_close(p, rect, color);
        }
        Icon::Info => {
            p.circle_stroke(c, 8.0, s);
            p.circle_filled(q(0.0, -3.5), 1.0, color);
            p.line_segment([q(0.0, 0.0), q(0.0, 4.0)], s);
        }
        Icon::Logout => {
            p.add(egui::Shape::line(
                vec![q(-1.0, -8.0), q(-8.0, -8.0), q(-8.0, 8.0), q(-1.0, 8.0)],
                s,
            ));
            p.line_segment([q(-2.0, 0.0), q(9.0, 0.0)], s);
            p.add(egui::Shape::line(
                vec![q(5.0, -4.0), q(9.0, 0.0), q(5.0, 4.0)],
                s,
            ));
        }
    }
}

fn primary(label: &str) -> crate::ui::controls::StyledButton<'_> {
    crate::ui::controls::primary(label).min_size(vec2(84.0, crate::ui::controls::HEIGHT))
}

fn login_button(label: &str) -> egui::Button<'_> {
    crate::ui::controls::centered_button(label)
}

fn dialog_frame() -> egui::Frame {
    crate::ui::controls::dialog_frame()
}

fn nav_item(
    ui: &mut egui::Ui,
    icon: Icon,
    title: &str,
    count: Option<usize>,
    selected: bool,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), theme::NAV_HEIGHT),
        Sense::click(),
    );
    let response = if ui.is_enabled() {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    };
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            title,
        )
    });
    if selected || response.hovered() || response.has_focus() {
        ui.painter().rect_filled(
            rect,
            theme::CONTROL_RADIUS,
            if selected { theme::SELECTED } else { SURFACE },
        );
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            theme::CONTROL_RADIUS,
            Stroke::new(1.0, theme::BORDER_FOCUS),
            egui::StrokeKind::Inside,
        );
    }
    paint_icon(
        ui.painter(),
        egui::Rect::from_center_size(rect.left_center() + vec2(20.0, 0.0), vec2(22.0, 22.0)),
        icon,
        if selected { BLUE } else { MUTED },
    );
    ui.painter().text(
        rect.left_center() + vec2(42.0, 0.0),
        egui::Align2::LEFT_CENTER,
        title,
        FontId::proportional(crate::ui::theme::BODY),
        TEXT,
    );
    if let Some(count) = count {
        ui.painter().text(
            rect.right_center() - vec2(12.0, 0.0),
            egui::Align2::RIGHT_CENTER,
            count.to_string(),
            FontId::proportional(crate::ui::theme::SMALL),
            MUTED,
        );
    }
    response.clicked()
}

fn presence_text(state: &PresenceState) -> (&'static str, Color32) {
    match state {
        PresenceState::Connecting => ("本机正在上线", MUTED),
        PresenceState::Online => ("本机在线", GREEN),
        PresenceState::Reconnecting => ("本机正在重连", AMBER),
        PresenceState::Offline => ("本机离线", MUTED),
    }
}

fn form_row(ui: &mut egui::Ui, label: &str, hint: &str, content: impl FnOnce(&mut egui::Ui)) {
    form_row_content(ui, label, hint, content);
    ui.separator();
}

fn form_row_content(
    ui: &mut egui::Ui,
    label: &str,
    hint: &str,
    content: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        let label_width = (ui.available_width() - 258.0).max(160.0);
        if hint.is_empty() {
            ui.allocate_ui_with_layout(
                vec2(label_width, theme::CONTROL_HEIGHT),
                egui::Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(RichText::new(label).size(crate::ui::theme::BODY));
                },
            );
        } else {
            ui.allocate_ui_with_layout(
                vec2(label_width, 52.0),
                egui::Layout::top_down(Align::Min),
                |ui| {
                    ui.label(RichText::new(label).size(crate::ui::theme::BODY));
                    ui.label(
                        RichText::new(hint)
                            .size(crate::ui::theme::SMALL)
                            .color(MUTED),
                    );
                },
            );
        }
        ui.with_layout(egui::Layout::right_to_left(Align::Center), content);
    });
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(20.0);
    ui.label(
        RichText::new(title)
            .size(crate::ui::theme::SECTION)
            .strong(),
    );
    ui.add_space(8.0);
}

fn login_scan_placeholder(p: &egui::Painter, rect: egui::Rect) {
    let c = rect.center();
    let corner = Stroke::new(2.0, crate::ui::theme::BORDER_FOCUS);
    for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let edge = c + vec2(x * 48.0, y * 48.0);
        p.add(egui::Shape::line(
            vec![edge - vec2(x * 15.0, 0.0), edge, edge - vec2(0.0, y * 15.0)],
            corner,
        ));
    }
    p.rect_stroke(
        egui::Rect::from_center_size(c, vec2(38.0, 64.0)),
        6.0,
        Stroke::new(2.0, BLUE),
        egui::StrokeKind::Inside,
    );
    p.line_segment(
        [c + vec2(-6.0, -23.0), c + vec2(6.0, -23.0)],
        Stroke::new(2.0, BLUE),
    );
    p.circle_filled(c + vec2(0.0, 24.0), 2.0, BLUE);
}

fn login_qr_area(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    loading: bool,
) -> egui::Rect {
    // Reserve the same square exactly once for every state. Drawing into it
    // must not advance the cursor again (Ui::put does), nor negotiate a Frame
    // width with the wider login column.
    let (rect, _) = ui.allocate_exact_size(
        vec2(theme::AUTH_QR_SIZE, theme::AUTH_QR_SIZE),
        Sense::hover(),
    );
    if let Some(texture) = texture {
        ui.painter()
            .rect_filled(rect, theme::CONTROL_RADIUS, Color32::WHITE);
        ui.painter().image(
            texture.id(),
            rect.shrink(12.0),
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        ui.painter()
            .rect_filled(rect, theme::CONTROL_RADIUS, crate::ui::theme::SIDEBAR);
        ui.painter().rect_stroke(
            rect,
            theme::CONTROL_RADIUS,
            Stroke::new(1.0, LINE),
            egui::StrokeKind::Inside,
        );
        if loading {
            egui::Spinner::new().paint_at(
                ui,
                egui::Rect::from_center_size(rect.center(), vec2(28.0, 28.0)),
            );
        } else {
            login_scan_placeholder(ui.painter(), rect);
        }
    }
    rect
}

#[derive(Default, PartialEq, Eq)]
enum QrAction {
    #[default]
    None,
    Start,
}

fn qr_form(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    running: bool,
    enabled: bool,
    status: &str,
    error: Option<&str>,
) -> QrAction {
    let rect = login_qr_area(ui, texture, running);
    let mut action = QrAction::None;
    if !running && error.is_some() {
        ui.painter()
            .rect_filled(rect, theme::CONTROL_RADIUS, Color32::from_black_alpha(205));
        let button = egui::Rect::from_center_size(
            rect.center(),
            vec2(theme::AUTH_CODE_ACTION_WIDTH, theme::CONTROL_HEIGHT),
        );
        let mut overlay = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("qr-refresh-overlay")
                .max_rect(button)
                .layout(egui::Layout::top_down(Align::Center)),
        );
        if overlay
            .add_enabled(
                enabled,
                crate::ui::controls::centered_primary(if texture.is_some() {
                    "刷新二维码"
                } else {
                    "重试登录"
                })
                .min_size(button.size()),
            )
            .clicked()
        {
            action = QrAction::Start;
        }
    }
    ui.add_space(12.0);
    let message = error.unwrap_or(if status.is_empty() {
        "使用 UU 远程手机端扫码"
    } else {
        status
    });
    ui.add_sized(
        [ui.available_width(), 20.0],
        egui::Label::new(
            RichText::new(message)
                .size(theme::COMPACT_TEXT)
                .color(if error.is_some() { AMBER } else { MUTED }),
        )
        .truncate(),
    );
    action
}
impl DeviceCenterApp {
    pub(super) fn edition_tab_bar(
        &mut self,
        ui: &mut egui::Ui,
        current: Edition,
        mut on_select: impl FnMut(&mut Self, Edition),
    ) {
        ui.horizontal(|ui| {
            for edition in Edition::ALL {
                if !self.is_edition_enabled(edition) {
                    continue;
                }
                let selected = current == edition;
                let label = format!("{}（{}）", edition.label(), edition.brand_name());
                if ui.selectable_label(selected, label).clicked() && !selected {
                    on_select(self, edition);
                }
            }
        });
    }

    pub(super) fn draw_center(&mut self, ui: &mut egui::Ui) {
        self.center_ui.wallpapers.poll(ui.ctx());
        if self.needs_edition_choice {
            self.edition_picker_page(ui);
            return;
        }
        if !self.any_signed_in() {
            let restoring = self
                .enabled_editions()
                .into_iter()
                .find(|edition| self.edition_state(*edition).login_restoring);
            if let Some(edition) = restoring {
                self.loading_page(ui, edition);
            } else {
                self.login_page(ui);
            }
            return;
        }
        // Reconcile navigation before choosing the panel margins. A removed
        // device must not leave an empty, edge-to-edge detail page behind.
        self.reconcile_device_details();
        let previous_page = self.center_ui.page;
        self.draw_navigation(ui);
        #[cfg(target_os = "linux")]
        self.file_transfer_fuse_bar(ui);
        if self.center_ui.page != previous_page
            && matches!(self.center_ui.page, Page::Assist | Page::Favorites)
        {
            for edition in self.enabled_editions() {
                if self.edition_state(edition).is_signed_in() {
                    self.request_assist_refresh(edition);
                }
            }
        }
        if self.center_ui.page != Page::Shortcuts {
            self.center_ui.shortcuts.reset();
        }
        if self.center_ui.page != Page::DeviceDetails {
            self.center_ui.detail_key = None;
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(
                if self.center_ui.page == Page::DeviceDetails {
                    egui::Margin::ZERO
                } else {
                    egui::Margin::symmetric(28, 24)
                },
            ))
            .show(ui, |ui| {
                self.alert(ui);
                self.mcp_supervision_banner(ui);
                if self.center_ui.page == Page::DeviceDetails {
                    self.device_details_page(ui);
                } else if self.center_ui.page == Page::Settings {
                    self.settings_page(ui);
                } else if self.center_ui.page == Page::Diagnostics {
                    self.diagnostics_page(ui);
                } else if self.center_ui.page == Page::Shortcuts {
                    self.shortcuts_page(ui);
                } else if self.center_ui.page == Page::Logs {
                    self.logs_page(ui);
                } else if self.center_ui.page == Page::Plugins {
                    self.center_ui.plugins.show(ui);
                } else if self.center_ui.page == Page::Mcp {
                    self.mcp_page(ui);
                } else if self.center_ui.page == Page::About {
                    self.about_page(ui);
                } else if self.center_ui.page == Page::Management {
                    self.management_page(ui);
                } else if self.center_ui.page == Page::TerminalSessions {
                    self.terminal_sessions_page(ui);
                } else if matches!(self.center_ui.page, Page::Assist | Page::Favorites) {
                    self.assist_page(ui, self.center_ui.page == Page::Favorites);
                } else {
                    self.devices_page(ui);
                }
            });
    }

    fn mcp_supervision_banner(&mut self, ui: &mut egui::Ui) {
        let supervised = crate::mcp::input_guard::active_supervised_devices();
        if supervised.is_empty() {
            return;
        }
        crate::ui::controls::section_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    for (idx, item) in supervised.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let dot_color = if item.paused_by_user { AMBER } else { BLUE };
                            let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                            ui.painter().circle_filled(dot.center(), 3.0, dot_color);
                            let prefix = match (item.is_assistance, item.paused_by_user) {
                                (true, true) => "MCP 远程协助已暂停",
                                (true, false) => "MCP 远程协助",
                                (false, true) => "MCP 控制已暂停",
                                (false, false) => "MCP 控制中",
                            };
                            ui.label(
                                RichText::new(format!("{prefix} · {}", item.alias))
                                    .size(theme::COMPACT_TEXT)
                                    .strong()
                                    .color(TEXT),
                            );
                            ui.label(
                                RichText::new(controlled_caption::duration(
                                    item.started_at.elapsed().as_secs(),
                                ))
                                .size(theme::SMALL)
                                .color(MUTED),
                            );
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                if ui.add(crate::ui::controls::danger("中止")).clicked() {
                                    crate::mcp::input_guard::abort_mcp_control(Some(
                                        &item.device_id,
                                    ));
                                }
                                let toggle_label =
                                    if item.paused_by_user { "交还" } else { "接管" };
                                if ui
                                    .add(crate::ui::controls::secondary(toggle_label))
                                    .clicked()
                                {
                                    crate::mcp::input_guard::set_paused_by_user(
                                        &item.device_id,
                                        !item.paused_by_user,
                                    );
                                }
                                if ui.add(crate::ui::controls::secondary("查看画面")).clicked() {
                                    self.open_or_focus_mcp_viewer(&item.device_id);
                                }
                            });
                        });
                        if idx + 1 < supervised.len() {
                            ui.separator();
                        }
                    }
                });
        });
        ui.add_space(12.0);
    }

    /// 主界面顶部的一条 FUSE 状态栏：显示挂载点，并提供一个非模态的「结束」。
    #[cfg(target_os = "linux")]
    fn file_transfer_fuse_bar(&mut self, ui: &mut egui::Ui) {
        let mounted = crate::features::file_transfer::fuse::mounted_path();
        if mounted.is_none() && !self.fuse_busy {
            return;
        }
        egui::Panel::top("file-transfer-fuse-bar")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .inner_margin(egui::Margin::symmetric(16, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if self.fuse_busy {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(
                            RichText::new(if mounted.is_some() {
                                "正在结束挂载…"
                            } else {
                                "正在挂载远端文件…"
                            })
                            .size(theme::SMALL)
                            .color(MUTED),
                        );
                        return;
                    }
                    let Some(path) = mounted else { return };
                    ui.label(RichText::new("远端文件已挂载").strong().size(theme::SMALL));
                    ui.add_space(8.0);
                    let shown = path.display().to_string();
                    ui.add(
                        egui::Label::new(RichText::new(&shown).size(theme::SMALL).color(MUTED))
                            .truncate(),
                    )
                    .on_hover_text(&shown);
                    // 写进挂载点的文件是先落本地、再由后台传回被控端的：拷贝在
                    // 文件管理器里瞬间就完了，真正在传的是这里。失败也报在这儿
                    // （本地那份还在，下次写同一个文件会再传）。
                    let (uploads, upload_error) =
                        crate::features::file_transfer::fuse::upload_progress();
                    if !uploads.is_empty() {
                        ui.add_space(12.0);
                        let shown = uploads
                            .iter()
                            .take(2)
                            .map(|item| {
                                let name = item
                                    .path
                                    .rsplit(['/', '\\'])
                                    .next()
                                    .unwrap_or(item.path.as_str());
                                let retry = if item.attempt > 1 {
                                    format!("（第 {} 次）", item.attempt)
                                } else {
                                    String::new()
                                };
                                format!(
                                    "{name} {:.1}/{:.1} MB{retry}",
                                    item.sent as f64 / 1048576.0,
                                    item.total as f64 / 1048576.0
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("、");
                        let suffix = if uploads.len() > 2 {
                            format!(" 等 {} 个文件", uploads.len())
                        } else {
                            String::new()
                        };
                        ui.label(
                            RichText::new(format!("正在传回被控端：{shown}{suffix}"))
                                .size(theme::SMALL)
                                .color(theme::AMBER),
                        );
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(400));
                    } else if let Some(error) = upload_error {
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new(format!("上次传回被控端失败：{error}"))
                                .size(theme::SMALL)
                                .color(theme::RED),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // 非模态：不弹确认框，点了直接卸载。
                        if ui.add(crate::ui::controls::secondary("结束")).clicked() {
                            let fuse_ed = self
                                .enabled_editions()
                                .into_iter()
                                .next()
                                .unwrap_or(Edition::Domestic);
                            self.unmount_file_transfer_fuse(fuse_ed);
                        }
                    });
                });
            });
    }

    fn draw_navigation(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("center-navigation")
            .resizable(false)
            .default_size(theme::SIDEBAR_WIDTH)
            .frame(
                egui::Frame::new()
                    .fill(SIDEBAR)
                    .inner_margin(egui::Margin::symmetric(12, 20)),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let (row, response) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
                let response = response
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("在 GitHub 查看 OpenUUYC");
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        "在 GitHub 查看 OpenUUYC",
                    )
                });
                let title_color = if response.hovered() { BLUE } else { TEXT };
                if response.clicked() {
                    ui.ctx()
                        .open_url(egui::OpenUrl::new_tab("https://github.com/djkcyl/openuuyc"));
                }
                let title = ui.painter().layout_no_wrap(
                    crate::APP_NAME.into(),
                    FontId::proportional(crate::ui::theme::BRAND),
                    title_color,
                );
                let width = 30.0 + 8.0 + title.size().x;
                let icon = egui::Rect::from_min_size(
                    egui::pos2(row.center().x - width * 0.5, row.center().y - 15.0),
                    vec2(30.0, 30.0),
                );
                crate::ui::branding::paint(ui.painter(), icon, &self.brand_texture);
                ui.painter().galley(
                    icon.right_center() + vec2(8.0, -title.size().y * 0.5),
                    title,
                    title_color,
                );
                ui.add_space(24.0);
                let count = self
                    .enabled_editions()
                    .into_iter()
                    .map(|edition| {
                        self.edition_state(edition)
                            .devices
                            .as_ref()
                            .map(|list| {
                                list.my_binded_devices
                                    .iter()
                                    .filter(|d| self.show_in_watching_list(edition, d))
                                    .count()
                            })
                            .unwrap_or_default()
                    })
                    .sum();
                if nav_item(
                    ui,
                    Icon::Monitor,
                    "我的设备",
                    Some(count),
                    self.center_ui.page == Page::Mine
                        || (self.center_ui.page == Page::DeviceDetails
                            && self.center_ui.detail_parent == Page::Mine),
                ) {
                    self.center_ui.page = Page::Mine;
                }
                let all_count = self
                    .enabled_editions()
                    .into_iter()
                    .filter_map(|e| self.edition_state(e).catalog.as_ref())
                    .map(|c| c.groups.entries().count())
                    .reduce(|a, b| a + b);
                if nav_item(
                    ui,
                    Icon::Monitor,
                    "全部设备",
                    all_count,
                    self.center_ui.page == Page::Management
                        || (self.center_ui.page == Page::DeviceDetails
                            && self.center_ui.detail_parent == Page::Management),
                ) {
                    self.center_ui.page = Page::Management;
                }
                let terminals = crate::features::host::terminal::running();
                ui.add_space(14.0);
                ui.label(RichText::new("本机被控").small().color(MUTED));
                if nav_item(
                    ui,
                    Icon::Terminal,
                    "终端会话",
                    (terminals > 0).then_some(terminals),
                    self.center_ui.page == Page::TerminalSessions,
                ) {
                    self.center_ui.page = Page::TerminalSessions;
                }
                ui.add_space(14.0);
                ui.label(RichText::new("远程协助").small().color(MUTED));
                if nav_item(
                    ui,
                    Icon::Assist,
                    "开始协助",
                    None,
                    self.center_ui.page == Page::Assist,
                ) {
                    self.center_ui.page = Page::Assist;
                    for edition in self.enabled_editions() {
                        if self.edition_state(edition).is_signed_in() {
                            self.request_assist_refresh(edition);
                        }
                    }
                }
                let fav_count = self
                    .enabled_editions()
                    .into_iter()
                    .filter_map(|e| self.edition_state(e).assist.lists.as_ref())
                    .map(|l| l.favorites.len())
                    .reduce(|a, b| a + b);
                if nav_item(
                    ui,
                    Icon::Star,
                    "收藏设备",
                    fav_count,
                    self.center_ui.page == Page::Favorites,
                ) {
                    self.center_ui.page = Page::Favorites;
                    for edition in self.enabled_editions() {
                        if self.edition_state(edition).is_signed_in() {
                            self.request_assist_refresh(edition);
                        }
                    }
                }
                ui.add_space(14.0);
                ui.separator();
                ui.add_space(8.0);
                if nav_item(
                    ui,
                    Icon::Settings,
                    "连接设置",
                    None,
                    self.center_ui.page == Page::Settings,
                ) {
                    self.center_ui.page = Page::Settings;
                }
                if nav_item(
                    ui,
                    Icon::Keyboard,
                    "快捷键设置",
                    None,
                    self.center_ui.page == Page::Shortcuts,
                ) {
                    self.center_ui.page = Page::Shortcuts;
                }
                if nav_item(
                    ui,
                    Icon::Plugins,
                    "插件管理",
                    None,
                    self.center_ui.page == Page::Plugins,
                ) {
                    self.center_ui.page = Page::Plugins;
                }
                let mcp_active_count = crate::mcp::input_guard::active_supervised_devices().len();
                if nav_item(
                    ui,
                    Icon::Mcp,
                    "MCP 服务",
                    (mcp_active_count > 0).then_some(mcp_active_count),
                    self.center_ui.page == Page::Mcp,
                ) {
                    self.center_ui.page = Page::Mcp;
                }
                if nav_item(
                    ui,
                    Icon::Logs,
                    "日志设置",
                    None,
                    self.center_ui.page == Page::Logs,
                ) {
                    self.center_ui.page = Page::Logs;
                }
                if nav_item(
                    ui,
                    Icon::Diagnostics,
                    "本机诊断",
                    None,
                    self.center_ui.page == Page::Diagnostics,
                ) {
                    self.center_ui.page = Page::Diagnostics;
                }
                if nav_item(
                    ui,
                    Icon::Info,
                    "关于",
                    None,
                    self.center_ui.page == Page::About,
                ) {
                    self.center_ui.page = Page::About;
                    self.center_ui.legal_document = None;
                }
                ui.with_layout(egui::Layout::bottom_up(Align::Min), |ui| {
                    self.draw_account_footer(ui);
                    ui.add_space(8.0);
                    #[cfg(windows)]
                    {
                        let active = self.enabled_editions().into_iter().any(|e| {
                            self.edition_state(e)
                                .host
                                .as_ref()
                                .is_some_and(|h| h.status().session_active)
                        });
                        self.center_ui.components.button(ui, active);
                    }
                });
            });
    }

    fn draw_account_footer(&mut self, ui: &mut egui::Ui) {
        let dual = self.dual_enabled();
        let footer_height = if dual { 108.0 } else { 76.0 };
        let (bounds, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), footer_height), Sense::hover());
        let left = bounds.left() + 6.0;
        let right = bounds.right() - 6.0;
        ui.painter()
            .hline(left..=right, bounds.top(), Stroke::new(1.0, LINE));

        if !dual {
            let edition = self
                .edition_settings
                .map_or(Edition::Domestic, |s| s.first_enabled());
            let state = self.edition_state(edition);
            let logout_pending = state.logout_pending;
            let account = if logout_pending {
                "正在退出账号…"
            } else if state.account_name.trim().is_empty() {
                "已登录"
            } else {
                &state.account_name
            };
            let account = state
                .membership_profile
                .as_ref()
                .filter(|_| !logout_pending)
                .and_then(|rx| rx.borrow().and_then(|profile| profile.tier))
                .map(|tier| format!("{account} · {}", tier.label()))
                .unwrap_or_else(|| account.to_owned());
            let account_row = egui::Rect::from_min_max(
                egui::pos2(left, bounds.top() + 16.0),
                egui::pos2(right - 34.0, bounds.top() + 44.0),
            );
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(account_row)
                    .layout(egui::Layout::left_to_right(Align::Center)),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&account)
                                .size(crate::ui::theme::BODY)
                                .color(TEXT),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&account);
                },
            );
            let exit = egui::Rect::from_center_size(
                egui::pos2(right - 12.0, account_row.center().y),
                vec2(28.0, 28.0),
            );
            if logout_pending {
                egui::Spinner::new().paint_at(ui, exit.shrink(5.0));
            } else {
                let clicked = ui
                    .scope_builder(
                        egui::UiBuilder::new()
                            .id_salt(("account-logout", edition))
                            .max_rect(exit),
                        |ui| {
                            let (rect, response) = crate::ui::controls::icon_button_area(ui, 28.0);
                            response.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    true,
                                    "退出账号",
                                )
                            });
                            paint_icon(
                                ui.painter(),
                                rect,
                                Icon::Logout,
                                if response.hovered() { TEXT } else { MUTED },
                            );
                            response.on_hover_text("退出账号").clicked()
                        },
                    )
                    .inner;
                if clicked {
                    self.logout(edition);
                }
            }
            let state = self.edition_state(edition);
            let (presence, color) = if state.host.as_ref().is_some_and(|h| h.status().connected) {
                ("正在被控", GREEN)
            } else {
                presence_text(&state.presence)
            };
            let baseline = bounds.top() + 62.0;
            ui.painter()
                .circle_filled(egui::pos2(left + 3.0, baseline), 3.0, color);
            let presence_rect = ui.painter().text(
                egui::pos2(left + 13.0, baseline),
                egui::Align2::LEFT_CENTER,
                presence,
                FontId::proportional(crate::ui::theme::TINY),
                MUTED,
            );
            self.draw_version(
                ui,
                egui::Rect::from_min_max(
                    egui::pos2((presence_rect.right() + 8.0).min(right), baseline - 11.0),
                    egui::pos2(right, baseline + 11.0),
                ),
            );
            return;
        }

        for (row_idx, edition) in Edition::ALL.into_iter().enumerate() {
            let y = bounds.top() + 12.0 + row_idx as f32 * 30.0;
            let row_rect = egui::Rect::from_min_max(
                egui::pos2(left, y),
                egui::pos2(right - 32.0, y + 26.0),
            );
            let (signed_in, logout_pending, account_label) = {
                let state = self.edition_state(edition);
                let signed = state.is_signed_in();
                let name = if state.logout_pending {
                    "正在退出…".to_owned()
                } else if !signed {
                    "未登录".to_owned()
                } else if state.account_name.trim().is_empty() {
                    "已登录".to_owned()
                } else {
                    state.account_name.clone()
                };
                (signed, state.logout_pending, name)
            };
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(row_rect)
                    .layout(egui::Layout::left_to_right(Align::Center)),
                |ui| {
                    ui.label(
                        RichText::new(edition.short_label())
                            .size(crate::ui::theme::TINY)
                            .color(MUTED),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&account_label)
                                .size(crate::ui::theme::SMALL)
                                .color(if signed_in { TEXT } else { MUTED }),
                        )
                        .truncate(),
                    )
                    .on_hover_text(format!("{}：{}", edition.label(), account_label));
                },
            );
            let action_rect = egui::Rect::from_center_size(
                egui::pos2(right - 12.0, row_rect.center().y),
                vec2(26.0, 24.0),
            );
            if logout_pending {
                egui::Spinner::new().paint_at(ui, action_rect.shrink(5.0));
            } else if signed_in {
                let response = ui
                    .interact(
                        action_rect,
                        ui.id().with(("account-logout", edition)),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("退出{}账号", edition.label()));
                if response.hovered() {
                    ui.painter().rect_filled(action_rect, 4.0, SURFACE);
                }
                paint_icon(
                    ui.painter(),
                    action_rect,
                    Icon::Logout,
                    if response.hovered() { TEXT } else { MUTED },
                );
                if response.clicked() {
                    self.logout(edition);
                }
            } else {
                let response = ui
                    .interact(
                        action_rect,
                        ui.id().with(("account-login-open", edition)),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("登录{}", edition.label()));
                if response.hovered() {
                    ui.painter().rect_filled(action_rect, 4.0, SURFACE);
                }
                ui.painter().text(
                    action_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "登录",
                    FontId::proportional(crate::ui::theme::TINY),
                    BLUE,
                );
                if response.clicked() {
                    self.login_modal_edition = Some(edition);
                }
            }
        }
        let any_controlled = self.enabled_editions().into_iter().any(|e| {
            self.edition_state(e)
                .host
                .as_ref()
                .is_some_and(|h| h.status().connected)
        });
        let any_online = self
            .enabled_editions()
            .into_iter()
            .any(|e| matches!(self.edition_state(e).presence, PresenceState::Online));
        let (presence, color) = if any_controlled {
            ("正在被控", GREEN)
        } else if any_online {
            ("双版待命", GREEN)
        } else {
            presence_text(&self.edition_state(Edition::Domestic).presence)
        };
        let baseline = bounds.top() + 92.0;
        ui.painter()
            .circle_filled(egui::pos2(left + 3.0, baseline), 3.0, color);
        let presence_rect = ui.painter().text(
            egui::pos2(left + 13.0, baseline),
            egui::Align2::LEFT_CENTER,
            presence,
            FontId::proportional(crate::ui::theme::TINY),
            MUTED,
        );
        self.draw_version(
            ui,
            egui::Rect::from_min_max(
                egui::pos2((presence_rect.right() + 8.0).min(right), baseline - 11.0),
                egui::pos2(right, baseline + 11.0),
            ),
        );
    }

    fn draw_version(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        use super::updates::State;
        let current = format!("v{}", env!("CARGO_PKG_VERSION"));
        let (label, color, mut hint, destination) = match &self.updates.state {
            State::Checking => (
                "检查中…".into(),
                MUTED,
                format!("当前版本 {current}，正在检查更新…"),
                None,
            ),
            State::Current => (
                current.clone(),
                MUTED,
                format!(
                    "当前版本 {current}，已是最新{}，点击重新检查",
                    self.updates.release_label()
                ),
                None,
            ),
            State::Ahead => (
                current.clone(),
                MUTED,
                format!(
                    "当前版本 {current} 高于 GitHub 最新{}，点击重新检查",
                    self.updates.release_label()
                ),
                None,
            ),
            State::NoRelease => (
                current.clone(),
                MUTED,
                format!(
                    "当前版本 {current}，暂无公开{}，点击重新检查",
                    self.updates.release_label()
                ),
                None,
            ),
            State::Disabled => (
                current.clone(),
                MUTED,
                format!("当前版本 {current}\n本分支不检查上游的发布"),
                None,
            ),
            State::Failed(error) => (
                format!("{current} !"),
                AMBER,
                format!("当前版本 {current}\n检查更新失败：{error}\n点击重试"),
                None,
            ),
            State::Available {
                version,
                url,
                prerelease,
                ..
            } => {
                let label = format!("↑ v{version}");
                (
                    if label.chars().count() <= 10 {
                        label
                    } else {
                        "有新版本".into()
                    },
                    BLUE,
                    format!(
                        "发现{} v{version}（当前 {current}）\n点击查看更新内容",
                        if *prerelease {
                            "测试版"
                        } else {
                            "新版本"
                        }
                    ),
                    Some(url.clone()),
                )
            }
        };
        let checking = matches!(self.updates.state, State::Checking);
        let wait = self.updates.retry_wait();
        let enabled = !checking && (destination.is_some() || wait == 0);
        if !checking && destination.is_none() && wait > 0 {
            hint.push_str(&format!("\n{wait} 秒后可重新检查"));
        }
        let mut job = egui::text::LayoutJob::simple_singleline(
            label,
            FontId::proportional(crate::ui::theme::TINY),
            Color32::PLACEHOLDER,
        );
        job.wrap.max_width = rect.width().max(0.0);
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        let text = ui.painter().layout_job(job);
        let text_size = text.size();
        let hit_rect = egui::Rect::from_min_size(
            rect.right_center() - vec2(text_size.x, text_size.y * 0.5),
            text_size,
        )
        .expand(2.0)
        .intersect(rect)
        .intersect(ui.clip_rect());
        let response = ui
            .interact(
                hit_rect,
                ui.id().with("check-release"),
                if enabled {
                    Sense::click()
                } else {
                    Sense::hover()
                },
            )
            .on_hover_text(hint);
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, "检查更新")
        });
        let response = if enabled {
            response.on_hover_cursor(egui::CursorIcon::PointingHand)
        } else {
            response
        };
        ui.painter()
            .with_clip_rect(rect.intersect(ui.clip_rect()))
            .galley(
                rect.right_center() - vec2(text_size.x, text_size.y * 0.5),
                text,
                if enabled && response.hovered() {
                    BLUE
                } else {
                    color
                },
            );
        if response.clicked() {
            if destination.is_some() {
                self.updates.dialog_open = true;
            } else {
                self.updates.request(ui.ctx());
            }
        }
    }

    fn alert(&mut self, ui: &mut egui::Ui) {
        self.power_results(ui);
        crate::ui::controls::progress_notice(
            ui.ctx(),
            "device-operation-progress",
            "设备操作",
            self.any_mutation_pending()
                .then_some("正在处理设备操作…"),
        );
        if self.status.kind.is_alert() {
            let icon = match self.status.kind {
                StatusKind::Notice => crate::ui::controls::DialogIcon::Info,
                StatusKind::Error => crate::ui::controls::DialogIcon::Error,
                _ => crate::ui::controls::DialogIcon::Warning,
            };
            crate::ui::controls::notice(
                ui.ctx(),
                "device-center-status",
                "操作提示",
                icon,
                self.status.text.clone(),
            );
            self.status = StatusMessage::info("");
        }
    }

    fn active_view(&mut self, ui: &mut egui::Ui) {
        if self.viewers.active.len() > 1 {
            let mut close = None;
            ui.menu_button(
                format!("观看窗口（{}）", self.viewers.active.len()),
                |ui| {
                    for session in &self.viewers.active {
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    !session.closing,
                                    crate::ui::controls::secondary(&format!(
                                        "{} · {}",
                                        session.alias,
                                        session.device_id.as_deref().unwrap_or("协助连接")
                                    )),
                                )
                                .clicked()
                            {
                                session.handle.focus();
                                ui.close();
                            }
                            if ui
                                .add_enabled(
                                    !session.closing,
                                    crate::ui::controls::secondary(if session.closing {
                                        "正在关闭"
                                    } else {
                                        "断开"
                                    }),
                                )
                                .clicked()
                            {
                                close = Some(session.key.clone());
                                ui.close();
                            }
                        });
                    }
                },
            );
            if let Some(key) = close {
                if let Some(session) = self.viewers.active.iter_mut().find(|s| s.key == key) {
                    session.handle.request_close();
                    session.closing = true;
                }
            }
            if ui
                .add_enabled(
                    self.viewers.active.iter().any(|s| !s.closing),
                    crate::ui::controls::secondary("结束全部观看"),
                )
                .clicked()
            {
                self.stop_viewer();
            }
            return;
        }
        let Some(session) = self.viewers.active.first() else {
            return;
        };
        let closing = session.closing;
        let key = session.key.clone();
        let alias = session.alias.clone();
        // Inline in the existing right-aligned header; never add a session row
        // above the device list or assistance form.
        if ui
            .add_enabled(!closing, crate::ui::controls::secondary("结束观看"))
            .clicked()
        {
            if let Some(session) = self.viewers.active.iter_mut().find(|s| s.key == key) {
                session.handle.request_close();
                session.closing = true;
            }
        }
        let text = if closing {
            format!("正在关闭  {alias}")
        } else {
            format!("观看窗口已打开  ·  {alias}")
        };
        ui.add_sized(
            [
                ui.available_width()
                    .min(crate::ui::theme::SESSION_STATUS_WIDTH)
                    .max(0.),
                crate::ui::theme::CONTROL_HEIGHT,
            ],
            egui::Label::new(
                RichText::new(&text)
                    .size(crate::ui::theme::SMALL)
                    .color(MUTED),
            )
            .truncate(),
        )
        .on_hover_text(text);
    }

    fn empty_state(&mut self, ui: &mut egui::Ui, title: &str, action: Option<&str>) -> bool {
        ui.add_space(56.0);
        ui.vertical_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::hover());
            paint_icon(ui.painter(), rect, Icon::Monitor, MUTED);
            ui.add_space(10.0);
            ui.label(
                RichText::new(title)
                    .size(crate::ui::theme::DIALOG_TITLE)
                    .strong(),
            );
            let clicked = action.is_some_and(|label| {
                ui.add_space(16.0);
                ui.add(crate::ui::controls::secondary(label)).clicked()
            });
            let all_refresh_idle = self
                .enabled_editions()
                .into_iter()
                .all(|e| {
                    let s = self.edition_state(e);
                    s.devices.is_none() && !s.refresh_pending
                });
            let any_login_running = self.active_login_running();
            let any_logout_pending = self.any_logout_pending();
            if all_refresh_idle {
                ui.add_space(16.0);
                let refresh_disabled_hint = if self.has_viewers() {
                    "请先关闭播放窗口后再刷新设备列表"
                } else {
                    "正在处理账号状态，请稍候"
                };
                if ui
                    .add_enabled(
                        !any_login_running && !any_logout_pending && !self.has_viewers(),
                        primary("刷新"),
                    )
                    .on_disabled_hover_text(refresh_disabled_hint)
                    .clicked()
                {
                    self.request_refresh(None);
                }
            }
            clicked
        })
        .inner
    }

    fn shortcuts_page(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("快捷键设置").size(theme::TITLE).strong());
        ui.add_space(18.0);
        crate::ui::controls::page_scroll("center-shortcuts-scroll").show(ui, |ui| {
            self.center_ui.shortcuts.draw(ui);
        });
    }

    fn settings_page(&mut self, ui: &mut egui::Ui) {
        let original_media = self.media;
        let original_window_mode = self.viewer_window_mode;
        ui.label(
            RichText::new("连接设置")
                .size(crate::ui::theme::TITLE)
                .strong(),
        );
        ui.add_space(18.0);
        self.alert(ui);
        crate::ui::controls::page_scroll("center-settings-scroll").show(ui, |ui| {
            section(ui, "服务版本");
            if let Some(settings) = self.edition_settings {
                for (edition, name, hint) in [
                    (
                        Edition::Domestic,
                        "国内版（UU 远程）",
                        "使用网易 UU 远程服务与国内版账号，关闭后保留本地凭据",
                    ),
                    (
                        Edition::International,
                        "国际版（StarDesk）",
                        "使用 StarDesk 国际版服务与海外账号，关闭后保留本地凭据",
                    ),
                ] {
                    let mut enabled = settings.is_enabled(edition);
                    let can_disable = settings.can_disable(edition);
                    let can_toggle = (!enabled || can_disable) && !self.maintenance_busy();
                    form_row(ui, name, hint, |ui| {
                        let resp = ui
                            .add_enabled_ui(can_toggle, |ui| {
                                crate::ui::controls::switch(ui, &mut enabled)
                            })
                            .inner;
                        if !can_toggle && enabled && !can_disable {
                            resp.on_disabled_hover_text("至少需要保留一个启用的服务版本");
                        } else if resp.changed() {
                            self.set_edition_enabled(edition, enabled);
                        }
                    });
                }
            }
            self.startup_settings(ui);
            section(ui, "账号与被控设置");
            let settings_edition = self
                .center_ui
                .active_settings_edition(self.edition_settings);
            if self.dual_enabled() {
                self.edition_tab_bar(ui, settings_edition, |app, next| {
                    app.center_ui.settings_edition = next;
                });
                ui.add_space(8.0);
            }
            let (signed_in, account_display, logout_pending) = {
                let state = self.edition_state(settings_edition);
                (
                    state.is_signed_in(),
                    if state.account_name.trim().is_empty() {
                        "已登录".to_owned()
                    } else {
                        state.account_name.clone()
                    },
                    state.logout_pending,
                )
            };
            form_row(
                ui,
                &format!("{}账号", settings_edition.label()),
                settings_edition.brand_name(),
                |ui| {
                    if logout_pending {
                        ui.label(RichText::new("正在退出…").color(MUTED));
                    } else if signed_in {
                        ui.horizontal(|ui| {
                            if ui.button("退出登录").clicked() {
                                self.logout(settings_edition);
                            }
                            ui.label(RichText::new(&account_display).color(MUTED));
                        });
                    } else if ui.add(primary("立即登录")).clicked() {
                        self.login_modal_edition = Some(settings_edition);
                    }
                },
            );
            self.host_settings(ui, settings_edition);
            self.host_media_settings(ui);
            self.device_card_settings(ui);
            self.notification_settings(ui);
            section(ui, "本机作为主控");
            form_row(
                ui,
                "全屏悬浮球",
                "触屏全屏时点右侧圆球展开操作栏",
                |ui| {
                    crate::ui::controls::switch(ui, &mut self.media.fullscreen_floating_ball);
                },
            );
            form_row(
                ui,
                "设备窗口模式",
                "仅影响新连接；现有观看窗口保持不变",
                |ui| {
                    egui::ComboBox::from_id_salt("viewer-window-mode")
                        .width(238.0)
                        .selected_text(self.viewer_window_mode.label())
                        .show_ui(ui, |ui| {
                            for mode in [
                                crate::application::viewer::ViewerWindowMode::Shared,
                                crate::application::viewer::ViewerWindowMode::Separate,
                            ] {
                                ui.selectable_value(
                                    &mut self.viewer_window_mode,
                                    mode,
                                    mode.label(),
                                );
                            }
                        });
                },
            );
            form_row(ui, "串流帧率", "以远端实际刷新率为准", |ui| {
                egui::ComboBox::from_id_salt("center-fps")
                    .width(238.0)
                    .selected_text(self.media.frame_rate.label(self.local_display))
                    .show_ui(ui, |ui| {
                        for choice in FrameRateChoice::available(self.local_display) {
                            ui.selectable_value(
                                &mut self.media.frame_rate,
                                choice,
                                choice.label(self.local_display),
                            );
                        }
                    });
            });
            form_row(
                ui,
                "编码格式",
                if self.media.codec.restricted() {
                    "已固定，可在高级限制中调整"
                } else {
                    "不可用时自动回退；重连后生效"
                },
                |ui| {
                    if self.media.codec.restricted() {
                        ui.label(self.media.codec.label());
                        return;
                    }
                    egui::ComboBox::from_id_salt("center-codec")
                        .width(238.0)
                        .selected_text(self.media.codec.label())
                        .show_ui(ui, |ui| {
                            for choice in CodecPreference::PREFERRED {
                                ui.selectable_value(&mut self.media.codec, choice, choice.label());
                            }
                        });
                },
            );
            form_row(
                ui,
                "解码器",
                "仅影响本机播放；重连后生效",
                |ui| {
                    if self.media.decoder.mode.hardware() {
                        self.media_inventory.draw(
                            ui,
                            "center-decoder-gpu",
                            &mut self.media.decoder.gpu,
                            false,
                        );
                    } else {
                        ui.label("仅软件解码");
                    }
                },
            );
            let restriction = super::media_preferences::limits_title(
                self.media.decoder.mode,
                self.media
                    .codec
                    .restricted()
                    .then(|| self.media.codec.label()),
            );
            egui::CollapsingHeader::new(restriction)
                .id_salt("controller-codec-limits")
                .show(ui, |ui| {
                    form_row(ui, "解码方式", "", |ui| {
                        egui::ComboBox::from_id_salt("center-decoder")
                            .width(238.)
                            .selected_text(self.media.decoder.mode.label())
                            .show_ui(ui, |ui| {
                                for mode in crate::media::selection::ProcessingMode::ALL {
                                    ui.selectable_value(
                                        &mut self.media.decoder.mode,
                                        mode,
                                        mode.label(),
                                    );
                                }
                            });
                    });
                    form_row(ui, "格式限制", "", |ui| {
                        egui::ComboBox::from_id_salt("center-codec-only")
                            .width(238.)
                            .selected_text(if self.media.codec.restricted() {
                                self.media.codec.label()
                            } else {
                                "不限制"
                            })
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(!self.media.codec.restricted(), "不限制")
                                    .clicked()
                                {
                                    self.media.codec = CodecPreference::Auto;
                                }
                                for codec in CodecPreference::ONLY {
                                    ui.selectable_value(
                                        &mut self.media.codec,
                                        codec,
                                        codec.label(),
                                    );
                                }
                            });
                    });
                });
            if cfg!(not(windows)) {
                form_row(
                    ui,
                    "解码零拷贝",
                    "解码出来的画面直接交给显卡采样，不再经内存拷一遍",
                    |ui| {
                        ui.checkbox(&mut self.media.zero_copy, "启用");
                    },
                );
            }
            form_row(
                ui,
                "连接线路",
                "自动模式支持直连与中转切换",
                |ui| {
                    egui::ComboBox::from_id_salt("center-route")
                        .width(238.0)
                        .selected_text(self.media.transport.label())
                        .show_ui(ui, |ui| {
                            for choice in [
                                TransportChoice::Auto,
                                TransportChoice::P2p,
                                TransportChoice::Relay,
                            ] {
                                ui.selectable_value(
                                    &mut self.media.transport,
                                    choice,
                                    choice.label(),
                                );
                            }
                        });
                },
            );
            #[cfg(windows)]
            {
                let active = self.enabled_editions().into_iter().any(|e| {
                    self.edition_state(e)
                        .host
                        .as_ref()
                        .is_some_and(|h| h.status().session_active)
                });
                self.center_ui.components.management(ui, active);
            }
        });
        if self.viewer_window_mode != original_window_mode
            && let Err(error) = self.viewer_window_mode.save()
        {
            self.viewer_window_mode = original_window_mode;
            self.status = StatusMessage::error(format!("保存设备窗口模式失败：{error:#}"));
        }
        if self.media != original_media {
            // 零拷贝开关是进程内生效的（解码器建池子时读），保存的同时就换过来。
            crate::media::preferences::set_decoder_zero_copy(self.media.zero_copy);
            if let Err(error) = crate::media::preferences::save(self.media) {
                self.media = original_media;
                self.status = StatusMessage::error(format!("保存编解码设置失败：{error:#}"));
            }
        }
    }

    pub(super) fn draw_dialogs(&mut self, ctx: &egui::Context) {
        if self.exit_requested {
            return;
        }
        if self.host_assist_dialog(ctx) {
            return;
        }
        if self.needs_edition_choice || !self.any_signed_in() {
            self.logout_confirmation = None;
            self.takeover_confirmation = None;
            self.login_modal_edition = None;
            return;
        }
        if self.login_modal_edition.is_some() {
            self.login_modal_dialog(ctx);
            return;
        }
        if self.takeover_confirmation.is_some() {
            self.takeover_dialog(ctx);
            return;
        }
        if self.center_ui.power.is_some() {
            self.power_confirmation(ctx);
        } else if self.center_ui.edit.is_some() {
            self.device_edit_dialog(ctx);
        } else if self.tag_sync.is_some() {
            self.tag_sync_dialog(ctx);
        } else if self.logout_confirmation.is_some() {
            self.logout_dialog(ctx);
        } else if self.wol_setup_dialog_blocked_by_admin_auth(ctx) {
            return;
        } else if self.center_ui.wol_setup.is_open() {
            self.wol_setup_dialog(ctx);
        } else if self.center_ui.page != Page::DeviceDetails {
            self.assist_dialogs(ctx);
        }
    }

    fn takeover_dialog(&mut self, ctx: &egui::Context) {
        let Some((edition, generation, device, mode)) = self.takeover_confirmation.take() else {
            return;
        };
        let state = self.edition_state(edition);
        if generation != state.login_generation || state.logout_pending || state.mutation_pending {
            return;
        }
        match crate::session::controller::takeover::confirmation(ctx, edition, &device) {
            Some(true) => {
                let key = DeviceKey::new(edition, &device.device_id);
                if !self.is_viewing_target(edition, &device.device_id) {
                    self.status = StatusMessage::warning("设备已不在可观看清单中，请刷新后重试");
                } else if let Some(issue) = self.viewer_action_issue(&key, &device) {
                    self.status = StatusMessage::warning(issue);
                } else {
                    let approval =
                        crate::session::controller::takeover::Approval::confirmed(&device);
                    if mode == LaunchMode::AppWindows {
                        self.open_details(key.clone());
                        self.center_ui.open_atlas_popup = Some(key);
                        self.start_app_windows_with_takeover(edition, device, Some(approval));
                    } else {
                        self.spawn_viewer_with_takeover(
                            edition,
                            display_alias(&device).to_owned(),
                            Some(device.device_id),
                            None,
                            Some(approval),
                            mode,
                        );
                    }
                }
            }
            Some(false) => {}
            None => self.takeover_confirmation = Some((edition, generation, device, mode)),
        }
    }

    fn device_edit_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut edit) = self.center_ui.edit.take() else {
            return;
        };
        let edition = edit.edition;
        let key = DeviceKey::new(edition, &edit.device.device_id);
        let mutation_pending = self.edition_state(edition).mutation_pending;
        let mut commit = false;
        let mut cancel = false;
        let rename = matches!(edit.action, EditAction::Rename);
        let response = egui::Modal::new(egui::Id::new("edit-account-device"))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(450.0);
                cancel = crate::ui::controls::dialog_header(
                    ui,
                    if rename {
                        "重命名设备"
                    } else {
                        "从账号移除设备？"
                    },
                    if rename {
                        crate::ui::controls::DialogIcon::Edit
                    } else {
                        crate::ui::controls::DialogIcon::Warning
                    },
                    true,
                );
                ui.add(egui::Label::new(display_alias(&edit.device)).wrap());
                ui.label(
                    RichText::new(&edit.device.device_id)
                        .monospace()
                        .small()
                        .color(MUTED),
                );
                ui.add_space(12.0);
                let can_submit = !mutation_pending
                    && (!rename
                        || (!edit.alias.trim().is_empty()
                            && edit.alias != edit.device.alias
                            && !edit.alias.chars().any(char::is_control)));
                let disabled_reason = if mutation_pending {
                    Some("正在保存修改，请稍候")
                } else if !rename {
                    None
                } else if edit.alias.trim().is_empty() {
                    Some("请输入设备名称")
                } else if edit.alias.chars().any(char::is_control) {
                    Some("名称不能包含换行或控制字符")
                } else if edit.alias == edit.device.alias {
                    Some("名称未更改")
                } else {
                    None
                };
                if rename {
                    let input = ui.add_sized(
                        [ui.available_width(), theme::CONTROL_HEIGHT],
                        singleline_input(&mut edit.alias).hint_text("设备名称"),
                    );
                    if edit.focus {
                        input.request_focus();
                        edit.focus = false;
                    }
                    if input.lost_focus()
                        && can_submit
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    {
                        commit = true;
                    }
                    crate::ui::controls::observe_form_notice(
                        ui.ctx(),
                        "device-name-validation",
                        "名称无效",
                        crate::ui::controls::DialogIcon::Warning,
                        edit.alias
                            .chars()
                            .any(char::is_control)
                            .then_some("名称不能包含换行或控制字符"),
                    );
                    if let Some(catalog) = &self.edition_state(edition).catalog
                        && edit.device.device_id == catalog.groups.current_device_id
                        && ui
                            .add(crate::ui::controls::secondary(&format!(
                                "使用短名  {}",
                                catalog.suggested_name
                            )))
                            .clicked()
                    {
                        edit.alias = catalog.suggested_name.clone();
                    }
                } else if self.viewer_for_device(&key).is_some() {
                    ui.colored_label(AMBER, "当前观看将结束。");
                }
                let (accept, dismiss) = crate::ui::controls::dialog_actions(
                    ui,
                    Some(
                        crate::ui::controls::DialogAction::new(if rename {
                            "保存名称"
                        } else {
                            "确认移除"
                        })
                        .enabled(can_submit)
                        .disabled_hint(disabled_reason)
                        .danger(!rename),
                    ),
                    Some("取消"),
                );
                commit |= accept;
                cancel |= dismiss;
            });
        if commit {
            let change = match edit.action {
                EditAction::Rename => DeviceMutation::Rename {
                    edition,
                    id: edit.device.device_id,
                    alias: edit.alias.trim().to_owned(),
                },
                EditAction::Remove => DeviceMutation::Remove {
                    edition,
                    id: edit.device.device_id,
                },
            };
            self.queue_mutation(change);
        } else if !cancel && !response.should_close() {
            self.center_ui.edit = Some(edit);
        }
    }

    fn tag_sync_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.tag_sync.take() else {
            return;
        };
        let mut save = false;
        let mut close = false;
        let response = egui::Modal::new(egui::Id::new("device-tag-sync"))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(520.0);
                close = crate::ui::controls::dialog_header(
                    ui,
                    "数据同步",
                    crate::ui::controls::DialogIcon::Info,
                    true,
                );
                ui.add(
                    egui::Label::new(
                        "同步设备标签与最近连接时间。把同步目录指到网盘、Syncthing 或 git 仓库里的同一个文件夹：\
                         每台机器只写自己的一份文件，读取时按设备合并最新记录，不需要人工合并，也不会产生冲突副本。",
                    )
                    .wrap(),
                );
                ui.add_space(12.0);
                ui.add_sized(
                    [ui.available_width(), theme::CONTROL_HEIGHT],
                    singleline_input(&mut draft).hint_text("同步目录，留空表示只存本机"),
                );
                ui.add_space(6.0);
                let (writer, files, skipped, error, synced_at) = self
                    .tags
                    .as_ref()
                    .map(|store| {
                        let report = store.report();
                        (
                            store.writer().to_owned(),
                            report.files,
                            report.skipped,
                            report.error.clone(),
                            report.at,
                        )
                    })
                    .unwrap_or_default();
                match error {
                    Some(error) => {
                        ui.colored_label(AMBER, error);
                    }
                    None => {
                        let ago = synced_at
                            .and_then(|at| at.elapsed().ok())
                            .map(|elapsed| format!("，{} 秒前", elapsed.as_secs()))
                            .unwrap_or_default();
                        ui.label(
                            RichText::new(format!("已读取 {files} 个文件{ago}"))
                                .size(theme::TINY)
                                .color(MUTED),
                        );
                    }
                }
                if skipped > 0 {
                    ui.colored_label(AMBER, format!("跳过了 {skipped} 个无法读取的文件"));
                }
                ui.label(
                    RichText::new(format!("本机写入 {writer}.json"))
                        .size(theme::TINY)
                        .color(MUTED),
                );
                let (accept, dismiss) = crate::ui::controls::dialog_actions(
                    ui,
                    Some(crate::ui::controls::DialogAction::new("保存并同步").enabled(self.tags.is_some())),
                    Some("关闭"),
                );
                save = accept;
                close |= dismiss;
            });
        if save {
            let path = draft.trim();
            let dir = (!path.is_empty()).then(|| std::path::PathBuf::from(path));
            match self.tags.as_mut().map(|store| store.set_sync_dir(dir)) {
                Some(Ok(())) => {
                    let failure = self
                        .tags
                        .as_ref()
                        .and_then(|store| store.report().error.clone());
                    self.status = match failure {
                        Some(error) => StatusMessage::error(format!("数据同步失败：{error}")),
                        None => StatusMessage::success("数据已同步"),
                    };
                }
                Some(Err(error)) => {
                    self.status = StatusMessage::error(format!("保存同步目录失败：{error:#}"))
                }
                None => self.status = StatusMessage::error("数据存储不可用"),
            }
        } else if !close && !response.should_close() {
            self.tag_sync = Some(draft);
        }
    }

    fn edition_picker_page(&mut self, root: &mut egui::Ui) {
        let mut chosen = None;
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(24))
            .show(root, |ui| {
                let bounds = ui.available_rect_before_wrap();
                let card = egui::Rect::from_center_size(
                    bounds.center(),
                    vec2(760.0_f32.min(bounds.width()), 430.0_f32.min(bounds.height())),
                );
                let painter = ui.painter();
                painter.rect_filled(
                    card.translate(vec2(0.0, 8.0)),
                    theme::PANEL_RADIUS,
                    Color32::from_black_alpha(28),
                );
                painter.rect_filled(card, theme::PANEL_RADIUS, SURFACE);
                painter.rect_stroke(
                    card,
                    theme::PANEL_RADIUS,
                    Stroke::new(1.0, LINE),
                    egui::StrokeKind::Inside,
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .id_salt("edition-picker")
                        .max_rect(card.shrink(32.0))
                        .layout(egui::Layout::top_down(Align::Center)),
                    |ui| {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let (icon_rect, _) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
                            crate::ui::branding::paint(ui.painter(), icon_rect, &self.brand_texture);
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(crate::APP_NAME)
                                    .size(crate::ui::theme::TITLE)
                                    .strong(),
                            );
                        });
                        ui.add_space(16.0);
                        ui.label(
                            RichText::new("选择服务版本")
                                .size(crate::ui::theme::TITLE)
                                .strong(),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("请选择先使用的服务版本；稍后可在「连接设置」中开启双版本同时使用")
                                .color(MUTED),
                        );
                        ui.add_space(26.0);
                        ui.columns(2, |columns| {
                            for (idx, (edition, title, subtitle, desc, btn)) in [
                                (
                                    Edition::Domestic,
                                    "国内版（UU 远程）",
                                    "网易 UU 远程服务",
                                    "使用网易 UU 远程账号，支持扫码与手机号短信登录。",
                                    "进入国内版",
                                ),
                                (
                                    Edition::International,
                                    "国际版（StarDesk）",
                                    "StarDesk 海外服务",
                                    "使用 StarDesk 账号，支持 Google 账号与邮箱验证码登录。",
                                    "进入国际版",
                                ),
                            ]
                            .into_iter()
                            .enumerate()
                            {
                                let ui = &mut columns[idx];
                                crate::ui::controls::section_frame()
                                    .inner_margin(egui::Margin::same(22))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.set_min_height(190.0);
                                        ui.label(
                                            RichText::new(title)
                                                .size(crate::ui::theme::SECTION)
                                                .strong(),
                                        );
                                        ui.add_space(4.0);
                                        ui.label(RichText::new(subtitle).small().color(BLUE));
                                        ui.add_space(12.0);
                                        ui.add(egui::Label::new(RichText::new(desc).color(MUTED)).wrap());
                                        ui.add_space(20.0);
                                        if ui
                                            .add_sized(
                                                [ui.available_width(), theme::CONTROL_HEIGHT],
                                                primary(btn),
                                            )
                                            .clicked()
                                        {
                                            chosen = Some(edition);
                                        }
                                    });
                            }
                        });
                    },
                );
            });
        if let Some(edition) = chosen {
            self.select_initial_edition(edition);
        }
    }

    fn loading_page(&self, root: &mut egui::Ui, edition: Edition) {
        let state = self.edition_state(edition);
        let dual = self.dual_enabled();
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG))
            .show(root, |ui| {
                let bounds = ui.available_rect_before_wrap();
                let center = bounds.center();
                crate::ui::branding::paint(
                    ui.painter(),
                    egui::Rect::from_center_size(center - vec2(0.0, 192.0), vec2(88.0, 88.0)),
                    &self.brand_texture,
                );
                let heading = if dual {
                    format!("{} · {}", crate::APP_NAME, edition.label())
                } else {
                    format!("{} · {}", crate::APP_NAME, edition.brand_name())
                };
                ui.painter().text(
                    center - vec2(0.0, 128.0),
                    egui::Align2::CENTER_CENTER,
                    heading,
                    FontId::proportional(crate::ui::theme::TITLE),
                    TEXT,
                );
                let width = (bounds.width() - 48.0).min(440.0);
                let rect = egui::Rect::from_min_size(
                    egui::pos2(center.x - width / 2.0, center.y - 88.0),
                    vec2(width, 330.0),
                );
                let mut content = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("startup-progress")
                        .max_rect(rect)
                        .layout(egui::Layout::top_down(Align::Min)),
                );
                let current = state.startup_stage.index();
                content.horizontal(|ui| {
                    ui.strong(state.startup_stage.title());
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.weak(format!(
                            "步骤 {} / {}",
                            current + 1,
                            StartupStage::ALL.len()
                        ));
                    });
                });
                let detail = if state.startup_stage == StartupStage::Devices
                    && !ui.ctx().input(|i| i.focused)
                {
                    "窗口不在前台，设备清单刷新已暂停；返回窗口后继续加载。".to_owned()
                } else {
                    state.startup_stage.detail_for(edition)
                };
                content.add(
                    egui::Label::new(
                        RichText::new(detail)
                            .size(crate::ui::theme::COMPACT_TEXT)
                            .color(MUTED),
                    )
                    .wrap(),
                );
                content.add_space(6.0);
                // Completed stages, not an estimate of remaining time.
                content.add(
                    egui::ProgressBar::new(current as f32 / StartupStage::ALL.len() as f32)
                        .desired_width(width)
                        .desired_height(7.0)
                        .fill(BLUE),
                );
                content.add_space(12.0);
                for (index, stage) in StartupStage::ALL.iter().enumerate() {
                    let active = index == current;
                    content.horizontal(|ui| {
                        let (mark, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                        if index < current {
                            let c = mark.center();
                            ui.painter().line_segment(
                                [c + vec2(-4.0, 0.0), c + vec2(-1.0, 3.0)],
                                Stroke::new(1.5, GREEN),
                            );
                            ui.painter().line_segment(
                                [c + vec2(-1.0, 3.0), c + vec2(5.0, -4.0)],
                                Stroke::new(1.5, GREEN),
                            );
                        } else {
                            ui.painter().circle_stroke(
                                mark.center(),
                                4.0,
                                Stroke::new(1.3, if active { BLUE } else { LINE }),
                            );
                            if active {
                                ui.painter().circle_filled(mark.center(), 2.0, BLUE);
                            }
                        }
                        ui.label(
                            RichText::new(stage.title())
                                .size(crate::ui::theme::COMPACT_TEXT)
                                .color(if active { TEXT } else { MUTED }),
                        );
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            let status = if index < current {
                                "已完成".into()
                            } else if active {
                                let elapsed = state.startup_stage_since.elapsed().as_secs();
                                if elapsed >= 3 {
                                    format!("进行中 · {elapsed} 秒")
                                } else {
                                    "进行中".into()
                                }
                            } else {
                                "等待".into()
                            };
                            ui.label(
                                RichText::new(status)
                                    .size(crate::ui::theme::SMALL)
                                    .color(if active { BLUE } else { MUTED }),
                            );
                        });
                    });
                }
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            });
    }

    fn draw_edition_login_columns(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        edition: Edition,
        col_width: f32,
        total_height: f32,
    ) {
        let mut qr_action = QrAction::None;
        let mut phone_action = PhoneAction::default();
        let mut email_action = EmailAction::default();
        let mut google_action = GoogleAction::default();
        let locked = {
            let state = self.edition_state(edition);
            state.login_restoring
                || state.logout_pending
                || self.has_viewers_for(edition)
                || state.mutation_pending
        };
        if edition == Edition::Domestic {
            let need_auto_qr = {
                let state = self.edition_state(edition);
                !locked
                    && !state.qr_running
                    && state.login_qr.is_none()
                    && state.login_error.is_none()
            };
            if need_auto_qr {
                self.begin_login(edition, ctx);
            }
        }
        let available = ui.available_rect_before_wrap();
        let center_x = available.center().x;
        let col_offset = (col_width * 0.5 + 24.0).min(available.width() * 0.25 + 8.0);
        let painter = ui.painter();
        painter.vline(
            center_x,
            (available.top() + 8.0)..=(available.top() + total_height),
            Stroke::new(1.0, LINE),
        );
        match edition {
            Edition::Domestic => {
                for (method, cx, heading) in [
                    (LoginMethod::Qr, center_x - col_offset, "扫码登录"),
                    (LoginMethod::Phone, center_x + col_offset, "短信登录"),
                ] {
                    let column = egui::Rect::from_min_max(
                        egui::pos2(cx - col_width * 0.5, available.top()),
                        egui::pos2(cx + col_width * 0.5, available.top() + total_height),
                    );
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .id_salt((edition, heading))
                            .max_rect(column)
                            .layout(egui::Layout::top_down(Align::Center)),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            ui.label(
                                RichText::new(heading)
                                    .size(crate::ui::theme::SECTION)
                                    .strong(),
                            );
                            ui.add_space(18.0);
                            match method {
                                LoginMethod::Qr => {
                                    let state = self.edition_state(edition);
                                    qr_action = qr_form(
                                        ui,
                                        state.login_qr.as_ref(),
                                        state.login_restoring || state.qr_running,
                                        !locked,
                                        &state.login_status,
                                        state.login_error.as_deref(),
                                    );
                                }
                                LoginMethod::Phone => {
                                    let state = self.edition_mut(edition);
                                    let running = state.phone.sending || state.phone.submitting;
                                    phone_action = phone_form(
                                        ui,
                                        &mut state.phone,
                                        locked || running,
                                        running && !locked,
                                    );
                                }
                                _ => {}
                            }
                        },
                    );
                }
            }
            Edition::International => {
                for (method, cx, heading) in [
                    (LoginMethod::Google, center_x - col_offset, "Google 登录"),
                    (LoginMethod::Email, center_x + col_offset, "邮箱验证码登录"),
                ] {
                    let column = egui::Rect::from_min_max(
                        egui::pos2(cx - col_width * 0.5, available.top()),
                        egui::pos2(cx + col_width * 0.5, available.top() + total_height),
                    );
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .id_salt((edition, heading))
                            .max_rect(column)
                            .layout(egui::Layout::top_down(Align::Center)),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            ui.label(
                                RichText::new(heading)
                                    .size(crate::ui::theme::SECTION)
                                    .strong(),
                            );
                            ui.add_space(18.0);
                            match method {
                                LoginMethod::Google => {
                                    let state = self.edition_state(edition);
                                    google_action = google_form(ui, ctx, &state.google, locked);
                                }
                                LoginMethod::Email => {
                                    let state = self.edition_mut(edition);
                                    let running = state.email.sending || state.email.submitting;
                                    email_action = email_form(
                                        ui,
                                        &mut state.email,
                                        locked || running,
                                        running && !locked,
                                    );
                                }
                                _ => {}
                            }
                        },
                    );
                }
            }
        }
        if phone_action.cancel {
            self.cancel_phone_login();
        } else if qr_action == QrAction::Start {
            self.begin_login(edition, ctx);
        } else if phone_action.send {
            self.request_sms_code();
        } else if phone_action.submit {
            self.submit_sms_login();
        } else if google_action.cancel {
            self.cancel_google_login();
        } else if google_action.start {
            self.start_google_login();
        } else if email_action.cancel {
            self.cancel_email_login();
        } else if email_action.send {
            self.request_email_code();
        } else if email_action.submit {
            self.submit_email_login();
        }
    }

    fn login_modal_dialog(&mut self, ctx: &egui::Context) {
        let Some(edition) = self.login_modal_edition else {
            return;
        };
        if self.edition_state(edition).is_signed_in() || !self.is_edition_enabled(edition) {
            self.login_modal_edition = None;
            return;
        }
        let mut close = false;
        let response = egui::Modal::new(egui::Id::new(("edition-login-modal", edition)))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(740.0_f32.min(ctx.content_rect().width() - 48.0));
                close = crate::ui::controls::dialog_header(
                    ui,
                    &format!("登录{}（{}）", edition.label(), edition.brand_name()),
                    crate::ui::controls::DialogIcon::Info,
                    true,
                );
                ui.add_space(8.0);
                let (slot, _) = ui.allocate_exact_size(vec2(ui.available_width(), 360.0), Sense::hover());
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(slot));
                self.draw_edition_login_columns(&mut child, ctx, edition, 310.0, 350.0);
            });
        if close || response.should_close() {
            self.cancel_login(edition);
            self.login_modal_edition = None;
        }
    }

    fn login_page(&mut self, root: &mut egui::Ui) {
        let ctx = root.ctx().clone();
        let dual = self.dual_enabled();
        if self.center_ui.guest_assist_open {
            let guest_edition = self
                .center_ui
                .active_guest_assist_edition(self.edition_settings);
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(BG).inner_margin(32))
                .show(root, |ui| {
                    self.alert(ui);
                    let can_escape = ui.ctx().memory(|m| m.top_modal_layer().is_none())
                        && !egui::Popup::is_any_open(ui.ctx());
                    if crate::ui::controls::back_button(ui, "返回登录").clicked()
                        || (can_escape
                            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
                    {
                        self.center_ui.guest_assist_open = false;
                        return;
                    }
                    ui.add_space(16.0);
                    ui.label(RichText::new("远程协助").size(theme::TITLE).strong());
                    if dual {
                        ui.add_space(6.0);
                        self.edition_tab_bar(ui, guest_edition, |app, next| {
                            app.center_ui.guest_assist_edition = next;
                        });
                    }
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!(
                            "无需登录，将{}设备 ID 和验证码分享给协助你的人。",
                            guest_edition.brand_name()
                        ))
                        .color(MUTED),
                    );
                    ui.add_space(16.0);
                    crate::ui::controls::page_scroll("guest-assist-scroll").show(ui, |ui| {
                        if self
                            .edition_state(guest_edition)
                            .host
                            .as_ref()
                            .is_some_and(|h| h.is_guest())
                        {
                            self.host_assist_controls(ui, guest_edition);
                            self.notification_settings(ui);
                            if let Some(host) = &self.edition_state(guest_edition).host {
                                let status = host.status();
                                ui.add_space(12.0);
                                ui.label(if status.connected {
                                    "正在接受远程协助"
                                } else if !host.assistance.settings().enabled {
                                    "尚未开启远程协助"
                                } else {
                                    &status.message
                                });
                                if status.session_active
                                    && ui.add(crate::ui::controls::secondary("断开连接")).clicked()
                                {
                                    host.disconnect();
                                }
                                if let Some(error) = status.error {
                                    ui.colored_label(AMBER, error);
                                }
                            }
                        } else {
                            ui.label("正在准备本机协助…");
                        }
                    });
                });
            return;
        }
        egui::Panel::bottom("guest-assist-entry")
            .frame(egui::Frame::new().fill(BG).inner_margin(16))
            .show(root, |ui| {
                ui.vertical_centered(|ui| {
                    if ui
                        .add(crate::ui::controls::secondary("无需登录 · 接受远程协助"))
                        .clicked()
                    {
                        self.cancel_login(self.active_login_edition);
                        self.center_ui.guest_assist_open = true;
                        self.center_ui.guest_assist_edition = self.active_login_edition;
                    }
                });
            });
        if !self.is_edition_enabled(self.active_login_edition)
            && let Some(first) = self.enabled_editions().into_iter().next()
        {
            self.active_login_edition = first;
        }
        let edition = self.active_login_edition;
        let mut switch_picker = false;
        let mut picked_tab = None;
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(24))
            .show(root, |ui| {
                let bounds = ui.available_rect_before_wrap();
                let card = egui::Rect::from_center_size(
                    bounds.center(),
                    vec2(800.0_f32.min(bounds.width()), 530.0_f32.min(bounds.height())),
                );
                let painter = ui.painter();
                painter.rect_filled(
                    card.translate(vec2(0.0, 8.0)),
                    theme::PANEL_RADIUS,
                    Color32::from_black_alpha(28),
                );
                painter.rect_filled(card, theme::PANEL_RADIUS, SURFACE);
                painter.rect_stroke(
                    card,
                    theme::PANEL_RADIUS,
                    Stroke::new(1.0, LINE),
                    egui::StrokeKind::Inside,
                );
                let heading_text = format!("{} · {}", crate::APP_NAME, edition.brand_name());
                let title = painter.layout_no_wrap(
                    heading_text,
                    FontId::proportional(crate::ui::theme::TITLE),
                    TEXT,
                );
                let brand_width = 36.0 + 12.0 + title.size().x;
                let brand = egui::Rect::from_min_size(
                    egui::pos2(card.center().x - brand_width * 0.5, card.top() + 28.0),
                    vec2(36.0, 36.0),
                );
                crate::ui::branding::paint(painter, brand, &self.brand_texture);
                painter.galley(
                    brand.right_center() + vec2(12.0, -title.size().y * 0.5),
                    title,
                    TEXT,
                );
                if !dual {
                    let top_left = egui::Rect::from_min_size(
                        card.min + vec2(20.0, 20.0),
                        vec2(130.0, theme::CONTROL_HEIGHT),
                    );
                    let mut back_ui = ui.new_child(egui::UiBuilder::new().max_rect(top_left));
                    if back_ui
                        .add(crate::ui::controls::secondary("← 切换版本"))
                        .clicked()
                    {
                        switch_picker = true;
                    }
                }
                let content_top = if dual {
                    let tab_rect = egui::Rect::from_min_max(
                        egui::pos2(card.left() + 24.0, card.top() + 74.0),
                        egui::pos2(card.right() - 24.0, card.top() + 108.0),
                    );
                    let mut tab_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(tab_rect)
                            .layout(egui::Layout::top_down(Align::Center)),
                    );
                    tab_ui.horizontal(|ui| {
                        for item in Edition::ALL {
                            if !self.is_edition_enabled(item) {
                                continue;
                            }
                            let label = format!("{}（{}）", item.label(), item.brand_name());
                            if ui.selectable_label(edition == item, label).clicked() && edition != item
                            {
                                picked_tab = Some(item);
                            }
                        }
                    });
                    card.top() + 118.0
                } else {
                    card.top() + 98.0
                };
                let body_rect = egui::Rect::from_min_max(
                    egui::pos2(card.left() + 24.0, content_top),
                    egui::pos2(card.right() - 24.0, card.bottom() - 20.0),
                );
                let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(body_rect));
                self.draw_edition_login_columns(
                    &mut body_ui,
                    &ctx,
                    edition,
                    320.0,
                    (body_rect.height() - 10.0).max(200.0),
                );
            });
        if switch_picker {
            self.cancel_login(edition);
            self.needs_edition_choice = true;
        } else if let Some(next) = picked_tab {
            self.active_login_edition = next;
        }
    }
}

#[derive(Default)]
struct GoogleAction {
    start: bool,
    cancel: bool,
}

fn google_form(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    google: &GoogleForm,
    locked: bool,
) -> GoogleAction {
    let mut action = GoogleAction::default();
    let width = ui.available_width();
    ui.allocate_ui_with_layout(vec2(width, 0.0), egui::Layout::top_down(Align::Min), |ui| {
        ui.spacing_mut().item_spacing.y = 10.0;
        ui.label(
            RichText::new("通过系统浏览器完成 Google 账号授权，授权成功后将自动登录 StarDesk。")
                .color(MUTED),
        );
        ui.add_space(6.0);
        if google.running {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(16.0));
                ui.label(
                    RichText::new(if google.status.is_empty() {
                        "正在等待 Google 授权…"
                    } else {
                        &google.status
                    })
                    .size(theme::COMPACT_TEXT),
                );
            });
            if let Some(url) = &google.auth_url {
                ui.add_space(4.0);
                if ui
                    .add_sized(
                        [width, theme::CONTROL_HEIGHT],
                        crate::ui::controls::secondary("重新打开浏览器授权"),
                    )
                    .clicked()
                {
                    ctx.open_url(egui::OpenUrl::new_tab(url));
                }
                let copied_id = ui.id().with("google-url-copied");
                let copied = ui
                    .ctx()
                    .data(|data| data.get_temp::<Instant>(copied_id))
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(2));
                if ui
                    .add_sized(
                        [width, theme::CONTROL_HEIGHT],
                        crate::ui::controls::secondary(if copied {
                            "已复制授权链接"
                        } else {
                            "复制授权链接"
                        }),
                    )
                    .clicked()
                {
                    ctx.copy_text(url.clone());
                    ui.ctx()
                        .data_mut(|data| data.insert_temp(copied_id, Instant::now()));
                }
            }
            ui.add_space(4.0);
            action.cancel = ui
                .add_sized([width, theme::CONTROL_HEIGHT], login_button("取消"))
                .clicked();
        } else {
            action.start = ui
                .add_enabled_ui(!locked, |ui| {
                    ui.add_sized(
                        [width, theme::CONTROL_HEIGHT],
                        crate::ui::controls::centered_primary("使用 Google 账号登录"),
                    )
                })
                .inner
                .clicked();
            if let Some(err) = &google.error {
                ui.add(
                    egui::Label::new(
                        RichText::new(err)
                            .size(theme::COMPACT_TEXT)
                            .color(AMBER),
                    )
                    .wrap(),
                );
            } else if !google.status.is_empty() {
                ui.label(
                    RichText::new(&google.status)
                        .size(theme::COMPACT_TEXT)
                        .color(MUTED),
                );
            }
        }
    });
    action
}

#[derive(Default)]
struct EmailAction {
    send: bool,
    submit: bool,
    cancel: bool,
}

fn email_form(
    ui: &mut egui::Ui,
    email: &mut EmailForm,
    busy: bool,
    can_cancel: bool,
) -> EmailAction {
    let before = email.contact().ok();
    let mut action = EmailAction::default();
    let width = ui.available_width();
    ui.allocate_ui_with_layout(vec2(width, 0.0), egui::Layout::top_down(Align::Min), |ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        ui.label(RichText::new("邮箱地址").color(MUTED));
        ui.add_enabled_ui(!busy, |ui| {
            ui.add_sized(
                [width, theme::CONTROL_HEIGHT],
                singleline_input(&mut email.address)
                    .hint_text("请输入邮箱地址")
                    .char_limit(128),
            );
        });
        if email.contact().ok() != before {
            email.code.clear();
            email.status.clear();
            email.error = None;
        }
        ui.add_space(14.0);
        ui.label(RichText::new("验证码").color(MUTED));
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!busy, |ui| {
                let response = ui.add_sized(
                    [
                        width - theme::AUTH_CODE_ACTION_WIDTH - 8.0,
                        theme::CONTROL_HEIGHT,
                    ],
                    singleline_input(&mut email.code)
                        .hint_text("6位邮箱验证码")
                        .char_limit(6),
                );
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    action.submit = email.can_submit();
                }
            });
            let remaining = email.remaining();
            let label = if email.sending {
                "发送中…".into()
            } else if remaining > 0 {
                format!("{remaining}秒后重发")
            } else {
                "获取验证码".into()
            };
            let send_disabled_hint = if busy {
                "正在处理，请稍候"
            } else if remaining > 0 {
                "请等待倒计时结束后重发"
            } else if !email.agreed {
                "请先勾选同意用户协议和隐私政策"
            } else {
                "请输入有效的邮箱地址"
            };
            action.send = ui
                .add_enabled(
                    !busy && remaining == 0 && email.agreed && email.contact().is_ok(),
                    login_button(&label)
                        .min_size(vec2(theme::AUTH_CODE_ACTION_WIDTH, theme::CONTROL_HEIGHT)),
                )
                .on_disabled_hover_text(send_disabled_hint)
                .clicked();
        });
        ui.add_space(12.0);
        ui.add_enabled_ui(!busy, |ui| {
            let profile = Edition::International.profile();
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.spacing_mut().interact_size.y = 20.0;
                ui.checkbox(
                    &mut email.agreed,
                    RichText::new("我已阅读并同意").size(crate::ui::theme::SMALL),
                );
                ui.hyperlink_to(
                    RichText::new("用户协议").size(crate::ui::theme::SMALL),
                    profile.terms_url,
                );
                ui.label(RichText::new("和").size(crate::ui::theme::SMALL));
                ui.hyperlink_to(
                    RichText::new("隐私政策").size(crate::ui::theme::SMALL),
                    profile.privacy_url,
                );
            });
        });
        ui.add_space(18.0);
        let login_disabled_hint = if busy {
            "正在登录，请稍候"
        } else if !email.agreed {
            "请先勾选同意用户协议和隐私政策"
        } else if let Ok(contact) = email.contact() {
            if email.requested.as_ref() != Some(&contact) {
                "请先获取邮箱验证码"
            } else {
                "请输入 6 位邮箱验证码"
            }
        } else {
            "请输入有效的邮箱地址"
        };
        action.submit |= ui
            .add_enabled_ui(!busy && email.can_submit(), |ui| {
                ui.add_sized(
                    [width, theme::CONTROL_HEIGHT],
                    crate::ui::controls::centered_primary(if busy && !email.sending {
                        "正在登录…"
                    } else {
                        "登录"
                    }),
                )
            })
            .inner
            .on_disabled_hover_text(login_disabled_hint)
            .clicked();
        if !busy && !email.status.is_empty() {
            crate::ui::controls::notice(
                ui.ctx(),
                "email-login-result",
                "登录提示",
                if email.error.is_some() {
                    crate::ui::controls::DialogIcon::Error
                } else {
                    crate::ui::controls::DialogIcon::Info
                },
                std::mem::take(&mut email.status),
            );
        }
        if can_cancel {
            ui.add_space(8.0);
            action.cancel = ui
                .add_sized(
                    [width, theme::CONTROL_HEIGHT],
                    login_button("取消").frame(false),
                )
                .clicked();
        }
    });
    action
}

#[derive(Default)]
struct PhoneAction {
    send: bool,
    submit: bool,
    cancel: bool,
}

fn phone_form(
    ui: &mut egui::Ui,
    phone: &mut PhoneForm,
    busy: bool,
    can_cancel: bool,
) -> PhoneAction {
    let before = phone.contact().ok();
    let mut action = PhoneAction::default();
    let width = ui.available_width();
    ui.allocate_ui_with_layout(vec2(width, 0.0), egui::Layout::top_down(Align::Min), |ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        ui.label(RichText::new("手机号").color(MUTED));
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal(|ui| {
                ui.add_sized(
                    [theme::AUTH_COUNTRY_WIDTH, theme::CONTROL_HEIGHT],
                    singleline_input(&mut phone.country)
                        .hint_text("+86")
                        .char_limit(6)
                        .horizontal_align(Align::Center),
                );
                ui.add_sized(
                    [
                        width - theme::AUTH_COUNTRY_WIDTH - 8.0,
                        theme::CONTROL_HEIGHT,
                    ],
                    singleline_input(&mut phone.mobile)
                        .hint_text("请输入手机号")
                        .char_limit(24),
                );
            });
        });
        if phone.contact().ok() != before {
            phone.code.clear();
            phone.status.clear();
            phone.error = None;
        }
        ui.add_space(14.0);
        ui.label(RichText::new("验证码").color(MUTED));
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!busy, |ui| {
                let response = ui.add_sized(
                    [
                        width - theme::AUTH_CODE_ACTION_WIDTH - 8.0,
                        theme::CONTROL_HEIGHT,
                    ],
                    singleline_input(&mut phone.code)
                        .hint_text("6位短信验证码")
                        .char_limit(6),
                );
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    action.submit = phone.can_submit();
                }
            });
            let remaining = phone.remaining();
            let label = if phone.sending {
                "发送中…".into()
            } else if remaining > 0 {
                format!("{remaining}秒后重发")
            } else {
                "获取验证码".into()
            };
            let send_disabled_hint = if busy {
                "正在处理，请稍候"
            } else if remaining > 0 {
                "请等待倒计时结束后重发"
            } else if !phone.agreed {
                "请先勾选同意用户协议和隐私政策"
            } else {
                "请输入有效的手机号"
            };
            action.send = ui
                .add_enabled(
                    !busy && remaining == 0 && phone.agreed && phone.contact().is_ok(),
                    login_button(&label)
                        .min_size(vec2(theme::AUTH_CODE_ACTION_WIDTH, theme::CONTROL_HEIGHT)),
                )
                .on_disabled_hover_text(send_disabled_hint)
                .clicked();
        });
        ui.add_space(12.0);
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.spacing_mut().interact_size.y = 20.0;
                ui.checkbox(
                    &mut phone.agreed,
                    RichText::new("我已阅读并同意").size(crate::ui::theme::SMALL),
                );
                ui.hyperlink_to(
                    RichText::new("用户协议").size(crate::ui::theme::SMALL),
                    login::sms::TERMS_URL,
                );
                ui.label(RichText::new("和").size(crate::ui::theme::SMALL));
                ui.hyperlink_to(
                    RichText::new("隐私政策").size(crate::ui::theme::SMALL),
                    login::sms::PRIVACY_URL,
                );
            });
        });
        ui.add_space(18.0);
        let login_disabled_hint = if busy {
            "正在登录，请稍候"
        } else if !phone.agreed {
            "请先勾选同意用户协议和隐私政策"
        } else if let Ok(contact) = phone.contact() {
            if phone.requested.as_ref() != Some(&contact) {
                "请先获取短信验证码"
            } else {
                "请输入 6 位短信验证码"
            }
        } else {
            "请输入有效的手机号"
        };
        action.submit |= ui
            .add_enabled_ui(!busy && phone.can_submit(), |ui| {
                ui.add_sized(
                    [width, theme::CONTROL_HEIGHT],
                    crate::ui::controls::centered_primary(if busy && !phone.sending {
                        "正在登录…"
                    } else {
                        "登录"
                    }),
                )
            })
            .inner
            .on_disabled_hover_text(login_disabled_hint)
            .clicked();
        if !busy && !phone.status.is_empty() {
            crate::ui::controls::notice(
                ui.ctx(),
                "phone-login-result",
                "登录提示",
                if phone.error.is_some() {
                    crate::ui::controls::DialogIcon::Error
                } else {
                    crate::ui::controls::DialogIcon::Info
                },
                std::mem::take(&mut phone.status),
            );
        }
        if can_cancel {
            ui.add_space(8.0);
            action.cancel = ui
                .add_sized(
                    [width, theme::CONTROL_HEIGHT],
                    login_button("取消").frame(false),
                )
                .clicked();
        }
    });
    action
}

impl DeviceCenterApp {
    fn logout_dialog(&mut self, ctx: &egui::Context) {
        let Some(edition) = self.logout_confirmation else {
            return;
        };
        let mut confirm = false;
        let mut cancel = false;
        let response = egui::Modal::new(egui::Id::new(("center-logout", edition)))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(410.0);
                cancel = crate::ui::controls::dialog_header(
                    ui,
                    &format!("退出{}登录？", edition.label()),
                    crate::ui::controls::DialogIcon::Warning,
                    true,
                );
                ui.label(format!(
                    "{}当前连接将结束，本机设备也会从该账号中移除。",
                    edition.label()
                ));
                let (accept, dismiss) = crate::ui::controls::dialog_actions(
                    ui,
                    Some(crate::ui::controls::DialogAction::new("退出登录").danger(true)),
                    Some("取消"),
                );
                confirm = accept;
                cancel |= dismiss;
            });
        if confirm {
            self.cancel_login(edition);
            self.confirm_logout(edition);
            self.status = StatusMessage::info(format!(
                "正在结束{}观看并退出账号…",
                edition.label()
            ));
        } else if cancel || response.should_close() {
            self.logout_confirmation = None;
        }
    }
}
