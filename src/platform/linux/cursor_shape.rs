//! Read-only pointer shape sampling through XFixes, independent of desktop
//! pixel capture.
use anyhow::{Context, Result, ensure};
use std::collections::VecDeque;
use std::sync::Mutex;
use x11rb::protocol::xfixes::{ConnectionExt as _, GetCursorImageAndNameReply};
use x11rb::rust_connection::RustConnection;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pointer {
    /// The XFixes cursor serial: changes whenever the shape does.
    pub handle: usize,
    pub showing: bool,
    /// Where the pointer is in the desktop, when this session can say.
    pub position: Option<(i32, i32)>,
}
pub(crate) struct Shape {
    pub width: u32,
    pub height: u32,
    pub hotspot: [u32; 2],
    pub rgba: Vec<u8>,
    pub kind: i32,
}

/// A pointer shape as the host reports it: PNG, base64-encoded.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Image {
    pub width: u32,
    pub height: u32,
    pub hotspot: [u32; 2],
    pub kind: i32,
    pub png: String,
}
/// Where the pointer is and what it looks like, sampled with each frame.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Snapshot {
    pub showing: bool,
    /// `None` when this session has no way to know: see `reported_position`.
    pub position: Option<(i32, i32)>,
    pub image: Option<Image>,
}
/// 缓存光标形状并复用最近 32 个 `cursor_serial`，避免相同光标或往返切换时重复做 PNG/Base64 编码。
/// XFixes 的 `cursor_serial` 在动态光标换帧时本身会递增，无需按 250ms 周期强刷。
const CURSOR_CACHE_CAP: usize = 32;

#[derive(Default)]
pub(crate) struct Sampler {
    handle: usize,
    image: Option<Image>,
    last_shape: Option<(u32, u32, [u32; 2], i32, Vec<u8>)>,
    cache: VecDeque<(usize, Image)>,
}
impl Sampler {
    pub fn sample(&mut self) -> Result<Snapshot> {
        let pointer = pointer()?;
        if pointer.showing {
            let _ = self.sample_with(&pointer, shape);
        }
        Ok(Snapshot {
            showing: pointer.showing,
            position: pointer.position,
            image: if pointer.showing {
                self.image.clone()
            } else {
                None
            },
        })
    }

    fn sample_with(
        &mut self,
        pointer: &Pointer,
        fetch: impl FnOnce(usize) -> Result<Shape>,
    ) -> Result<()> {
        if self.handle == pointer.handle && self.image.is_some() {
            return Ok(());
        }
        if let Some(pos) = self.cache.iter().position(|(h, _)| *h == pointer.handle) {
            let entry = self.cache.remove(pos).expect("cache position exists");
            self.image = Some(entry.1.clone());
            self.handle = pointer.handle;
            self.cache.push_back(entry);
            return Ok(());
        }
        // 形状这一次读不到，不能把整次采样判成失败：调用方把失败当成「没有光标」，
        // 于是「形状没读到」会变成一次「光标不见了」，下一帧它又出现了——主控那边的
        // smart mouse 就照着这个来回切换把本地光标往采样位置挪。上一次的形状留着用。
        let shape = match fetch(pointer.handle) {
            Ok(shape) => shape,
            Err(error) => {
                tracing::debug!(%error, "读取光标形状失败");
                return Err(error);
            }
        };
        let unchanged = self.image.is_some()
            && self.last_shape.as_ref().is_some_and(|prev| {
                prev.0 == shape.width
                    && prev.1 == shape.height
                    && prev.2 == shape.hotspot
                    && prev.3 == shape.kind
                    && prev.4 == shape.rgba
            });
        let image = if unchanged {
            self.image.clone().expect("checked above")
        } else {
            let image = encode_shape(&shape)?;
            self.last_shape = Some((
                shape.width,
                shape.height,
                shape.hotspot,
                shape.kind,
                shape.rgba,
            ));
            self.image = Some(image.clone());
            image
        };
        self.handle = pointer.handle;
        self.insert_cache(pointer.handle, image);
        Ok(())
    }

    fn insert_cache(&mut self, handle: usize, image: Image) {
        if self.cache.len() >= CURSOR_CACHE_CAP {
            self.cache.pop_front();
        }
        self.cache.push_back((handle, image));
    }
}

