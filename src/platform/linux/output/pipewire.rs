//! 运行时动态加载 `libpipewire-0.3.so.0` 并发布 `Video/Source` 虚拟摄像头流。
//!
//! 选择 `dlopen` 而非编译期链接，确保未安装 PipeWire 开发头或无 PipeWire 运行环境的
//! Linux 发行版也能正常启动；若 PipeWire 不可用，仅在开启开关时返回清晰的中文错误。

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::{CString, c_char, c_int, c_void};
use std::sync::{Arc, Mutex, OnceLock};

#[repr(C)]
struct SpaList {
    next: *mut c_void,
    prev: *mut c_void,
}

#[repr(C)]
struct SpaCallbacks {
    funcs: *const c_void,
    data: *mut c_void,
}

#[repr(C)]
struct SpaHook {
    link: SpaList,
    cb: SpaCallbacks,
    removed: Option<unsafe extern "C" fn(*mut SpaHook)>,
    private: *mut c_void,
}

type Callback = Option<unsafe extern "C" fn(*mut c_void)>;

#[repr(C)]
struct StreamEvents {
    version: u32,
    destroy: Callback,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    process: Callback,
    drained: Callback,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Callback,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut SpaData,
}

#[repr(C)]
struct SpaData {
    kind: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

const PW_VERSION_STREAM_EVENTS: u32 = 2;
const PW_DIRECTION_OUTPUT: u32 = 1;
const PW_ID_ANY: u32 = u32::MAX;
const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
const PW_STREAM_FLAG_DRIVER: u32 = 1 << 3;
const PW_STATE_ERROR: c_int = -1;

const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;
const SPA_TYPE_RECTANGLE: u32 = 10;
const SPA_TYPE_FRACTION: u32 = 11;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_OBJECT_FORMAT: u32 = 0x40003;
const SPA_OBJECT_PARAM_BUFFERS: u32 = 0x40004;
const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_PARAM_BUFFERS: u32 = 5;
const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_FORMAT_VIDEO_FORMAT: u32 = 0x20001;
const SPA_FORMAT_VIDEO_SIZE: u32 = 0x20003;
const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;
const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;
const SPA_VIDEO_FORMAT_BGRA: u32 = 12;
const SPA_BUFFERS_DATA_TYPE: u32 = 6;
const SPA_DATA_MEM_PTR: u32 = 1;

struct Api {
    _library: libloading::Library,
    thread_loop_new: unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void,
    thread_loop_get_loop: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    thread_loop_start: unsafe extern "C" fn(*mut c_void) -> c_int,
    thread_loop_stop: unsafe extern "C" fn(*mut c_void),
    thread_loop_destroy: unsafe extern "C" fn(*mut c_void),
    thread_loop_lock: unsafe extern "C" fn(*mut c_void),
    thread_loop_unlock: unsafe extern "C" fn(*mut c_void),
    context_new: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
    context_destroy: unsafe extern "C" fn(*mut c_void),
    context_connect: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
    core_disconnect: unsafe extern "C" fn(*mut c_void) -> c_int,
    properties_new: unsafe extern "C" fn(*const c_char, ...) -> *mut c_void,
    stream_new: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void,
    stream_add_listener:
        unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const StreamEvents, *mut c_void),
    stream_connect:
        unsafe extern "C" fn(*mut c_void, u32, u32, u32, *mut *const c_void, u32) -> c_int,
    stream_update_params: unsafe extern "C" fn(*mut c_void, *mut *const c_void, u32) -> c_int,
    stream_dequeue_buffer: unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer,
    stream_queue_buffer: unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int,
    stream_trigger_process: unsafe extern "C" fn(*mut c_void) -> c_int,
    stream_disconnect: unsafe extern "C" fn(*mut c_void) -> c_int,
    stream_destroy: unsafe extern "C" fn(*mut c_void),
}

unsafe impl Send for Api {}
unsafe impl Sync for Api {}

fn api() -> Result<&'static Api> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| load().map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow!("{e}"))
}

