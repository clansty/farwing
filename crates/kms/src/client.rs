//! 主程序这一侧的 KMS 客户端：连上 `openuuyc-kms`，按需导出主平面的 DMA-BUF。
use crate::drm::{ExportOutcome, ExportedFrame};
use crate::protocol::{self, DEFAULT_SOCKET, Reply, Request};
use anyhow::{Result, bail, ensure};
use std::io::ErrorKind;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// 发行版把辅助程序装在这里。
pub const HELPER: &str = "/usr/bin/openuuyc-kms";
/// 系统级套接字。systemd 的 `openuuyc-kms.socket` 直接监听这个路径。
pub const SOCKET: &str = DEFAULT_SOCKET;
/// 套接字单元路径：用于判断本机是否安装了辅助服务包。
pub const HELPER_SOCKET_UNITS: [&str; 2] = [
    "/usr/lib/systemd/system/openuuyc-kms.socket",
    "/lib/systemd/system/openuuyc-kms.socket",
];

const PING_TIMEOUT: Duration = Duration::from_secs(1);
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// 这条连接已经不能用了：辅助程序没在跑、超时把我们断开、或会话切走后拒绝继续服务。
#[derive(Debug)]
pub struct Disconnected(pub String);

impl std::fmt::Display for Disconnected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
impl std::error::Error for Disconnected {}

pub fn socket_path() -> String {
    std::env::var("OPENUUYC_KMS_SOCKET")
        .ok()
        .filter(|path| !path.trim().is_empty())
        .unwrap_or_else(|| SOCKET.to_owned())
}

pub fn installed() -> bool {
    Path::new(HELPER).exists()
        || HELPER_SOCKET_UNITS
            .iter()
            .any(|unit| Path::new(unit).exists())
}

/// 快速探测 KMS 辅助服务是否可达（带短超时，不阻塞桌面启动或 `needs_consent` 判断）。
pub fn ping() -> Result<usize> {
    let path = socket_path();
    let stream = connect_with_timeout(&path, PING_TIMEOUT)?;
    protocol::send_request(&stream, &Request::Ping)?;
    let (reply, _) = protocol::recv_reply(&stream)?;
    match reply {
        Reply::Pong { cards } => Ok(cards),
        Reply::Error { message } => bail!("{message}"),
        other => bail!("KMS 辅助程序返回了意外的应答：{other:?}"),
    }
}

fn connect_with_timeout(path: &str, timeout: Duration) -> Result<UnixStream> {
    let stream = UnixStream::connect(path).map_err(|error| {
        Disconnected(format!(
            "无法连接 KMS 采屏辅助程序（{path}）：{error}；可能需要执行 sudo systemctl enable --now openuuyc-kms.socket"
        ))
    })?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

pub struct Client {
    path: String,
    stream: UnixStream,
}

impl Client {
    pub fn connect() -> Result<Self> {
        Self::connect_to(socket_path())
    }

    pub fn connect_to(path: impl Into<String>) -> Result<Self> {
        let path = path.into();
        let stream = connect_with_timeout(&path, CALL_TIMEOUT)?;
        Ok(Self { path, stream })
    }

    pub fn ping(&mut self) -> Result<usize> {
        match self.call_once(&Request::Ping) {
            Ok((Reply::Pong { cards }, _)) => Ok(cards),
            Ok((Reply::Error { message }, _)) => bail!("{message}"),
            Ok((other, _)) => bail!("KMS 辅助程序返回了意外的应答：{other:?}"),
            Err(error) => Err(error),
        }
    }

    /// 抓取连接器 `connector` 的主平面帧；遇到连接空闲断开时自动重连一次。
    pub fn grab(&mut self, connector: &str, last_fb_id: Option<u32>) -> Result<ExportOutcome> {
        let request = Request::Grab {
            connector: connector.to_owned(),
            last_fb_id,
        };
        let (reply, fds) = match self.call_once(&request) {
            Ok(result) => result,
            Err(error) if error.is::<Disconnected>() => {
                self.stream = connect_with_timeout(&self.path, CALL_TIMEOUT)?;
                self.call_once(&request)?
            }
            Err(error) => return Err(error),
        };
        match reply {
            Reply::Unchanged { fb_id } => Ok(ExportOutcome::Unchanged(fb_id)),
            Reply::Frame {
                fb_id,
                width,
                height,
                format,
                modifier,
                rotation,
                object_sizes,
                planes,
            } => {
                ensure!(
                    fds.len() == object_sizes.len(),
                    "KMS 辅助程序返回的对象数量（{}）与文件描述符数量（{}）不一致",
                    object_sizes.len(),
                    fds.len()
                );
                let objects = fds.into_iter().zip(object_sizes).collect();
                Ok(ExportOutcome::Frame(ExportedFrame {
                    fb_id,
                    width,
                    height,
                    format,
                    modifier,
                    rotation,
                    objects,
                    planes,
                }))
            }
            Reply::Error { message } => bail!("{message}"),
            other => bail!("KMS 辅助程序返回了意外的应答：{other:?}"),
        }
    }

    fn call_once(&mut self, request: &Request) -> Result<(Reply, Vec<std::os::fd::OwnedFd>)> {
        if let Err(error) = protocol::send_request(&self.stream, request) {
            return Err(wrap_disconnect(error));
        }
        protocol::recv_reply(&self.stream).map_err(wrap_disconnect)
    }
}

fn wrap_disconnect(error: anyhow::Error) -> anyhow::Error {
    if let Some(io) = error.downcast_ref::<std::io::Error>()
        && matches!(
            io.kind(),
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionReset
                | ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionAborted
        )
    {
        return Disconnected(format!("KMS 辅助程序连接已断开：{io}")).into();
    }
    let message = format!("{error:#}");
    if message.contains("关闭了连接") {
        return Disconnected(message).into();
    }
    error
}
