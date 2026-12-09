//! One device-state model for lists and details. Local ownership is session-based.
use super::*;
use crate::ui::theme;

#[derive(Clone, Copy)]
enum State {
    Online,
    Offline,
    Unknown,
    Restricted,
    OtherDevice,
    Connecting,
    Connected,
    Viewing,
    Controlling,
    Forwarding,
    Closing,
    PowerPending,
}

pub(crate) struct DeviceStatus {
    state: State,
}

impl DeviceStatus {
    pub(crate) fn label(&self) -> &'static str {
        match self.state {
            State::Online => "在线",
            State::Offline => "离线",
            State::Unknown => "状态未知",
            State::Restricted => "未开放连接",
            State::OtherDevice => "其他设备使用",
            State::Connecting => "本机连接中",
            State::Connected => "本机已连接",
            State::Viewing => "本机观看中",
            State::Controlling => "本机控制中",
            State::Forwarding => "本机转发中",
            State::Closing => "正在结束观看",
            State::PowerPending => "等待电源操作",
        }
    }

    pub(crate) fn color(&self) -> egui::Color32 {
        match self.state {
            State::Online => theme::GREEN,
            State::OtherDevice | State::Restricted | State::PowerPending => theme::AMBER,
            State::Offline | State::Unknown => theme::MUTED,
            _ => theme::ACCENT,
        }
    }
}

pub(crate) fn connection_status(
    edition: Edition,
    device: &DeviceInfo,
    controller: &str,
) -> DeviceStatus {
    resolve(edition, device, Some(controller), None, false, false)
}

fn resolve(
    edition: Edition,
    device: &DeviceInfo,
    controller: Option<&str>,
    viewer: Option<bool>,
    closing: bool,
    power_pending: bool,
) -> DeviceStatus {
    let activity = controller.and_then(|id| {
        crate::session::controller::gui_connection_activity(edition, id, &device.device_id)
    });
    let terminal_state = controller
        .and_then(|id| crate::features::terminal::service::snapshot(edition, id, &device.device_id));
    // 终端、以及本机自己开着的其他连接都不占观看会话；不认它们的话，开着
    // 终端的设备会被当成「其他设备使用」。
    let terminal = controller.is_some_and(|id| {
        device.occupied_by(id)
            || terminal_state
                .as_ref()
                .is_some_and(|state| state.phase == crate::features::terminal::service::Phase::Ready)
    });
    let mapping = controller.and_then(|id| {
        crate::features::port_mapping::service::status(edition, id, &device.device_id)
    });
    let app_windows = controller.and_then(|id| {
        crate::features::window_atlas::service::snapshot(edition, id, &device.device_id)
    });
    let forwarding =
        mapping.as_ref().is_some_and(|s| s.enabled && s.connected) && activity.is_some();
    let state = if power_pending {
        State::PowerPending
    } else if viewer.is_some() && closing {
        State::Closing
    } else if activity
        .as_ref()
        .is_some_and(|s| s.viewing && s.controlling)
    {
        State::Controlling
    } else if viewer == Some(true) && activity.is_some() {
        State::Viewing
    } else if viewer.is_some() {
        State::Connecting
    } else if activity.as_ref().is_some_and(|s| s.viewing) {
        State::Viewing
    } else if forwarding {
        State::Forwarding
    } else if activity.is_some()
        || terminal
        || app_windows
            .as_ref()
            .is_some_and(|s| s.phase == crate::features::window_atlas::service::Phase::Ready)
    {
        State::Connected
    } else if mapping.as_ref().is_some_and(|s| s.enabled && s.busy)
        || terminal_state
            .as_ref()
            .is_some_and(|s| s.phase == crate::features::terminal::service::Phase::Connecting)
        || app_windows
            .as_ref()
            .is_some_and(|s| s.phase == crate::features::window_atlas::service::Phase::Connecting)
    {
        State::Connecting
    } else if device.status == "DISCONNECTED" {
        State::Offline
    } else if !device.is_connected() {
        State::Unknown
    } else if device.participant_count() > 0 && !terminal {
        State::OtherDevice
    } else if matches!(device.platform, 1 | 4 | 8)
        && (!device.controllable || !device.controlled_support)
    {
        State::Restricted
    } else {
        State::Online
    };
    DeviceStatus { state }
}

impl DeviceCenterApp {
    pub(super) fn device_status(&self, key: &DeviceKey, device: &DeviceInfo) -> DeviceStatus {
        let controller = self
            .edition_state(key.edition)
            .devices
            .as_ref()
            .map(|list| list.current_device.device_id.as_str());
        resolve(
            key.edition,
            device,
            controller,
            self.viewer_for_device(key)
                .map(|s| s.handle.info().is_some_and(|info| info.playing)),
            self.viewer_for_device(key).is_some_and(|s| s.closing),
            self.power_progress.get(key).is_some_and(|p| p.waiting),
        )
    }
}
