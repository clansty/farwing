//! Android 被控端输入引擎：通过 `capture-agent.dex` 原生 `InputManager` 注入
//! 10 点多指触控、鼠标/滚轮、键盘按键与文本输入。
use super::geometry::Geometry;
use super::wire::{Event, KeyOrButton};
use crate::platform::android::agent;
use anyhow::Result;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const META_CTRL: i32 = 0x1000 | 0x2000; // META_CTRL_ON | META_CTRL_LEFT_ON
const META_SHIFT: i32 = 0x01 | 0x40; // META_SHIFT_ON | META_SHIFT_LEFT_ON
const META_ALT: i32 = 0x02 | 0x10; // META_ALT_ON | META_ALT_LEFT_ON

const KEYCODE_BACK: i32 = 4;
const KEYCODE_HOME: i32 = 3;

pub(crate) struct Engine {
    keys: BTreeSet<u16>,
    meta: i32,
    pointer_x: f32,
    pointer_y: f32,
    left_down: bool,
    geometry: Geometry,
    last_heartbeat: Instant,
    mouse_policy: super::config::MousePolicy,
}

impl Engine {
    pub fn new(
        _hardware: bool,
        _policy: super::wire::Policy,
        _origin: u32,
        _privileged: bool,
    ) -> Result<Self> {
        Ok(Self {
            keys: BTreeSet::new(),
            meta: 0,
            pointer_x: 0.5,
            pointer_y: 0.5,
            left_down: false,
            geometry: Geometry::default(),
            last_heartbeat: Instant::now(),
            mouse_policy: super::config::MousePolicy::default(),
        })
    }

    pub fn backend(&self) -> &'static str {
        "Android InputManager"
    }

    pub fn take_sas(&mut self) -> bool {
        false
    }

    pub fn configure(&mut self, configuration: super::config::Configuration) -> Result<()> {
        configuration.validate()
    }

    pub fn set_window_protection(
        &mut self,
        _protection: Option<crate::features::host::assist::WindowProtection>,
    ) {
    }

    pub fn mouse_policy(&self) -> super::config::MousePolicy {
        self.mouse_policy.clone()
    }

    pub fn synchronize(&mut self, geometry: Geometry) -> Result<()> {
        self.geometry = geometry;
        Ok(())
    }

    pub fn release(&mut self) -> Result<()> {
        if self.left_down {
            self.left_down = false;
            let _ = agent::send_touch_frame(3, &[(0, self.pointer_x, self.pointer_y, 0.0)]);
        }
        let held = std::mem::take(&mut self.keys);
        for vk in held {
            if let Some(kc) = vk_to_android(vk) {
                let _ = agent::send_key_event(kc, 1, 0);
            }
        }
        self.meta = 0;
        Ok(())
    }

    pub fn tick(&mut self) -> Result<()> {
        if self.left_down && self.last_heartbeat.elapsed() > Duration::from_secs(5) {
            let _ = self.release();
        }
        Ok(())
    }

    fn apply_button(&mut self, button: u8, down: bool) {
        match button {
            1 => {
                self.left_down = down;
                let act = if down { 1 } else { 3 };
                let p = if down { 1.0 } else { 0.0 };
                let _ = agent::send_touch_frame(act, &[(0, self.pointer_x, self.pointer_y, p)]);
            }
            2 if down => {
                // 右键 -> Android 返回键
                let _ = agent::send_key_event(KEYCODE_BACK, 0, 0);
                let _ = agent::send_key_event(KEYCODE_BACK, 1, 0);
            }
            16 if down => {
                // 中键 -> Android Home 键
                let _ = agent::send_key_event(KEYCODE_HOME, 0, 0);
                let _ = agent::send_key_event(KEYCODE_HOME, 1, 0);
            }
            _ => {}
        }
    }

    fn apply_key(&mut self, key: u16, down: bool) {
        self.update_modifier(key, down);
        if down {
            self.keys.insert(key);
        } else {
            self.keys.remove(&key);
        }
        if let Some(kc) = vk_to_android(key) {
            let _ = agent::send_key_event(kc, u8::from(!down), self.meta);
        }
    }

    pub fn apply(
        &mut self,
        event: Event,
        geometry: Geometry,
        permitted: impl Fn() -> bool,
    ) -> Result<()> {
        if !permitted() {
            return Ok(());
        }
        self.geometry = geometry;
        self.last_heartbeat = Instant::now();
        match event {
            Event::Heartbeat => {}
            Event::Touch { kind, points } => {
                let pts: Vec<(i32, f32, f32, f32)> = points
                    .into_iter()
                    .take(10)
                    .map(|p| {
                        (
                            p.id as i32,
                            p.x.clamp(0.0, 1.0) as f32,
                            p.y.clamp(0.0, 1.0) as f32,
                            p.pressure.clamp(0.0, 1.0) as f32,
                        )
                    })
                    .collect();
                let _ = agent::send_touch_frame(kind, &pts);
            }
            Event::Absolute { x, y, .. } => {
                self.pointer_x = x.clamp(0.0, 1.0) as f32;
                self.pointer_y = y.clamp(0.0, 1.0) as f32;
                if self.left_down {
                    let _ = agent::send_touch_frame(2, &[(0, self.pointer_x, self.pointer_y, 1.0)]);
                }
            }
            Event::Relative { x, y } => {
                let w = self.geometry.screens.first().map_or(1080.0, |s| s.width.max(1) as f32);
                let h = self.geometry.screens.first().map_or(2400.0, |s| s.height.max(1) as f32);
                self.pointer_x = (self.pointer_x + x as f32 / w).clamp(0.0, 1.0);
                self.pointer_y = (self.pointer_y + y as f32 / h).clamp(0.0, 1.0);
                if self.left_down {
                    let _ = agent::send_touch_frame(2, &[(0, self.pointer_x, self.pointer_y, 1.0)]);
                }
            }
            Event::RelativeScaled { x, y, .. } => {
                self.pointer_x = (self.pointer_x + x as f32).clamp(0.0, 1.0);
                self.pointer_y = (self.pointer_y + y as f32).clamp(0.0, 1.0);
                if self.left_down {
                    let _ = agent::send_touch_frame(2, &[(0, self.pointer_x, self.pointer_y, 1.0)]);
                }
            }
            Event::Button { button, down } => self.apply_button(button, down),
            Event::Click { button } => {
                self.apply_button(button, true);
                if permitted() {
                    self.apply_button(button, false);
                }
            }
            Event::Wheel { x, y } => {
                // ACTION_SCROLL = 8
                let vs = (y as f32 / 120.0).clamp(-8.0, 8.0);
                let hs = (x as f32 / 120.0).clamp(-8.0, 8.0);
                let _ = agent::send_mouse_event(8, self.pointer_x, self.pointer_y, 0, vs, hs);
            }
            Event::Text(text) => {
                let _ = agent::send_text_commit(&text);
            }
            Event::Key { key, down, .. } => self.apply_key(key, down),
            Event::Combination { down, keys } => {
                for item in keys {
                    if !permitted() {
                        break;
                    }
                    if let KeyOrButton::Key(k) = item {
                        self.apply_key(k, down);
                    }
                }
            }
            Event::Command(cmd) => match cmd {
                super::wire::Command::Desktop => {
                    let _ = agent::send_key_event(KEYCODE_HOME, 0, 0);
                    let _ = agent::send_key_event(KEYCODE_HOME, 1, 0);
                }
                super::wire::Command::Lock => {
                    let _ = crate::platform::android::system_power::lock_session();
                }
                super::wire::Command::TaskView => {
                    let _ = agent::send_key_event(187 /* KEYCODE_APP_SWITCH */, 0, 0);
                    let _ = agent::send_key_event(187, 1, 0);
                }
                super::wire::Command::TaskManager => {}
            },
        }
        Ok(())
    }

    fn update_modifier(&mut self, vk: u16, down: bool) {
        let bit = match vk {
            0x10 | 0xA0 | 0xA1 => META_SHIFT,
            0x11 | 0xA2 | 0xA3 => META_CTRL,
            0x12 | 0xA4 | 0xA5 => META_ALT,
            _ => return,
        };
        if down {
            self.meta |= bit;
        } else {
            self.meta &= !bit;
        }
    }
}

