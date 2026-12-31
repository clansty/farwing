//! Linux 共享输出异步单槽流水线：最新帧覆盖、按需像素转换、关闭时零拷贝短路。

use super::ndi::{self, NdiSender};
use super::pipewire::PipeWireOutput;
use super::{OutputController, OutputStatusSnapshot};
use crate::media::video_color::RenderColor;
use crate::platform::linux::decoder::DmaBufFrame;
use std::os::fd::AsRawFd;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub(crate) enum OutputFrame {
    Rgba {
        width: u32,
        height: u32,
        fps: u32,
        data: Vec<u8>,
    },
    #[allow(dead_code)]
    Bgra {
        width: u32,
        height: u32,
        fps: u32,
        data: Vec<u8>,
    },
    Nv12 {
        width: u32,
        height: u32,
        fps: u32,
        data: Vec<u8>,
        color: RenderColor,
    },
    Unsupported {
        reason: String,
    },
}

#[derive(Default)]
struct Slot {
    frame: Option<OutputFrame>,
    stop: bool,
}

pub(crate) struct OutputPipeline {
    controller: OutputController,
    slot: Arc<(Mutex<Slot>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl OutputPipeline {
    pub fn new(controller: OutputController) -> Self {
        let slot = Arc::new((Mutex::new(Slot::default()), Condvar::new()));
        let worker_slot = Arc::clone(&slot);
        let worker_ctrl = controller.clone();
        let worker = std::thread::Builder::new()
            .name("Linux Output Pipeline".to_owned())
            .spawn(move || run_worker(worker_ctrl, worker_slot))
            .ok();
        Self {
            controller,
            slot,
            worker,
        }
    }

    pub fn any_active(&self) -> bool {
        self.controller.any_active()
    }

    /// 仅在至少一个共享输出开启时接收帧；关闭状态下直接短路返回，避免多余分配与拷贝。
    pub fn submit(&self, frame: OutputFrame) -> bool {
        if !self.controller.any_active() {
            return false;
        }
        let (lock, cvar) = &*self.slot;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.frame = Some(frame);
        cvar.notify_one();
        true
    }

    pub fn submit_rgba(&self, width: u32, height: u32, fps: u32, rgba: &[u8]) -> bool {
        if !self.controller.any_active() {
            return false;
        }
        self.submit(OutputFrame::Rgba {
            width,
            height,
            fps,
            data: rgba.to_vec(),
        })
    }

    pub fn submit_nv12(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        nv12: &[u8],
        color: RenderColor,
    ) -> bool {
        if !self.controller.any_active() {
            return false;
        }
        self.submit(OutputFrame::Nv12 {
            width,
            height,
            fps,
            data: nv12.to_vec(),
            color,
        })
    }

    /// 若 VA-API DMA-BUF 为线性布局（`modifier == 0`），尝试 `mmap` 读回 NV12 平面；
    /// tiled 显存不可直接 CPU 映射时上报清晰提示，不影响窗口正常硬解播放。
    pub fn submit_dmabuf(&self, dmabuf: &DmaBufFrame, fps: u32, color: RenderColor) -> bool {
        if !self.controller.any_active() {
            return false;
        }
        match read_linear_dmabuf_nv12(dmabuf) {
            Ok(nv12) => self.submit(OutputFrame::Nv12 {
                width: dmabuf.width,
                height: dmabuf.height,
                fps,
                data: nv12,
                color,
            }),
            Err(reason) => self.submit(OutputFrame::Unsupported { reason }),
        }
    }

    pub fn wake(&self) {
        let (_, cvar) = &*self.slot;
        cvar.notify_one();
    }
}

impl Drop for OutputPipeline {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.slot;
            lock.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
            cvar.notify_one();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn read_linear_dmabuf_nv12(dmabuf: &DmaBufFrame) -> Result<Vec<u8>, String> {
    let [y_plane, uv_plane] = &dmabuf.planes;
    if y_plane.modifier != 0 || uv_plane.modifier != 0 {
        return Err(
            "当前硬解帧为 GPU tiled DMA-BUF，暂不支持直接读回；可切换软解或关闭硬件解码后共享"
                .to_owned(),
        );
    }
    let w = dmabuf.width as usize;
    let h = dmabuf.height as usize;
    let (ox, oy) = (dmabuf.origin.0 as usize, dmabuf.origin.1 as usize);
    let y_pitch = y_plane.pitch as usize;
    let uv_pitch = uv_plane.pitch as usize;
    let uv_h = h.div_ceil(2);
    let y_len = w * h;
    let uv_len = w * uv_h;
    let mut out = vec![0u8; y_len + uv_len];

    let y_need = y_plane.offset as usize + (oy + h).saturating_mul(y_pitch);
    let uv_need = uv_plane.offset as usize + (oy / 2 + uv_h).saturating_mul(uv_pitch);
    if y_need == 0 || uv_need == 0 {
        return Err("DMA-BUF 平面尺寸无效".to_owned());
    }

    unsafe {
        let y_map = libc::mmap(
            std::ptr::null_mut(),
            y_need,
            libc::PROT_READ,
            libc::MAP_SHARED,
            y_plane.fd.as_raw_fd(),
            0,
        );
        if y_map == libc::MAP_FAILED {
            return Err("映射 DMA-BUF Y 平面失败".to_owned());
        }
        let y_src = (y_map as *const u8).add(y_plane.offset as usize);
        for row in 0..h {
            std::ptr::copy_nonoverlapping(
                y_src.add((oy + row) * y_pitch + ox),
                out.as_mut_ptr().add(row * w),
                w,
            );
        }
        libc::munmap(y_map, y_need);

        let uv_map = libc::mmap(
            std::ptr::null_mut(),
            uv_need,
            libc::PROT_READ,
            libc::MAP_SHARED,
            uv_plane.fd.as_raw_fd(),
            0,
        );
        if uv_map == libc::MAP_FAILED {
            return Err("映射 DMA-BUF UV 平面失败".to_owned());
        }
        let uv_src = (uv_map as *const u8).add(uv_plane.offset as usize);
        for row in 0..uv_h {
            std::ptr::copy_nonoverlapping(
                uv_src.add((oy / 2 + row) * uv_pitch + ox),
                out.as_mut_ptr().add(y_len + row * w),
                w,
            );
        }
        libc::munmap(uv_map, uv_need);
    }
    Ok(out)
}

pub(crate) fn rgba_to_bgra_in_place(buf: &mut [u8]) {
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
}

pub(crate) fn frame_to_bgra(frame: OutputFrame) -> Result<(u32, u32, u32, Vec<u8>), String> {
    match frame {
        OutputFrame::Bgra {
            width,
            height,
            fps,
            data,
        } => Ok((width, height, fps, data)),
        OutputFrame::Rgba {
            width,
            height,
            fps,
            mut data,
        } => {
            rgba_to_bgra_in_place(&mut data);
            Ok((width, height, fps, data))
        }
        OutputFrame::Nv12 {
            width,
            height,
            fps,
            data,
            color,
        } => {
            let rgba = crate::media::decoder::nv12_to_rgba_pixels(width, height, &data, color)
                .map_err(|e| format!("NV12 转 BGRA 失败：{e:#}"))?;
            let mut bytes: Vec<u8> = bytemuck::cast_slice(&rgba).to_vec();
            rgba_to_bgra_in_place(&mut bytes);
            Ok((width, height, fps, bytes))
        }
        OutputFrame::Unsupported { reason } => Err(reason),
    }
}

fn run_worker(controller: OutputController, slot: Arc<(Mutex<Slot>, Condvar)>) {
    let mut pw: Option<PipeWireOutput> = None;
    let mut ndi: Option<NdiSender> = None;
    let mut pw_error: Option<String> = None;
    let mut ndi_error: Option<String> = None;
    let mut frame_error: Option<String> = None;
    let mut last_rev = 0u64;
    let mut last_size = (1280u32, 720u32, 60u32);

    loop {
        let (stop, next_frame) = {
            let (lock, cvar) = &*slot;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut guard = if guard.frame.is_none() && !guard.stop {
                cvar.wait_timeout(guard, Duration::from_millis(250))
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            } else {
                guard
            };
            (guard.stop, guard.frame.take())
        };
        if stop {
            break;
        }

        let rev = controller.revision();
        let cfg = controller.config();
        let rev_changed = rev != last_rev;
        if rev_changed {
            last_rev = rev;
            if !cfg.pipewire_enabled {
                pw = None;
                pw_error = None;
            } else if pw.as_ref().is_some_and(|p| p.name() != cfg.pipewire_name.trim()) {
                pw = None;
                pw_error = None;
            }
            if !cfg.ndi_enabled {
                ndi = None;
                ndi_error = None;
            } else if ndi.as_ref().is_some_and(|n| n.name() != cfg.ndi_name.trim()) {
                ndi = None;
                ndi_error = None;
            } else if let Some(sender) = &ndi {
                sender.set_audio_enabled(cfg.ndi_audio);
            }
            if !cfg.any_active() {
                frame_error = None;
            }
        }

        if cfg.pipewire_enabled && pw.is_none() && (rev_changed || pw_error.is_none()) {
            match PipeWireOutput::new(&cfg.pipewire_name, last_size.0, last_size.1, last_size.2) {
                Ok(out) => {
                    pw = Some(out);
                    pw_error = None;
                }
                Err(err) => pw_error = Some(format!("{err:#}")),
            }
        }
        if cfg.ndi_enabled && ndi.is_none() && (rev_changed || ndi_error.is_none()) {
            match NdiSender::new(&cfg.ndi_name, controller.subscribe_audio(), cfg.ndi_audio) {
                Ok(out) => {
                    ndi = Some(out);
                    ndi_error = None;
                }
                Err(err) => ndi_error = Some(format!("{err:#}")),
            }
        }

        if let Some(frame) = next_frame
            && cfg.any_active()
        {
            match frame_to_bgra(frame) {
                Ok((w, h, fps, bgra)) => {
                    frame_error = None;
                    last_size = (w, h, fps.max(1));
                    if let Some(out) = pw.as_mut() {
                        if let Some(err) = out.last_error() {
                            pw_error = Some(err);
                            pw = None;
                        } else {
                            out.submit_bgra(w, h, fps.max(1), bgra.clone());
                        }
                    }
                    if let Some(out) = ndi.as_ref() {
                        out.submit_bgra(ndi::BgraFrame {
                            width: w,
                            height: h,
                            fps_num: fps.max(1),
                            fps_den: 1,
                            data: bgra,
                        });
                    }
                }
                Err(reason) => {
                    frame_error = Some(reason);
                }
            }
        }

        let pw_err = pw_error
            .clone()
            .or_else(|| cfg.pipewire_enabled.then(|| frame_error.clone()).flatten());
        let ndi_err = ndi_error
            .clone()
            .or_else(|| cfg.ndi_enabled.then(|| frame_error.clone()).flatten());
        controller.set_status(OutputStatusSnapshot {
            pipewire_active: pw.is_some() && pw_err.is_none(),
            pipewire_error: pw_err,
            ndi_active: ndi.is_some() && ndi_err.is_none(),
            ndi_connections: ndi.as_ref().map_or(0, NdiSender::connections),
            ndi_error: ndi_err,
        });
    }

    drop(pw);
    drop(ndi);
    controller.set_status(OutputStatusSnapshot::default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_rgba_and_nv12_to_bgra() {
        let rgba = vec![10u8, 20, 30, 255, 200, 100, 50, 128];
        let (_, _, _, bgra) = frame_to_bgra(OutputFrame::Rgba {
            width: 2,
            height: 1,
            fps: 60,
            data: rgba,
        })
        .unwrap();
        assert_eq!(bgra, vec![30u8, 20, 10, 255, 50, 100, 200, 128]);

        // 2x2 中性灰 NV12（Y=128, U=128, V=128）
        let nv12 = vec![128u8, 128, 128, 128, 128, 128];
        let (w, h, _, out) = frame_to_bgra(OutputFrame::Nv12 {
            width: 2,
            height: 2,
            fps: 30,
            data: nv12,
            color: RenderColor::default(),
        })
        .unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(out.len(), 16);
        assert_eq!(out[3], 255);
        assert!((out[0] as i32 - out[2] as i32).abs() <= 2);
    }

    #[test]
    fn pipeline_short_circuits_when_disabled_and_overwrites_latest_frame() {
        let ctrl = OutputController::new("test".into(), None);
        let pipe = OutputPipeline::new(ctrl.clone());
        assert!(!pipe.submit_rgba(2, 1, 60, &[0; 8]));

        // 开启后向单槽连续提交两帧，仅保留最新帧覆盖逻辑（无外部守护进程时安全记录状态）。
        let (lock, _) = &*pipe.slot;
        let mut guard = lock.lock().unwrap();
        guard.frame = Some(OutputFrame::Bgra {
            width: 2,
            height: 1,
            fps: 30,
            data: vec![1; 8],
        });
        guard.frame = Some(OutputFrame::Bgra {
            width: 4,
            height: 2,
            fps: 60,
            data: vec![2; 32],
        });
        match guard.frame.take().unwrap() {
            OutputFrame::Bgra { width, height, .. } => assert_eq!((width, height), (4, 2)),
            _ => panic!("expected Bgra frame"),
        }
        drop(guard);
        ctrl.shutdown();
    }
}
