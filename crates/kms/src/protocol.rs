//! `OpenUUYC` 与 `openuuyc-kms` 之间的二进制头 + JSON + `SCM_RIGHTS` 协议。
//!
//! 每条消息格式为 `[u32 小端负载长度][JSON 负载字节]`，其中 `Reply::Frame` 会通过
//! 同一次首段 `sendmsg` 的 `SCM_RIGHTS` 控制消息附带 1..=4 个 DMA-BUF 文件描述符。
//! 接收端用 `MSG_CMSG_CLOEXEC` 接收并在错误路径自动释放已收到的文件描述符。
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use crate::drm::PlaneMeta;

/// systemd 的 `openuuyc-kms.socket` 监听这个路径。
pub const DEFAULT_SOCKET: &str = "/run/openuuyc-kms/control.sock";
/// 单条 JSON 负载上限：请求与帧元数据都远小于 16 KiB，防止畸形包耗尽内存。
pub const MAX_PACKET: usize = 16 * 1024;
/// DRM framebuffer 最多 4 个对象句柄。
pub const MAX_FDS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// 探测服务连通性与可用 DRM 卡数量，不导出任何显存句柄。
    Ping,
    /// 请求抓取 `connector` 的主平面扫描输出。若 `fb_id == last_fb_id` 则返回 `Unchanged`。
    Grab {
        connector: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_fb_id: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    Pong {
        cards: usize,
    },
    Unchanged {
        fb_id: u32,
    },
    Frame {
        fb_id: u32,
        width: u32,
        height: u32,
        format: u32,
        modifier: u64,
        rotation: u64,
        object_sizes: Vec<u64>,
        planes: Vec<PlaneMeta>,
    },
    Error {
        message: String,
    },
}

impl Reply {
    pub fn error(error: impl std::fmt::Display) -> Self {
        Self::Error {
            message: format!("{error:#}"),
        }
    }
}

/// 在已连接的 Unix 套接字上发送一条带可选文件描述符的报文。
pub fn send_packet(stream: &UnixStream, payload: &[u8], fds: &[RawFd]) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    if payload.is_empty() || payload.len() > MAX_PACKET || fds.len() > MAX_FDS {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "KMS 报文长度或文件描述符数量超出协议限制",
        ));
    }
    let header = (payload.len() as u32).to_le_bytes();
    let mut packet = Vec::with_capacity(4 + payload.len());
    packet.extend_from_slice(&header);
    packet.extend_from_slice(payload);

    let mut sent = 0usize;
    let mut fds_sent = false;
    while sent < packet.len() {
        let mut iov = libc::iovec {
            iov_base: packet[sent..].as_ptr().cast_mut().cast(),
            iov_len: packet.len() - sent,
        };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;

        #[repr(C)]
        struct CmsgSpace {
            _align: [libc::cmsghdr; 0],
            bytes: [u8; 64],
        }
        let mut cmsg_space = CmsgSpace {
            _align: [],
            bytes: [0; 64],
        };
        if !fds.is_empty() && !fds_sent {
            let fds_bytes = std::mem::size_of_val(fds);
            // SAFETY: 计算所需 cmsg 空间并确认不溢出栈缓冲区。
            let needed = unsafe { libc::CMSG_SPACE(fds_bytes as u32) } as usize;
            if needed > size_of::<CmsgSpace>() {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    "SCM_RIGHTS 控制缓冲区溢出",
                ));
            }
            msg.msg_control = cmsg_space.bytes.as_mut_ptr().cast();
            msg.msg_controllen = needed as _;
            // SAFETY: control 缓冲区已按 cmsghdr 对齐且长度足够。
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes as u32) as _;
                std::ptr::copy_nonoverlapping(
                    fds.as_ptr().cast::<u8>(),
                    libc::CMSG_DATA(cmsg),
                    fds_bytes,
                );
            }
        }
        // SAFETY: `stream` 是有效的已连接 Unix 套接字，`msg` 内全部指针在本次调用内有效。
        let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
        if n < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if n == 0 {
            return Err(std::io::Error::new(
                ErrorKind::WriteZero,
                "Unix 套接字写入返回 0",
            ));
        }
        fds_sent = true;
        sent += n as usize;
    }
    Ok(())
}

/// 接收一条报文及随附的 `SCM_RIGHTS` 文件描述符；返回 `Ok(None)` 表示对端正常关闭（EOF）。
pub fn recv_packet(stream: &UnixStream) -> Result<Option<(Vec<u8>, Vec<OwnedFd>)>> {
    let mut header = [0u8; 4];
    let mut fds = Vec::new();
    let Some(first_read) = recv_exact_with_fds(stream, &mut header, &mut fds)? else {
        return Ok(None);
    };
    if first_read == 0 {
        return Ok(None);
    }
    let length = u32::from_le_bytes(header) as usize;
    ensure!(
        (1..=MAX_PACKET).contains(&length),
        "KMS 报文长度非法：{length}"
    );
    let mut payload = vec![0u8; length];
    if recv_exact_with_fds(stream, &mut payload, &mut fds)?.is_none() {
        bail!("读取 KMS 报文体时对端提前关闭连接");
    }
    Ok(Some((payload, fds)))
}