/// 将 Windows VK 虚拟键码映射为 Android `KeyEvent.KEYCODE_*`。
pub(crate) fn vk_to_android(vk: u16) -> Option<i32> {
    Some(match vk {
        0x08 => 67, // BACKSPACE -> DEL
        0x09 => 61, // TAB
        0x0D => 66, // ENTER
        0x10 | 0xA0 => 59, // SHIFT_LEFT
        0xA1 => 60,        // SHIFT_RIGHT
        0x11 | 0xA2 => 113, // CTRL_LEFT
        0xA3 => 114,        // CTRL_RIGHT
        0x12 | 0xA4 => 57,  // ALT_LEFT
        0xA5 => 58,         // ALT_RIGHT
        0x1B => 4,          // ESC -> BACK
        0x20 => 62,         // SPACE
        0x21 => 92,         // PAGE_UP
        0x22 => 93,         // PAGE_DOWN
        0x23 => 123,        // END -> MOVE_END
        0x24 => 122,        // HOME -> MOVE_HOME
        0x25 => 21,         // LEFT
        0x26 => 19,         // UP
        0x27 => 22,         // RIGHT
        0x28 => 20,         // DOWN
        0x2E => 112,        // DELETE -> FORWARD_DEL
        0x5B | 0x5C => 3,   // WIN -> HOME
        0x30..=0x39 => 7 + i32::from(vk - 0x30),  // 0-9
        0x41..=0x5A => 29 + i32::from(vk - 0x41), // A-Z
        0xBA => 74,         // ;
        0xBB => 70,         // =
        0xBC => 55,         // ,
        0xBD => 69,         // -
        0xBE => 56,         // .
        0xBF => 76,         // /
        0xC0 => 68,         // `
        0xDB => 71,         // [
        0xDC => 73,         // \
        0xDD => 72,         // ]
        0xDE => 75,         // '
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_virtual_keys_to_android_keycodes() {
        assert_eq!(vk_to_android(0x0D), Some(66));
        assert_eq!(vk_to_android(0x1B), Some(4));
        assert_eq!(vk_to_android(0x41), Some(29));
        assert_eq!(vk_to_android(0x30), Some(7));
        assert_eq!(vk_to_android(0x5B), Some(3));
    }
}