fn encode_shape(shape: &Shape) -> Result<Image> {
    use base64::Engine as _;
    use image::ImageEncoder as _;
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png).write_image(
        &shape.rgba,
        shape.width,
        shape.height,
        image::ExtendedColorType::Rgba8,
    )?;
    ensure!(png.len() <= 4 * 1024 * 1024, "光标图片过大");
    Ok(Image {
        width: shape.width,
        height: shape.height,
        hotspot: shape.hotspot,
        kind: shape.kind,
        png: base64::engine::general_purpose::STANDARD.encode(png),
    })
}

struct Connection {
    connection: RustConnection,
    last: Option<GetCursorImageAndNameReply>,
}
/// One connection for the session's pointer polling; reopened after an error.
static SAMPLER: Mutex<Option<Connection>> = Mutex::new(None);

fn sample<T>(read: impl FnOnce(&GetCursorImageAndNameReply) -> T) -> Result<T> {
    let mut sampler = SAMPLER.lock().unwrap_or_else(|e| e.into_inner());
    if sampler.is_none() {
        let (connection, _) = x11rb::connect(None).context("连接 X11 显示失败")?;
        connection
            .xfixes_query_version(4, 0)?
            .reply()
            .context("X 服务器不支持 XFixes")?;
        *sampler = Some(Connection {
            connection,
            last: None,
        });
    }
    let active = sampler.as_mut().unwrap();
    let reply = active
        .connection
        .xfixes_get_cursor_image_and_name()
        .map_err(anyhow::Error::from)
        .and_then(|cookie| cookie.reply().map_err(anyhow::Error::from));
    match reply {
        Ok(reply) => {
            let result = read(&reply);
            active.last = Some(reply);
            Ok(result)
        }
        Err(error) => {
            *sampler = None;
            Err(error.context("读取光标失败"))
        }
    }
}

pub(crate) fn pointer() -> Result<Pointer> {
    sample(|reply| Pointer {
        handle: reply.cursor_serial as usize,
        // XFixes reports a hidden pointer as an empty image.
        showing: reply.width > 0
            && reply.height > 0
            && reply.cursor_image.iter().any(|pixel| pixel >> 24 != 0),
        position: reported_position(reply),
    })
}

/// 指针在桌面上的位置，只有这台机器的 X 服务器**就是**桌面时才敢报。
///
/// Xorg 会话里两者是一回事。Wayland 会话里不是：XWayland 只有指针落在自己的窗口上
/// 才更新这份坐标，报出来的也是那个窗口自己的坐标系（niri 不告诉 X 窗口它在屏幕
/// 上的位置）。实机验证过：用合成器的绝对指针把光标挪到六处相距上千像素的地方，
/// 读回来的一直是同一个值。所以 Wayland 会话上位置是**不知道**——报一个错的比不报
/// 更糟，主控拿到它会照着把本地光标挪过去，正好落在窗口左上角那个偏移上。
fn reported_position(reply: &GetCursorImageAndNameReply) -> Option<(i32, i32)> {
    (!crate::platform::capture::wayland_session())
        .then(|| (i32::from(reply.x), i32::from(reply.y)))
}

pub(crate) fn shape(handle: usize) -> Result<Shape> {
    let cached = {
        let sampler = SAMPLER.lock().unwrap_or_else(|e| e.into_inner());
        sampler
            .as_ref()
            .and_then(|s| s.last.as_ref())
            .filter(|last| last.cursor_serial as usize == handle)
            .map(convert)
    };
    match cached {
        Some(shape) => shape,
        None => sample(convert)?,
    }
}

fn convert(reply: &GetCursorImageAndNameReply) -> Result<Shape> {
    let (width, height) = (u32::from(reply.width), u32::from(reply.height));
    ensure!(width > 0 && height > 0, "光标不可见");
    ensure!(
        reply.cursor_image.len() >= (width * height) as usize,
        "光标图像不完整"
    );
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for &argb in &reply.cursor_image[..(width * height) as usize] {
        // XFixes hands out premultiplied ARGB; PNG wants straight alpha.
        let alpha = argb >> 24;
        let straight = |shift: u32| {
            let channel = (argb >> shift) & 0xff;
            if alpha == 0 {
                0
            } else {
                ((channel * 255 + alpha / 2) / alpha).min(255) as u8
            }
        };
        rgba.extend_from_slice(&[straight(16), straight(8), straight(0), alpha as u8]);
    }
    Ok(Shape {
        width,
        height,
        hotspot: [u32::from(reply.xhot), u32::from(reply.yhot)],
        rgba,
        kind: system_kind(&String::from_utf8_lossy(&reply.name)),
    })
}

