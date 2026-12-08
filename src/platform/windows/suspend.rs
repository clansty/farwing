//! Windows 电源挂起/恢复通知注册。
use anyhow::Result;
use std::sync::OnceLock;
use windows::Win32::{
    Foundation::HANDLE,
    System::Power::{DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification},
    UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    },
};

unsafe extern "system" fn notify(
    _: *const std::ffi::c_void,
    event: u32,
    _: *const std::ffi::c_void,
) -> u32 {
    match event {
        PBT_APMSUSPEND => crate::platform::suspend::transition(true),
        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
            crate::platform::suspend::transition(false)
        }
        _ => (),
    }
    0
}

struct Registration {
    _parameters: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
    _handle: usize,
}

// 注册对象与其不可变参数随进程生命周期常驻；回调只访问静态状态。
unsafe impl Send for Registration {}
unsafe impl Sync for Registration {}

pub(crate) fn ensure_registered() -> Result<()> {
    static REGISTRATION: OnceLock<std::result::Result<Registration, String>> = OnceLock::new();
    let registered = REGISTRATION.get_or_init(|| {
        let parameters = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(notify),
            Context: std::ptr::null_mut(),
        });
        let mut handle = std::ptr::null_mut();
        let result = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                HANDLE(
                    (&*parameters as *const DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS)
                        .cast_mut()
                        .cast(),
                ),
                &mut handle,
            )
        };
        result.ok().map_err(|e| e.to_string())?;
        if handle.is_null() {
            return Err("电源通知句柄为空".into());
        }
        Ok(Registration {
            _parameters: parameters,
            _handle: handle as usize,
        })
    });
    if let Err(error) = registered {
        anyhow::bail!("无法接收系统休眠通知：{error}");
    }
    Ok(())
}