fn load() -> Result<Api> {
    unsafe {
        let library = libloading::Library::new("libpipewire-0.3.so.0")
            .context("未找到 PipeWire（libpipewire-0.3.so.0）")?;
        macro_rules! symbol {
            ($name:literal) => {
                *library
                    .get(concat!($name, "\0").as_bytes())
                    .with_context(|| format!("PipeWire 缺少符号 {}", $name))?
            };
        }
        let init: unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char) = symbol!("pw_init");
        init(std::ptr::null_mut(), std::ptr::null_mut());
        Ok(Api {
            thread_loop_new: symbol!("pw_thread_loop_new"),
            thread_loop_get_loop: symbol!("pw_thread_loop_get_loop"),
            thread_loop_start: symbol!("pw_thread_loop_start"),
            thread_loop_stop: symbol!("pw_thread_loop_stop"),
            thread_loop_destroy: symbol!("pw_thread_loop_destroy"),
            thread_loop_lock: symbol!("pw_thread_loop_lock"),
            thread_loop_unlock: symbol!("pw_thread_loop_unlock"),
            context_new: symbol!("pw_context_new"),
            context_destroy: symbol!("pw_context_destroy"),
            context_connect: symbol!("pw_context_connect"),
            core_disconnect: symbol!("pw_core_disconnect"),
            properties_new: symbol!("pw_properties_new"),
            stream_new: symbol!("pw_stream_new"),
            stream_add_listener: symbol!("pw_stream_add_listener"),
            stream_connect: symbol!("pw_stream_connect"),
            stream_update_params: symbol!("pw_stream_update_params"),
            stream_dequeue_buffer: symbol!("pw_stream_dequeue_buffer"),
            stream_queue_buffer: symbol!("pw_stream_queue_buffer"),
            stream_trigger_process: symbol!("pw_stream_trigger_process"),
            stream_disconnect: symbol!("pw_stream_disconnect"),
            stream_destroy: symbol!("pw_stream_destroy"),
            _library: library,
        })
    }
}

pub(crate) fn runtime_available() -> std::result::Result<(), String> {
    api().map(|_| ()).map_err(|e| format!("{e:#}"))
}

/// 按 `spa_pod_builder` 规则编码 8 字节对齐的 SPA POD。
#[derive(Default)]
struct Pod(Vec<u8>);

impl Pod {
    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_ne_bytes());
    }

    fn pad(&mut self) {
        while !self.0.len().is_multiple_of(8) {
            self.0.push(0);
        }
    }

    fn prop_header(&mut self, key: u32) {
        self.u32(key);
        self.u32(0); // flags
    }

    fn prop_id(&mut self, key: u32, id: u32) {
        self.prop_header(key);
        self.u32(4);
        self.u32(SPA_TYPE_ID);
        self.u32(id);
        self.pad();
    }

    fn prop_int(&mut self, key: u32, value: u32) {
        self.prop_header(key);
        self.u32(4);
        self.u32(SPA_TYPE_INT);
        self.u32(value);
        self.pad();
    }

    fn prop_rect(&mut self, key: u32, width: u32, height: u32) {
        self.prop_header(key);
        self.u32(8);
        self.u32(SPA_TYPE_RECTANGLE);
        self.u32(width);
        self.u32(height);
        self.pad();
    }

    fn prop_fraction(&mut self, key: u32, num: u32, denom: u32) {
        self.prop_header(key);
        self.u32(8);
        self.u32(SPA_TYPE_FRACTION);
        self.u32(num);
        self.u32(denom);
        self.pad();
    }

    fn object(kind: u32, id: u32, body: impl FnOnce(&mut Self)) -> Vec<u8> {
        let mut pod = Self::default();
        pod.u32(0);
        pod.u32(SPA_TYPE_OBJECT);
        pod.u32(kind);
        pod.u32(id);
        body(&mut pod);
        let size = (pod.0.len() - 8) as u32;
        pod.0[..4].copy_from_slice(&size.to_ne_bytes());
        pod.0
    }
}

fn build_video_format_pod(width: u32, height: u32, fps: u32) -> Vec<u8> {
    Pod::object(SPA_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT, |pod| {
        pod.prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
        pod.prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
        pod.prop_id(SPA_FORMAT_VIDEO_FORMAT, SPA_VIDEO_FORMAT_BGRA);
        pod.prop_rect(SPA_FORMAT_VIDEO_SIZE, width, height);
        pod.prop_fraction(SPA_FORMAT_VIDEO_FRAMERATE, fps.max(1), 1);
    })
}

fn build_buffer_param_pod() -> Vec<u8> {
    Pod::object(SPA_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS, |pod| {
        pod.prop_int(SPA_BUFFERS_DATA_TYPE, 1 << SPA_DATA_MEM_PTR);
    })
}

