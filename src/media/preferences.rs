//! Persistent defaults for this user's controller; no account secrets.
use super::ConnectionMediaOptions;
use anyhow::{Context, Result};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static FULLSCREEN_FLOATING_BALL: AtomicBool = AtomicBool::new(false);

pub(crate) fn fullscreen_floating_ball() -> bool {
    FULLSCREEN_FLOATING_BALL.load(Ordering::Acquire)
}

fn path() -> Result<std::path::PathBuf> {
    Ok(crate::platform::paths::require_local_app_data()?
        .join("OpenUUYC")
        .join("media-preferences.json"))
}
pub fn load() -> Result<ConnectionMediaOptions> {
    let options = load_from(&path()?)?;
    FULLSCREEN_FLOATING_BALL.store(options.fullscreen_floating_ball, Ordering::Release);
    Ok(options)
}
/// 解码端零拷贝的进程内开关。图形界面的复选框与偏好文件走 [`set_decoder_zero_copy`]；
/// `OPENUUYC_DECODER_ZEROCOPY` 环境变量优先，用来排查（`0`/`false` 关，`1`/`true` 开）。
/// 解码器那边发现 surface 导不出来时会自己退回 CPU 拷贝，跟这个开关无关。
static DECODER_ZERO_COPY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub(crate) fn decoder_zero_copy() -> bool {
    static OVERRIDE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    match OVERRIDE.get_or_init(|| match std::env::var("OPENUUYC_DECODER_ZEROCOPY").as_deref() {
        Ok("0") | Ok("false") => Some(false),
        Ok("1") | Ok("true") => Some(true),
        _ => None,
    }) {
        Some(forced) => *forced,
        None => DECODER_ZERO_COPY.load(std::sync::atomic::Ordering::Relaxed),
    }
}

/// 图形界面改了偏好之后立刻生效（下一次打开解码器就读到新值）。
/// `pub` 是因为二进制（`main.rs`）在另一个 crate 里，读设置时也要同步一次。
pub fn set_decoder_zero_copy(enabled: bool) {
    DECODER_ZERO_COPY.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub(super) fn load_from(path: &std::path::Path) -> Result<ConnectionMediaOptions> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e.into()),
    };
    serde_json::from_slice(&bytes).context("读取编解码首选设置失败")
}
pub(crate) fn save(options: ConnectionMediaOptions) -> Result<()> {
    save_to(&path()?, options)?;
    FULLSCREEN_FLOATING_BALL.store(options.fullscreen_floating_ball, Ordering::Release);
    Ok(())
}
pub(super) fn save_to(path: &std::path::Path, options: ConnectionMediaOptions) -> Result<()> {
    options.validate()?;
    let parent = path.parent().context("媒体设置目录无效")?;
    std::fs::create_dir_all(parent)?;
    let options = ConnectionMediaOptions {
        audio_only: false,
        window_atlas_only: false,
        muted: false,
        ..options
    };
    let temp = parent.join(format!(".media-preferences-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&serde_json::to_vec_pretty(&options)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.context("保存编解码首选设置失败")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_ball_is_opt_in_and_survives_preference_round_trips() {
        let directory = std::env::temp_dir().join(format!("media-preferences-{}", uuid::Uuid::new_v4()));
        let path = directory.join("preferences.json");
        assert!(!load_from(&path).unwrap().fullscreen_floating_ball);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&path, br#"{"frame_rate":"fps60"}"#).unwrap();
        let mut options = load_from(&path).unwrap();
        assert!(!options.fullscreen_floating_ball);
        assert_eq!(options.frame_rate, crate::media::FrameRateChoice::Fps60);
        for enabled in [true, false] {
            options.fullscreen_floating_ball = enabled;
            save_to(&path, options).unwrap();
            assert_eq!(load_from(&path).unwrap(), options);
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}