fn recv_exact_with_fds(
    stream: &UnixStream,
    buf: &mut [u8],
    fds: &mut Vec<OwnedFd>,
) -> std::io::Result<Option<usize>> {
    use std::os::fd::AsRawFd;
    let mut received = 0usize;
    while received < buf.len() {
        let mut iov = libc::iovec {
            iov_base: buf[received..].as_mut_ptr().cast(),
            iov_len: buf.len() - received,
        };
        #[repr(C)]
        struct CmsgSpace {
            _align: [libc::cmsghdr; 0],
            bytes: [u8; 128],
        }
        let mut cmsg_space = CmsgSpace {
            _align: [],
            bytes: [0; 128],
        };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_space.bytes.as_mut_ptr().cast();
        msg.msg_controllen = size_of::<CmsgSpace>() as _;

        // SAFETY: `stream` 为有效 Unix 套接字，`iov` 与 `cmsg_space` 在调用内均有效，
        // 且 `MSG_CMSG_CLOEXEC` 确保收到的所有 fd 带 CLOEXEC。
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        // 先收下本批随消息到达的 fd，哪怕发生异常也由 Vec<OwnedFd> Drop 统一关闭。
        // SAFETY: 内核按 msghdr 协议填写的 cmsghdr 链。
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data_len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    let count = data_len / size_of::<RawFd>();
                    let ptr = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                    for i in 0..count {
                        let fd = ptr.add(i).read_unaligned();
                        if fd >= 0 {
                            fds.push(OwnedFd::from_raw_fd(fd));
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(std::io::Error::other("SCM_RIGHTS 控制消息被内核截断"));
        }
        if n == 0 {
            if received == 0 {
                return Ok(None);
            }
            return Err(std::io::Error::from(ErrorKind::UnexpectedEof));
        }
        received += n as usize;
    }
    Ok(Some(received))
}

pub fn send_request(stream: &UnixStream, request: &Request) -> Result<()> {
    let bytes = serde_json::to_vec(request).context("序列化 KMS 请求失败")?;
    send_packet(stream, &bytes, &[]).context("发送 KMS 请求失败")
}

pub fn send_reply(stream: &UnixStream, reply: &Reply, fds: &[RawFd]) -> Result<()> {
    let bytes = serde_json::to_vec(reply).context("序列化 KMS 应答失败")?;
    send_packet(stream, &bytes, fds).context("发送 KMS 应答失败")
}

pub fn recv_request(stream: &UnixStream) -> Result<Option<Request>> {
    let Some((bytes, _fds)) = recv_packet(stream)? else {
        return Ok(None);
    };
    let request = serde_json::from_slice(&bytes).context("解析 KMS 请求失败")?;
    Ok(Some(request))
}

pub fn recv_reply(stream: &UnixStream) -> Result<(Reply, Vec<OwnedFd>)> {
    let (bytes, fds) = recv_packet(stream)?.context("KMS 辅助程序关闭了连接")?;
    let reply = serde_json::from_slice(&bytes).context("解析 KMS 应答失败")?;
    Ok((reply, fds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;

    fn memfd_with(content: &[u8]) -> OwnedFd {
        use std::os::fd::FromRawFd;
        // SAFETY: memfd_create 与 ftruncate/write 返回有效独占 fd。
        unsafe {
            let fd = libc::memfd_create(c"kms-test".as_ptr(), libc::MFD_CLOEXEC);
            assert!(fd >= 0);
            let mut file = std::fs::File::from_raw_fd(fd);
            file.write_all(content).unwrap();
            file.into()
        }
    }

    #[test]
    fn roundtrips_frame_reply_with_multiple_fds() {
        let (server, client) = UnixStream::pair().unwrap();
        let fd0 = memfd_with(b"plane-zero-bytes");
        let fd1 = memfd_with(b"plane-one-extra");
        let reply = Reply::Frame {
            fb_id: 42,
            width: 1920,
            height: 1080,
            format: 0x3432_5258,
            modifier: 0x0200_0000_0000_0001,
            rotation: 1,
            object_sizes: vec![16, 15],
            planes: vec![
                PlaneMeta {
                    object_index: 0,
                    offset: 0,
                    pitch: 7680,
                },
                PlaneMeta {
                    object_index: 1,
                    offset: 64,
                    pitch: 1024,
                },
            ],
        };
        send_reply(&server, &reply, &[fd0.as_raw_fd(), fd1.as_raw_fd()]).unwrap();
        drop((fd0, fd1, server));

        let (decoded, fds) = recv_reply(&client).unwrap();
        assert_eq!(decoded, reply);
        assert_eq!(fds.len(), 2);

        let mut f0 = std::fs::File::from(fds.into_iter().next().unwrap());
        f0.seek(SeekFrom::Start(0)).unwrap();
        let mut data = Vec::new();
        f0.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"plane-zero-bytes");
    }
}