struct FrameSlot {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

struct CallbackState {
    stream: *mut c_void,
    latest: Arc<Mutex<Option<FrameSlot>>>,
    error: Arc<Mutex<Option<String>>>,
}

unsafe extern "C" fn on_state_changed(
    data: *mut c_void,
    _old: c_int,
    state: c_int,
    error: *const c_char,
) {
    if state == PW_STATE_ERROR && !data.is_null() {
        let cb = unsafe { &*(data as *const CallbackState) };
        let msg = if !error.is_null() {
            unsafe { std::ffi::CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned()
        } else {
            "PipeWire 视频源进入错误状态".to_owned()
        };
        *cb.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    let cb = unsafe { &*(data as *const CallbackState) };
    let Ok(api) = api() else {
        return;
    };
    let buf = unsafe { (api.stream_dequeue_buffer)(cb.stream) };
    if buf.is_null() {
        return;
    }
    unsafe {
        let spa_buf = (*buf).buffer;
        if !spa_buf.is_null() && (*spa_buf).n_datas > 0 && !(*spa_buf).datas.is_null() {
            let plane = &mut *(*spa_buf).datas;
            if !plane.data.is_null() && !plane.chunk.is_null() {
                if let Some(frame) = cb.latest.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    let needed = (frame.width as usize)
                        .saturating_mul(frame.height as usize)
                        .saturating_mul(4);
                    let copy_len = needed.min(frame.data.len()).min(plane.maxsize as usize);
                    if copy_len > 0 {
                        std::ptr::copy_nonoverlapping(
                            frame.data.as_ptr(),
                            plane.data as *mut u8,
                            copy_len,
                        );
                        (*plane.chunk).offset = 0;
                        (*plane.chunk).size = copy_len as u32;
                        (*plane.chunk).stride = (frame.width * 4) as i32;
                        (*plane.chunk).flags = 0;
                    }
                }
            }
        }
        let _ = (api.stream_queue_buffer)(cb.stream, buf);
    }
}

pub(crate) struct PipeWireOutput {
    api: &'static Api,
    name: String,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    stream: *mut c_void,
    hook: Box<SpaHook>,
    _events: Box<StreamEvents>,
    cb_state: Box<CallbackState>,
    latest: Arc<Mutex<Option<FrameSlot>>>,
    error: Arc<Mutex<Option<String>>>,
    width: u32,
    height: u32,
    fps: u32,
}

unsafe impl Send for PipeWireOutput {}

impl PipeWireOutput {
    pub fn new(name: &str, width: u32, height: u32, fps: u32) -> Result<Self> {
        let api = api()?;
        let clean_name = if name.trim().is_empty() {
            "OpenUUYC Camera".to_owned()
        } else {
            name.trim().to_owned()
        };
        let w = width.max(2);
        let h = height.max(2);
        let f = fps.clamp(1, 240);

        let loop_name = CString::new("openuuyc-vcam").unwrap();
        let thread_loop = unsafe { (api.thread_loop_new)(loop_name.as_ptr(), std::ptr::null()) };
        if thread_loop.is_null() {
            bail!("创建 PipeWire 事件循环失败");
        }
        let pw_loop = unsafe { (api.thread_loop_get_loop)(thread_loop) };
        let context = unsafe { (api.context_new)(pw_loop, std::ptr::null_mut(), 0) };
        if context.is_null() {
            unsafe { (api.thread_loop_destroy)(thread_loop) };
            bail!("创建 PipeWire 上下文失败");
        }
        let core = unsafe { (api.context_connect)(context, std::ptr::null_mut(), 0) };
        if core.is_null() {
            unsafe {
                (api.context_destroy)(context);
                (api.thread_loop_destroy)(thread_loop);
            }
            bail!("无法连接到 PipeWire 守护进程（请确认 PipeWire 服务已启动）");
        }

        let desc = CString::new(clean_name.as_str()).context("PipeWire 名称包含空字符")?;
        let props = unsafe {
            (api.properties_new)(
                c"media.type".as_ptr(),
                c"Video".as_ptr(),
                c"media.category".as_ptr(),
                c"Source".as_ptr(),
                c"media.role".as_ptr(),
                c"Camera".as_ptr(),
                c"media.class".as_ptr(),
                c"Video/Source".as_ptr(),
                c"node.name".as_ptr(),
                c"openuuyc-vcam".as_ptr(),
                c"node.description".as_ptr(),
                desc.as_ptr(),
                std::ptr::null::<c_char>(),
            )
        };
        let stream = unsafe { (api.stream_new)(core, desc.as_ptr(), props) };
        if stream.is_null() {
            unsafe {
                (api.core_disconnect)(core);
                (api.context_destroy)(context);
                (api.thread_loop_destroy)(thread_loop);
            }
            bail!("创建 PipeWire 视频源流失败");
        }

        let latest = Arc::new(Mutex::new(None));
        let error = Arc::new(Mutex::new(None));
        let cb_state = Box::new(CallbackState {
            stream,
            latest: Arc::clone(&latest),
            error: Arc::clone(&error),
        });
        let events = Box::new(StreamEvents {
            version: PW_VERSION_STREAM_EVENTS,
            destroy: None,
            state_changed: Some(on_state_changed),
            control_info: None,
            io_changed: None,
            param_changed: None,
            add_buffer: None,
            remove_buffer: None,
            process: Some(on_process),
            drained: None,
            command: None,
            trigger_done: None,
        });
        let mut hook = Box::new(SpaHook {
            link: SpaList {
                next: std::ptr::null_mut(),
                prev: std::ptr::null_mut(),
            },
            cb: SpaCallbacks {
                funcs: std::ptr::null(),
                data: std::ptr::null_mut(),
            },
            removed: None,
            private: std::ptr::null_mut(),
        });

        let fmt_pod = build_video_format_pod(w, h, f);
        let buf_pod = build_buffer_param_pod();
        let mut params = [
            fmt_pod.as_ptr().cast::<c_void>(),
            buf_pod.as_ptr().cast::<c_void>(),
        ];

        let rc = unsafe {
            (api.thread_loop_lock)(thread_loop);
            (api.stream_add_listener)(
                stream,
                hook.as_mut(),
                events.as_ref(),
                (&*cb_state) as *const CallbackState as *mut c_void,
            );
            let res = (api.stream_connect)(
                stream,
                PW_DIRECTION_OUTPUT,
                PW_ID_ANY,
                PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_DRIVER,
                params.as_mut_ptr(),
                params.len() as u32,
            );
            (api.thread_loop_unlock)(thread_loop);
            res
        };
        if rc < 0 {
            unsafe {
                (api.stream_destroy)(stream);
                (api.core_disconnect)(core);
                (api.context_destroy)(context);
                (api.thread_loop_destroy)(thread_loop);
            }
            bail!("连接 PipeWire 视频源流失败（错误码 {rc}）");
        }

        if unsafe { (api.thread_loop_start)(thread_loop) } < 0 {
            unsafe {
                (api.stream_disconnect)(stream);
                (api.stream_destroy)(stream);
                (api.core_disconnect)(core);
                (api.context_destroy)(context);
                (api.thread_loop_destroy)(thread_loop);
            }
            bail!("启动 PipeWire 事件循环失败");
        }

        tracing::info!(name = %clean_name, width = w, height = h, fps = f, "PipeWire Video/Source started");
        Ok(Self {
            api,
            name: clean_name,
            thread_loop,
            context,
            core,
            stream,
            hook,
            _events: events,
            cb_state,
            latest,
            error,
            width: w,
            height: h,
            fps: f,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn last_error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn submit_bgra(&mut self, width: u32, height: u32, fps: u32, data: Vec<u8>) {
        let w = width.max(2);
        let h = height.max(2);
        let f = fps.clamp(1, 240);
        if w != self.width || h != self.height {
            let fmt_pod = build_video_format_pod(w, h, f);
            let mut params = [fmt_pod.as_ptr().cast::<c_void>()];
            unsafe {
                (self.api.thread_loop_lock)(self.thread_loop);
                let _ = (self.api.stream_update_params)(
                    self.stream,
                    params.as_mut_ptr(),
                    params.len() as u32,
                );
                (self.api.thread_loop_unlock)(self.thread_loop);
            }
            self.width = w;
            self.height = h;
            self.fps = f;
        }
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(FrameSlot {
            width: w,
            height: h,
            data,
        });
        unsafe {
            (self.api.thread_loop_lock)(self.thread_loop);
            let _ = (self.api.stream_trigger_process)(self.stream);
            (self.api.thread_loop_unlock)(self.thread_loop);
        }
    }
}

impl Drop for PipeWireOutput {
    fn drop(&mut self) {
        unsafe {
            (self.api.thread_loop_stop)(self.thread_loop);
            let _ = (self.api.stream_disconnect)(self.stream);
            (self.api.stream_destroy)(self.stream);
            (self.api.core_disconnect)(self.core);
            (self.api.context_destroy)(self.context);
            (self.api.thread_loop_destroy)(self.thread_loop);
        }
        let _ = (&self.hook, &self.cb_state);
        tracing::info!(name = %self.name, "PipeWire Video/Source stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spa_video_format_pod_is_aligned_and_well_formed() {
        let pod = build_video_format_pod(1920, 1080, 60);
        assert_eq!(pod.len() % 8, 0);
        let declared_size = u32::from_ne_bytes(pod[0..4].try_into().unwrap()) as usize;
        assert_eq!(declared_size + 8, pod.len());
        assert_eq!(
            u32::from_ne_bytes(pod[4..8].try_into().unwrap()),
            SPA_TYPE_OBJECT
        );
        assert_eq!(
            u32::from_ne_bytes(pod[8..12].try_into().unwrap()),
            SPA_OBJECT_FORMAT
        );
        assert_eq!(
            u32::from_ne_bytes(pod[12..16].try_into().unwrap()),
            SPA_PARAM_ENUM_FORMAT
        );

        let buf_pod = build_buffer_param_pod();
        assert_eq!(buf_pod.len() % 8, 0);
        let buf_size = u32::from_ne_bytes(buf_pod[0..4].try_into().unwrap()) as usize;
        assert_eq!(buf_size + 8, buf_pod.len());
    }
}
