//! Android 隐私屏 / 黑屏被控：通过 `SurfaceControl.setDisplayPowerMode(OFF)` 关闭物理屏背光，
//! 屏幕依然正常合成投屏与接受触摸注入，退出会话时必定恢复亮屏。
use super::agent;
use anyhow::Result;
use std::sync::Arc;

pub(crate) struct DecodedImage;

#[derive(Clone, Default)]
pub(crate) struct ScreensaverBitmaps {
    pub primary: Option<Arc<DecodedImage>>,
    pub vertical: Option<Arc<DecodedImage>>,
}

pub(crate) struct PrivacyNativeSession;

impl PrivacyNativeSession {
    pub(crate) fn start_overlay(
        _bitmaps: ScreensaverBitmaps,
        _hide_cursor: bool,
        _emergency: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Result<Self> {
        agent::set_screen_power(true)?;
        Ok(Self)
    }

    pub(crate) fn start_hotkey_only(
        _emergency: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Result<Self> {
        Ok(Self)
    }

    pub(crate) fn update_bitmaps(&self, _bitmaps: ScreensaverBitmaps) {}
    pub(crate) fn set_cursor_hidden(&self, _hidden: bool) {}
}

impl Drop for PrivacyNativeSession {
    fn drop(&mut self) {
        let _ = agent::set_screen_power(false);
    }
}

pub(crate) fn check_os_support() -> bool {
    true
}

pub(crate) fn has_ui_access() -> bool {
    true
}

pub(crate) fn is_rdp_session() -> bool {
    false
}

pub(crate) fn advertised_level() -> i32 {
    2
}

pub(crate) fn lock_workstation() {
    let _ = agent::send_key_event(26 /* KEYCODE_POWER */, 0, 0);
    let _ = agent::send_key_event(26, 1, 0);
}

pub(crate) fn decode_screensaver_image(_bytes: &[u8]) -> Result<DecodedImage> {
    anyhow::bail!("Android 隐私屏采用物理关屏模式，不需要屏保图片")
}
