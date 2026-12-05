//! 单应用窗口 GPU 图集模式的控制协议定义（仅在 OpenUUYC 双端启用）。
use serde::{Deserialize, Serialize};

pub(crate) const DATA_CHANNEL_LABEL: &str = "OPENUUYC_WINDOW_ATLAS";
/// 使用保留屏幕 ID 与普通物理显示器隔离，避免混入官方屏幕列表。
pub(crate) const ATLAS_SCREEN_ID: i32 = 0x7FFF_0001;
pub(crate) const ATLAS_DEVICE_NAME: &str = "__openuuyc_window_atlas__";
/// 槽位坐标与尺寸按 64px 对齐，防止 4:2:0 色度子采样与编码 CTU 跨窗口串色。
pub(crate) const ATLAS_ALIGN: u32 = 64;
/// 相邻窗口之间保留黑色隔离带，避免边缘滤波采样污染。
pub(crate) const ATLAS_PADDING: u32 = 16;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WindowKind {
    #[default]
    Main = 0,
    Popup = 1,
    Menu = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MouseAction {
    Move,
    Down,
    Up,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct WindowCatalogEntry {
    pub window_id: u64,
    pub pid: u32,
    pub app_name: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    /// 序列化为整数百分比或浮点均可；此处直接用浮点缩放倍率（如 1.0、1.5、2.0）。
    pub dpi_scale_milli: u32,
    pub minimized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_png_b64: Option<String>,
}

impl WindowCatalogEntry {
    pub(crate) fn dpi_scale(&self) -> f32 {
        (self.dpi_scale_milli as f32 / 1000.0).max(0.5)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct AtlasSlot {
    pub window_id: u64,
    pub parent_window_id: u64,
    pub pid: u32,
    pub kind: WindowKind,
    pub app_name: String,
    pub title: String,
    pub atlas_x: u32,
    pub atlas_y: u32,
    pub atlas_w: u32,
    pub atlas_h: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    #[serde(default)]
    pub min_logical_width: u32,
    #[serde(default)]
    pub min_logical_height: u32,
    #[serde(default)]
    pub max_logical_width: u32,
    #[serde(default)]
    pub max_logical_height: u32,
    pub dpi_scale: f32,
    pub rel_x: i32,
    pub rel_y: i32,
    #[serde(default)]
    pub corner_radius: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_png_b64: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct AtlasLayout {
    pub track_index: i32,
    pub generation: u64,
    pub atlas_width: u32,
    pub atlas_height: u32,
    pub slots: Vec<AtlasSlot>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ClientMessage {
    ListWindows,
    AddWindow {
        window_id: u64,
    },
    RemoveWindow {
        window_id: u64,
    },
    FocusWindow {
        window_id: u64,
    },
    ResizeWindow {
        window_id: u64,
        logical_width: u32,
        logical_height: u32,
    },
    Mouse {
        window_id: u64,
        nx: f32,
        ny: f32,
        action: MouseAction,
        button: u8,
    },
    Scroll {
        window_id: u64,
        nx: f32,
        ny: f32,
        delta_x: f32,
        delta_y: f32,
    },
    Key {
        window_id: u64,
        vk: u16,
        down: bool,
    },
    TextCommit {
        window_id: u64,
        text: String,
    },
    CursorLeave {
        window_id: u64,
    },
    RequestKeyframe,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AtlasCursorShape {
    pub window_id: u64,
    pub kind: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hotspot: Option<[u32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub png_b64: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum HostMessage {
    WindowList {
        windows: Vec<WindowCatalogEntry>,
    },
    AtlasLayout(AtlasLayout),
    CursorShape(AtlasCursorShape),
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_and_host_messages_round_trip() {
        let client = ClientMessage::Mouse {
            window_id: 0x1234,
            nx: 0.25,
            ny: 0.75,
            action: MouseAction::Down,
            button: 0,
        };
        let json = serde_json::to_vec(&client).unwrap();
        let decoded: ClientMessage = serde_json::from_slice(&json).unwrap();
        assert_eq!(client, decoded);

        let host = HostMessage::AtlasLayout(AtlasLayout {
            track_index: 4,
            generation: 7,
            atlas_width: 1920,
            atlas_height: 1080,
            slots: vec![AtlasSlot {
                window_id: 42,
                parent_window_id: 0,
                pid: 100,
                kind: WindowKind::Main,
                app_name: "notepad.exe".into(),
                title: "无标题".into(),
                atlas_x: 0,
                atlas_y: 0,
                atlas_w: 800,
                atlas_h: 600,
                logical_width: 800,
                logical_height: 600,
                min_logical_width: 200,
                min_logical_height: 150,
                max_logical_width: 1920,
                max_logical_height: 1080,
                dpi_scale: 1.0,
                rel_x: 0,
                rel_y: 0,
                corner_radius: 8,
                icon_png_b64: None,
            }],
        });
        let json = serde_json::to_vec(&host).unwrap();
        let decoded: HostMessage = serde_json::from_slice(&json).unwrap();
        assert_eq!(host, decoded);

        let leave = ClientMessage::CursorLeave { window_id: 42 };
        let leave_json = serde_json::to_vec(&leave).unwrap();
        assert_eq!(leave, serde_json::from_slice(&leave_json).unwrap());

        let cursor = HostMessage::CursorShape(AtlasCursorShape {
            window_id: 42,
            kind: 32513,
            width: Some(32),
            height: Some(32),
            hotspot: Some([16, 16]),
            png_b64: Some("AAAA".into()),
        });
        let cursor_json = serde_json::to_vec(&cursor).unwrap();
        assert_eq!(cursor, serde_json::from_slice(&cursor_json).unwrap());
    }
}