/// The Windows system cursor a themed X cursor stands for, by its name in the
/// cursor theme (both the X11 core and the CSS names are in use), so the
/// controller can show its own native pointer for common shapes.
fn system_kind(name: &str) -> i32 {
    match name {
        "left_ptr" | "default" | "arrow" | "top_left_arrow" => 32512,
        "xterm" | "text" | "ibeam" => 32513,
        "watch" | "wait" => 32514,
        "crosshair" | "cross" | "tcross" => 32515,
        "sb_up_arrow" | "up-arrow" => 32516,
        "top_left_corner"
        | "bottom_right_corner"
        | "nwse-resize"
        | "nw-resize"
        | "se-resize"
        | "size_fdiag" => 32642,
        "top_right_corner" | "bottom_left_corner" | "nesw-resize" | "ne-resize" | "sw-resize"
        | "size_bdiag" => 32643,
        "sb_h_double_arrow" | "ew-resize" | "col-resize" | "left_side" | "right_side"
        | "e-resize" | "w-resize" | "size_hor" => 32644,
        "sb_v_double_arrow" | "ns-resize" | "row-resize" | "top_side" | "bottom_side"
        | "n-resize" | "s-resize" | "size_ver" => 32645,
        "fleur" | "move" | "all-scroll" | "size_all" => 32646,
        "not-allowed" | "crossed_circle" | "no-drop" | "forbidden" => 32648,
        "hand1" | "hand2" | "pointer" | "pointing_hand" => 32649,
        "left_ptr_watch" | "progress" => 32650,
        "question_arrow" | "help" | "whats_this" => 32651,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn solid_shape(pixel: [u8; 4], kind: i32) -> Shape {
        Shape {
            width: 2,
            height: 2,
            hotspot: [0, 0],
            rgba: pixel.repeat(4),
            kind,
        }
    }

    #[test]
    fn sampler_reuses_same_serial_caches_history_and_deduplicates_identical_pixels() {
        let mut sampler = Sampler::default();
        let fetches = Cell::new(0usize);
        let p = |handle| Pointer {
            handle,
            showing: true,
            position: None,
        };

        sampler
            .sample_with(&p(10), |_| {
                fetches.set(fetches.get() + 1);
                Ok(solid_shape([255, 0, 0, 255], 32512))
            })
            .unwrap();
        let img1 = sampler.image.clone().unwrap();
        assert_eq!(fetches.get(), 1);

        // 相同 serial 绝不重复抓取或重编码。
        sampler
            .sample_with(&p(10), |_| {
                fetches.set(fetches.get() + 1);
                Ok(solid_shape([0, 255, 0, 255], 32512))
            })
            .unwrap();
        assert_eq!(fetches.get(), 1);
        assert_eq!(sampler.image.as_ref(), Some(&img1));

        // 新 serial 抓取不同像素，切换到 20 再切回 10 应命中缓存。
        sampler
            .sample_with(&p(20), |_| {
                fetches.set(fetches.get() + 1);
                Ok(solid_shape([0, 0, 255, 255], 32513))
            })
            .unwrap();
        assert_eq!(fetches.get(), 2);
        sampler
            .sample_with(&p(10), |_| {
                fetches.set(fetches.get() + 1);
                Err(anyhow::anyhow!("should hit cache"))
            })
            .unwrap();
        assert_eq!(fetches.get(), 2);
        assert_eq!(sampler.image.as_ref(), Some(&img1));

        // 新 serial 但像素与当前完全一致时，直接复用已有 PNG。
        sampler
            .sample_with(&p(30), |_| {
                fetches.set(fetches.get() + 1);
                Ok(solid_shape([255, 0, 0, 255], 32512))
            })
            .unwrap();
        assert_eq!(fetches.get(), 3);
        assert_eq!(sampler.image.as_ref(), Some(&img1));

        // 填满缓存后最旧项应被淘汰，维持容量上限。
        for serial in 100..(100 + CURSOR_CACHE_CAP + 5) {
            sampler
                .sample_with(&p(serial), |_| Ok(solid_shape([serial as u8, 0, 0, 255], 0)))
                .unwrap();
        }
        assert_eq!(sampler.cache.len(), CURSOR_CACHE_CAP);
        assert!(!sampler.cache.iter().any(|(h, _)| *h == 20));
    }
}
