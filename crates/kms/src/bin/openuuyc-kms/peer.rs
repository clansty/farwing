//! 谁能使用 `openuuyc-kms` 辅助程序导出显存画面。
//!
//! 两条放行条件（满足其一即可）：
//! 1. 对端是专用系统用户 `openuuyc`：仅当 `/etc/openuuyc/owner` 已登记属主，**且**
//!    `seat0` 当前正显示着一个本地登录界面会话（`Class=greeter`, `Seat=seat0`,
//!    `Active=true`, `Remote=false`）时放行。
//! 2. 对端是普通桌面用户：该用户在座位上拥有一个正在使用的本地图形会话或 `Display`
//!    会话（与 `openuuyc-vkms` 保持完全一致的边界）。
use anyhow::{Context, Result, bail, ensure};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::OnceLock;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

const OWNER_FILE: &str = "/etc/openuuyc/owner";
const SERVICE_USER: &str = "openuuyc";

/// 内核通过 `SO_PEERCRED` 报告的对端身份，无法伪造。
#[derive(Clone, Copy, Debug)]
pub struct Credentials {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

pub fn credentials(stream: &UnixStream) -> Result<Credentials> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: 长度与结构体一致，`stream` 为有效已连接套接字。
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut credentials).cast(),
            &mut length,
        )
    };
    ensure!(result == 0, "无法读取对端的身份");
    Ok(Credentials {
        pid: credentials.pid,
        uid: credentials.uid,
        gid: credentials.gid,
    })
}

/// 核实对端当下是否有权抓取本机显示画面，返回用于审计日志的会话描述。
pub fn authorize(credentials: &Credentials) -> Result<String> {
    ensure!(
        credentials.pid > 0,
        "对端进程身份无效（pid {}）",
        credentials.pid
    );
    ensure!(credentials.uid != 0, "KMS 辅助程序不接受 root 请求");

    if service_uid().is_some_and(|uid| uid == credentials.uid) {
        return authorize_greeter_service();
    }
    match graphical_session(credentials.uid)? {
        Some(session) => Ok(session),
        None => bail!(
            "用户 {} 没有正在使用中的本地图形会话，不允许读取屏幕",
            credentials.uid
        ),
    }
}

fn service_uid() -> Option<u32> {
    let name = std::ffi::CString::new(SERVICE_USER).ok()?;
    // SAFETY: `getpwnam` 仅在本次调用期间读取静态结构体中的 `pw_uid`。
    // 本函数只在 `openuuyc-kms` 单/低并发授权前读一次，后续可通过 OnceLock 缓存避免竞争。
    static CACHED: OnceLock<Option<u32>> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let entry = unsafe { libc::getpwnam(name.as_ptr()) };
        (!entry.is_null()).then(|| unsafe { (*entry).pw_uid })
    })
}

fn authorize_greeter_service() -> Result<String> {
    let text = std::fs::read_to_string(OWNER_FILE)
        .context("登录界面被控服务尚未安装（缺少 /etc/openuuyc/owner）")?;
    let owner: u32 = text
        .trim()
        .parse()
        .context("登录界面被控服务的属主记录无效")?;
    ensure!(owner != 0, "登录界面被控服务属主不能为 root");

    let connection = bus()?;
    let seat = Proxy::new(
        connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1/seat/seat0",
        "org.freedesktop.login1.Seat",
    )
    .context("systemd-logind 不可用")?;
    let (id, path): (String, OwnedObjectPath) = seat
        .get_property("ActiveSession")
        .context("读取 seat0 活动会话失败")?;
    ensure!(!id.is_empty(), "seat0 当前没有活动会话");

    let session = Proxy::new(
        connection,
        "org.freedesktop.login1",
        path.as_str(),
        "org.freedesktop.login1.Session",
    )
    .context("读取 seat0 活动会话属性失败")?;
    let class: String = session.get_property("Class")?;
    let (seat_name, _): (String, OwnedObjectPath) = session.get_property("Seat")?;
    let active: bool = session.get_property("Active")?;
    let remote: bool = session.get_property("Remote")?;
    ensure!(
        class == "greeter" && seat_name == "seat0" && active && !remote,
        "seat0 当前不在本地登录界面（当前为 {class}），拒绝服务进程抓取屏幕"
    );
    ensure!(
        Path::new(OWNER_FILE).exists(),
        "登录界面被控属主记录已移除"
    );
    Ok(format!("greeter/{id} (owner {owner})"))
}

/// 进程级复用的系统 D-Bus 连接，避免每条连接消耗 D-Bus 配额。
fn bus() -> Result<&'static Connection> {
    static BUS: OnceLock<Connection> = OnceLock::new();
    if let Some(bus) = BUS.get() {
        return Ok(bus);
    }
    let opened = Connection::system().context("连接系统总线失败")?;
    Ok(BUS.get_or_init(|| opened))
}

fn graphical_session(uid: u32) -> Result<Option<String>> {
    let connection = bus()?;
    let manager = Proxy::new(
        connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .context("systemd-logind 不可用")?;
    let sessions: Vec<(String, u32, String, String, OwnedObjectPath)> =
        manager.call("ListSessions", &()).context("列出会话失败")?;
    let display = display_session(connection, &manager, uid);
    for (id, session_uid, _, seat, path) in sessions {
        if session_uid != uid || seat.is_empty() {
            continue;
        }
        let session = Proxy::new(
            connection,
            "org.freedesktop.login1",
            path.as_str(),
            "org.freedesktop.login1.Session",
        )
        .context("读取会话失败")?;
        let active = session
            .get_property::<bool>("Active")
            .context("读取会话 Active 属性失败")?;
        if !active {
            continue;
        }
        if display.as_deref() == Some(path.as_str()) {
            return Ok(Some(id));
        }
        let remote = session
            .get_property::<bool>("Remote")
            .context("读取会话 Remote 属性失败")?;
        let kind = session
            .get_property::<String>("Type")
            .context("读取会话 Type 属性失败")?;
        if !remote && matches!(kind.as_str(), "wayland" | "x11") {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn display_session(connection: &Connection, manager: &Proxy<'_>, uid: u32) -> Option<String> {
    let user: OwnedObjectPath = manager.call("GetUser", &(uid,)).ok()?;
    let user = Proxy::new(
        connection,
        "org.freedesktop.login1",
        user.as_str(),
        "org.freedesktop.login1.User",
    )
    .ok()?;
    let (id, path): (String, OwnedObjectPath) = user.get_property("Display").ok()?;
    (!id.is_empty()).then(|| path.as_str().to_owned())
}
