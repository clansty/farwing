//! OpenUUYC 的 DRM/KMS 屏幕采集：一半是无特权主程序用的客户端与只读枚举，
//! 一半是带 `CAP_SYS_ADMIN` 按需启动的辅助程序。
//!
//! Wayland 合成器拿着 DRM master 时，普通进程调用 `DRM_IOCTL_MODE_GETFB2` 拿不到
//! 扫描输出缓冲区的 GEM 句柄，必须由带 `CAP_SYS_ADMIN` 的进程导出 PRIME DMA-BUF
//! 文件描述符，再通过 Unix 套接字的 `SCM_RIGHTS` 交还主程序。
//!
//! 若主程序自身已经拥有 `CAP_SYS_ADMIN`（例如开发调试场景），也可直接调用 [`drm::DirectGrabber`]
//! 进行进程内采集。
pub mod client;
pub mod drm;
pub mod protocol;

pub use client::{Client, Disconnected, HELPER, SOCKET, installed, ping};
pub use drm::{
    ConnectorInfo, DirectGrabber, DrmMode, ExportOutcome, ExportedFrame, NoPermission, PlaneMeta,
    enumerate_outputs, has_cap_sys_admin,
};
