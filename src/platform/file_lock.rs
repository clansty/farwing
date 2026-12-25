//! 跨平台文件锁封装。
//!
//! Rust 标准库在 Android 目标上暂未实现 `File::lock()`（返回 `Unsupported`），
//! 这里在 Android 上直接使用 `libc::flock` 实现，桌面端继续复用标准库方法。

use std::fs::{File, TryLockError};
use std::io;

#[cfg(not(target_os = "android"))]
pub(crate) fn lock_exclusive(file: &File) -> io::Result<()> {
    file.lock()
}

#[cfg(not(target_os = "android"))]
pub(crate) fn lock_shared(file: &File) -> io::Result<()> {
    file.lock_shared()
}

#[cfg(not(target_os = "android"))]
pub(crate) fn try_lock_exclusive(file: &File) -> Result<(), TryLockError> {
    file.try_lock()
}

#[cfg(target_os = "android")]
fn flock_retry(file: &File, operation: libc::c_int) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    loop {
        let rc = unsafe { libc::flock(fd, operation) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(target_os = "android")]
pub(crate) fn lock_exclusive(file: &File) -> io::Result<()> {
    flock_retry(file, libc::LOCK_EX)
}

#[cfg(target_os = "android")]
pub(crate) fn lock_shared(file: &File) -> io::Result<()> {
    flock_retry(file, libc::LOCK_SH)
}

#[cfg(target_os = "android")]
pub(crate) fn try_lock_exclusive(file: &File) -> Result<(), TryLockError> {
    match flock_retry(file, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EWOULDBLOCK) => {
            Err(TryLockError::WouldBlock)
        }
        Err(err) => Err(TryLockError::Error(err)),
    }
}
