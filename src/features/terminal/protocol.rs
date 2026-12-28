//! 官方 4.51 远程终端线协议（`BINARY_DATA_CHANNEL`）。
//!
//! 同一条 `BINARY_DATA_CHANNEL` 上共存多种互不冲突的封装（与 `OUDIAG01` 远端诊断并行）：
//! 1. `TERM` v1 二进制帧（`magic = b"TERM"`、`version = 1`、16 字节定长头 + 载荷）。
//! 2. `gv_pb::Message` protobuf 封装（携带 `CheckEnv`、`RenameSession`、`TerminalSessionChanged`）。
//! 3. `OUTERM01` OpenUUYC 原生扩展消息（仅在双方协商 `openuuyc_terminal = 1` 时发送）。

use anyhow::{Context, Result, bail, ensure};
use prost::Message;
use serde::{Deserialize, Serialize};

/// `TERM` 帧魔数。
pub(crate) const MAGIC: &[u8; 4] = b"TERM";
/// `OUTERM01` 原生扩展帧魔数。
pub(crate) const NATIVE_MAGIC: &[u8; 8] = b"OUTERM01";
/// `TERM` 帧固定头长度。
pub(crate) const HEADER: usize = 16;
/// `TERM` 协议版本。
pub(crate) const VERSION: u8 = 1;
/// 单帧载荷上限（1 MiB）。
pub(crate) const MAX_FRAME_PAYLOAD: usize = 0x10_0000;
/// 低于 libwebrtc / 官方 4.51 SCTP 单消息 256 KiB 上限的分片大小。
pub(crate) const SCTP_CHUNK_MAX: usize = 240 * 1024;
pub(crate) const DEFAULT_COLS: u16 = 120;
pub(crate) const DEFAULT_ROWS: u16 = 40;
pub(crate) const MAX_NAME_CHARS: usize = 64;
pub(crate) const MAX_SESSIONS: usize = 16;
pub(crate) const OPTION_CLI_MUX: &str = "cli_mux";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum FrameType {
    Open = 1,
    Stdin = 2,
    Resize = 3,
    Close = 4,
    Stdout = 5,
    Exit = 6,
    Signal = 7,
    Error = 8,
    ListSessionsReq = 9,
    ListSessionsResp = 10,
    KillSessionReq = 11,
    KillSessionResp = 12,
    OpenResp = 13,
    UnlockReq = 14,
    UnlockResp = 15,
    Detach = 16,
}

impl FrameType {
    pub(crate) fn from_wire(byte: u8) -> Option<Self> {
        Some(match byte {
            1 => Self::Open,
            2 => Self::Stdin,
            3 => Self::Resize,
            4 => Self::Close,
            5 => Self::Stdout,
            6 => Self::Exit,
            7 => Self::Signal,
            8 => Self::Error,
            9 => Self::ListSessionsReq,
            10 => Self::ListSessionsResp,
            11 => Self::KillSessionReq,
            12 => Self::KillSessionResp,
            13 => Self::OpenResp,
            14 => Self::UnlockReq,
            15 => Self::UnlockResp,
            16 => Self::Detach,
            _ => return None,
        })
    }

    pub(crate) fn from_byte(value: u8) -> Result<Self> {
        Self::from_wire(value).with_context(|| format!("未知终端帧类型: {value}"))
    }

    pub(crate) fn wire(self) -> u8 {
        self as u8
    }
}

/// 一帧完整的 `TERM` 数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) kind: FrameType,
    pub(crate) flags: u16,
    pub(crate) session: u32,
    pub(crate) payload: Vec<u8>,
}

impl Frame {
    pub(crate) fn new(kind: FrameType, session: u32, payload: Vec<u8>) -> Self {
        Self {
            kind,
            flags: 0,
            session,
            payload,
        }
    }

    pub(crate) fn json<T: Serialize>(kind: FrameType, session: u32, body: &T) -> Result<Self> {
        Ok(Self::new(
            kind,
            session,
            serde_json::to_vec(body).context("序列化终端帧 JSON 载荷失败")?,
        ))
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() >= HEADER, "终端帧长度不足");
        ensure!(&bytes[0..4] == MAGIC, "无效终端帧魔数");
        ensure!(bytes[4] == VERSION, "不支持的终端帧版本: {}", bytes[4]);
        let kind = FrameType::from_byte(bytes[5])?;
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        let session = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let payload_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
        ensure!(
            payload_len <= MAX_FRAME_PAYLOAD,
            "终端帧载荷超限: {payload_len}"
        );
        ensure!(
            bytes.len() == HEADER + payload_len,
            "终端帧长度不匹配: 实际 {}，预期 {}",
            bytes.len(),
            HEADER + payload_len
        );
        Ok(Self {
            kind,
            flags,
            session,
            payload: bytes[HEADER..].to_vec(),
        })
    }

    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        Self::decode(bytes).ok()
    }

    pub(crate) fn encode_self(&self) -> Result<Vec<u8>> {
        ensure!(
            self.payload.len() <= MAX_FRAME_PAYLOAD,
            "终端帧载荷超过上限 ({} > {})",
            self.payload.len(),
            MAX_FRAME_PAYLOAD
        );
        let mut out = Vec::with_capacity(HEADER + self.payload.len());
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.push(self.kind.wire());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.session.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    pub(crate) fn encode(kind: FrameType, session: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + payload.len());
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.push(kind.wire());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&session.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }
}

pub(crate) fn is_terminal_frame(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && &bytes[0..4] == MAGIC
}

pub(crate) fn is_native_frame(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[0..8] == NATIVE_MAGIC
}

// --- OpenUUYC <-> OpenUUYC 原生扩展消息（绝不发给官方对端） ---

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ShellOption {
    /// 传入 `OpenPayload.shell` 的标识（如 `"powershell"`、`"pwsh"`、`"cmd"`、`"git-bash"`、`"wsl:Ubuntu"`、`"zsh"`）。
    pub(crate) id: String,
    /// 面向界面显示的友好名称。
    pub(crate) label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NativeSessionMeta {
    pub(crate) session_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) shell_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) exit_code: Option<i32>,
    #[serde(default)]
    pub(crate) elevated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum NativeMessage {
    Hello {
        version: u32,
        #[serde(default)]
        shells: Vec<ShellOption>,
        #[serde(default)]
        elevation_allowed: bool,
        #[serde(default)]
        elevation_available: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elevation_reason: Option<String>,
    },
    SessionsMeta {
        #[serde(default)]
        items: Vec<NativeSessionMeta>,
    },
}

impl NativeMessage {
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let mut out = NATIVE_MAGIC.to_vec();
        let body = serde_json::to_vec(self).context("序列化 OpenUUYC 终端扩展消息失败")?;
        ensure!(body.len() <= 256 * 1024, "OpenUUYC 终端扩展消息过大");
        out.extend_from_slice(&body);
        Ok(out)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(is_native_frame(bytes), "无效 OpenUUYC 终端扩展魔数");
        ensure!(bytes.len() <= 256 * 1024 + 8, "OpenUUYC 终端扩展消息过大");
        serde_json::from_slice(&bytes[8..]).context("解析 OpenUUYC 终端扩展消息失败")
    }
}

// --- `TERM` 帧 JSON 载荷 ---

/// 兼容不同版本官方客户端在 `option` 字段上的格式变化，避免解析失败导致丢参数或误拒绝。
fn deserialize_lossy_option<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s,
        Some(other) => other.to_string(),
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct OpenPayload {
    #[serde(default)]
    pub(crate) cols: u32,
    #[serde(default)]
    pub(crate) rows: u32,
    #[serde(default, deserialize_with = "deserialize_lossy_option")]
    pub(crate) option: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) elevated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ResizePayload {
    #[serde(default)]
    pub(crate) cols: u32,
    #[serde(default)]
    pub(crate) rows: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SignalPayload {
    pub(crate) sig: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ExitPayload {
    #[serde(default)]
    pub(crate) exit_code: i32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct CodeMessagePayload {
    #[serde(default)]
    pub(crate) code: i32,
    #[serde(default)]
    pub(crate) message: String,
    #[serde(default, alias = "sessionId")]
    pub(crate) session_id: Option<u32>,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) shell: Option<String>,
}

impl CodeMessagePayload {
    pub(crate) fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            session_id: None,
            name: None,
            shell: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct KillSessionPayload {
    pub(crate) session_id: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct UnlockPayload {
    pub(crate) password: String,
}

/// 被控端 `listSessionsResp` 里的一项。
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct SessionInfo {
    #[serde(default, alias = "sessionId")]
    pub(crate) session_id: u32,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) shell: String,
    #[serde(default, alias = "lastActiveMs")]
    pub(crate) last_active_ms: i64,
    #[serde(default, alias = "createdAtMs")]
    pub(crate) created_at_ms: i64,
}

impl SessionInfo {
    pub(crate) fn is_running(&self) -> bool {
        self.state.eq_ignore_ascii_case("running")
    }

    pub(crate) fn state_label(&self) -> &'static str {
        match self.state.as_str() {
            "running" => "运行中",
            "detached" => "已分离",
            "exited" => "已退出",
            _ => "未知",
        }
    }
}

// --- `BINARY_DATA_CHANNEL` 上的 Protobuf 消息（`gv_pb::Message` 终端子集） ---

#[derive(Clone, PartialEq, prost::Message)]
struct PbRequestHeader {
    #[prost(int64, tag = "1")]
    request_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbResponseHeader {
    #[prost(int64, tag = "1")]
    request_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbCheckEnvReq {}

#[derive(Clone, PartialEq, prost::Message)]
struct PbCheckEnvResp {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbRenameSessionReq {
    #[prost(uint32, tag = "1")]
    session_id: u32,
    #[prost(string, tag = "2")]
    name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbRenameSessionResp {
    #[prost(uint32, tag = "1")]
    session_id: u32,
    #[prost(int32, tag = "2")]
    code: i32,
    #[prost(string, tag = "3")]
    message: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbTerminalSessionChanged {}

#[derive(Clone, PartialEq, prost::Message)]
struct PbTerminalRpcRequest {
    #[prost(message, optional, tag = "1")]
    request_header: Option<PbRequestHeader>,
    #[prost(oneof = "PbTerminalRpcRequestWhich", tags = "28, 29")]
    which: Option<PbTerminalRpcRequestWhich>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum PbTerminalRpcRequestWhich {
    #[prost(message, tag = "28")]
    CheckEnv(PbCheckEnvReq),
    #[prost(message, tag = "29")]
    RenameSession(PbRenameSessionReq),
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbTerminalRpcResponse {
    #[prost(message, optional, tag = "1")]
    response_header: Option<PbResponseHeader>,
    // rpc_main.proto 中分配为 24 和 26（25 未使用）。
    #[prost(oneof = "PbTerminalRpcResponseWhich", tags = "24, 26")]
    which: Option<PbTerminalRpcResponseWhich>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum PbTerminalRpcResponseWhich {
    #[prost(message, tag = "24")]
    CheckEnv(PbCheckEnvResp),
    #[prost(message, tag = "26")]
    RenameSession(PbRenameSessionResp),
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbTerminalMessage {
    #[prost(int64, tag = "1")]
    seq: i64,
    #[prost(int64, tag = "2")]
    timestamp: i64,
    #[prost(oneof = "PbTerminalMessageWhich", tags = "21, 22, 28")]
    which: Option<PbTerminalMessageWhich>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum PbTerminalMessageWhich {
    #[prost(message, tag = "21")]
    RpcRequest(PbTerminalRpcRequest),
    #[prost(message, tag = "22")]
    RpcResponse(PbTerminalRpcResponse),
    #[prost(message, tag = "28")]
    TerminalSessionChanged(PbTerminalSessionChanged),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TerminalPb {
    CheckEnvReq {
        request_id: i64,
    },
    CheckEnvResp {
        request_id: i64,
        code: i32,
        message: String,
    },
    RenameSessionReq {
        request_id: i64,
        session_id: u32,
        name: String,
    },
    RenameSessionResp {
        request_id: i64,
        session_id: u32,
        code: i32,
        message: String,
    },
    SessionChanged,
}

impl TerminalPb {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let which = match self {
            Self::CheckEnvReq { request_id } => {
                PbTerminalMessageWhich::RpcRequest(PbTerminalRpcRequest {
                    request_header: Some(PbRequestHeader {
                        request_id: *request_id,
                    }),
                    which: Some(PbTerminalRpcRequestWhich::CheckEnv(PbCheckEnvReq {})),
                })
            }
            Self::CheckEnvResp {
                request_id,
                code,
                message,
            } => PbTerminalMessageWhich::RpcResponse(PbTerminalRpcResponse {
                response_header: Some(PbResponseHeader {
                    request_id: *request_id,
                }),
                which: Some(PbTerminalRpcResponseWhich::CheckEnv(PbCheckEnvResp {
                    code: *code,
                    message: message.clone(),
                })),
            }),
            Self::RenameSessionReq {
                request_id,
                session_id,
                name,
            } => PbTerminalMessageWhich::RpcRequest(PbTerminalRpcRequest {
                request_header: Some(PbRequestHeader {
                    request_id: *request_id,
                }),
                which: Some(PbTerminalRpcRequestWhich::RenameSession(
                    PbRenameSessionReq {
                        session_id: *session_id,
                        name: name.clone(),
                    },
                )),
            }),
            Self::RenameSessionResp {
                request_id,
                session_id,
                code,
                message,
            } => PbTerminalMessageWhich::RpcResponse(PbTerminalRpcResponse {
                response_header: Some(PbResponseHeader {
                    request_id: *request_id,
                }),
                which: Some(PbTerminalRpcResponseWhich::RenameSession(
                    PbRenameSessionResp {
                        session_id: *session_id,
                        code: *code,
                        message: message.clone(),
                    },
                )),
            }),
            Self::SessionChanged => {
                PbTerminalMessageWhich::TerminalSessionChanged(PbTerminalSessionChanged {})
            }
        };
        PbTerminalMessage {
            seq: 0,
            timestamp: now_ms,
            which: Some(which),
        }
        .encode_to_vec()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let envelope = PbTerminalMessage::decode(bytes).context("解析终端 PB 消息失败")?;
        match envelope.which {
            Some(PbTerminalMessageWhich::RpcRequest(req)) => {
                let request_id = req.request_header.map_or(0, |h| h.request_id);
                match req.which {
                    Some(PbTerminalRpcRequestWhich::CheckEnv(_)) => {
                        Ok(Self::CheckEnvReq { request_id })
                    }
                    Some(PbTerminalRpcRequestWhich::RenameSession(r)) => {
                        Ok(Self::RenameSessionReq {
                            request_id,
                            session_id: r.session_id,
                            name: r.name,
                        })
                    }
                    None => bail!("未知终端 RpcRequest 类型"),
                }
            }
            Some(PbTerminalMessageWhich::RpcResponse(resp)) => {
                let request_id = resp.response_header.map_or(0, |h| h.request_id);
                match resp.which {
                    Some(PbTerminalRpcResponseWhich::CheckEnv(r)) => Ok(Self::CheckEnvResp {
                        request_id,
                        code: r.code,
                        message: r.message,
                    }),
                    Some(PbTerminalRpcResponseWhich::RenameSession(r)) => {
                        Ok(Self::RenameSessionResp {
                            request_id,
                            session_id: r.session_id,
                            code: r.code,
                            message: r.message,
                        })
                    }
                    None => bail!("未知终端 RpcResponse 类型"),
                }
            }
            Some(PbTerminalMessageWhich::TerminalSessionChanged(_)) => Ok(Self::SessionChanged),
            None => bail!("无效终端 PB 消息封装"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Packet {
    Frame(Frame),
    Pb(TerminalPb),
    Native(NativeMessage),
}

impl Packet {
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        if is_terminal_frame(bytes) {
            Ok(Self::Frame(Frame::decode(bytes)?))
        } else if is_native_frame(bytes) {
            Ok(Self::Native(NativeMessage::decode(bytes)?))
        } else {
            Ok(Self::Pb(TerminalPb::decode(bytes)?))
        }
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        match self {
            Self::Frame(frame) => frame.encode_self(),
            Self::Pb(pb) => Ok(pb.encode()),
            Self::Native(native) => native.encode(),
        }
    }
}

pub(crate) fn zeroize_string(s: &mut String) {
    // SAFETY: 直接对 String 底层字节做 volatile 覆写，避免编译器优化擦除；长度内全为有效字节，最后 clear 保证 UTF-8 不变式。
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    s.clear();
}

pub(crate) fn zeroize_bytes(buf: &mut Vec<u8>) {
    // SAFETY: 逐字节 volatile 覆写以防止密码明文残留在堆内存。
    for b in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    buf.clear();
}

/// 校验并修整终端会话名称（保留 `/`/`\` 拦截以符合官方及主机侧要求）。
pub(crate) fn normalize_session_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "会话名称不能为空");
    ensure!(
        trimmed.chars().count() <= MAX_NAME_CHARS,
        "会话名称长度不能超过 {MAX_NAME_CHARS} 个字符"
    );
    ensure!(
        !trimmed
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\')),
        "会话名称不能包含控制字符或路径分隔符"
    );
    Ok(trimmed.to_owned())
}

pub(crate) fn clamp_grid(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(2, 500), rows.clamp(1, 200))
}

pub(crate) fn friendly_open_error(code: i32, message: &str) -> String {
    match (code, message) {
        (409, _) => "会话名称已存在，请换一个名称".into(),
        (410, _) => "远端终端会话数已达上限".into(),
        (404, _) => "目标会话不存在或已结束".into(),
        (401, "device_not_logged_in") => "被控端未登录桌面，无法打开终端".into(),
        (401, "terminal_disabled") => "被控端未开启远程终端".into(),
        (401, "device_locked") => "被控端已锁屏，请先验证解锁".into(),
        _ if !message.is_empty() => format!("打开终端失败（{code}）：{message}"),
        _ => format!("打开终端失败（错误码 {code}）"),
    }
}

pub(crate) fn friendly_rename_error(_session_id: u32, code: i32, message: &str) -> String {
    match (code, message) {
        (3, _) | (1, "session_name_conflict") => "会话名称冲突，请使用其他名称".into(),
        (1, _) => "会话名称格式无效".into(),
        (2, _) => "未找到要重命名的会话".into(),
        (4, _) => "已结束的会话不能重命名".into(),
        _ if !message.is_empty() => format!("重命名失败：{message}"),
        _ => format!("重命名失败（错误码 {code}）"),
    }
}

/// 从 PTY 输出块中提取最近一条 OSC 0/2 标题，不依赖 `vt100` crate 版本。
pub(crate) fn extract_latest_osc_title(chunk: &[u8]) -> Option<String> {
    let mut i = 0;
    let mut latest: Option<String> = None;
    while i + 4 <= chunk.len() {
        if chunk[i] == 0x1B
            && chunk[i + 1] == b']'
            && matches!(chunk[i + 2], b'0' | b'2')
            && chunk[i + 3] == b';'
        {
            let start = i + 4;
            let mut end = start;
            while end < chunk.len() {
                if chunk[end] == 0x07 {
                    break;
                }
                if chunk[end] == 0x1B && end + 1 < chunk.len() && chunk[end + 1] == b'\\' {
                    break;
                }
                end += 1;
            }
            if end < chunk.len() && end > start {
                let raw = String::from_utf8_lossy(&chunk[start..end]);
                let trimmed = raw.trim();
                if !trimmed.is_empty() && trimmed.chars().count() <= 128 {
                    latest = Some(trimmed.to_owned());
                }
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    latest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_round_trips() {
        let encoded = Frame::encode(FrameType::ListSessionsResp, 7, b"hello");
        assert_eq!(&encoded[..4], MAGIC);
        assert_eq!(encoded[4], VERSION);
        assert_eq!(encoded[5], 10);
        let frame = Frame::parse(&encoded).expect("parse");
        assert_eq!(frame.kind, FrameType::ListSessionsResp);
        assert_eq!(frame.session, 7);
        assert_eq!(frame.payload, b"hello");
    }

    #[test]
    fn the_captured_list_request_decodes() {
        // The phone's first terminal frame, byte for byte.
        let captured = [
            0x54, 0x45, 0x52, 0x4d, 0x01, 0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        let frame = Frame::parse(&captured).expect("parse");
        assert_eq!(frame.kind, FrameType::ListSessionsReq);
        assert_eq!(frame.session, 0);
        assert!(frame.payload.is_empty());
    }

    #[test]
    fn protobuf_is_not_mistaken_for_a_frame() {
        // The check_env envelope the phone sends first.
        let protobuf = [
            0x08, 0x05, 0x10, 0x8a, 0x86, 0xb6, 0xed, 0x93, 0x34, 0xaa, 0x01, 0x07, 0x0a, 0x02,
            0x08, 0x01, 0xe2, 0x01, 0x00,
        ];
        assert!(Frame::parse(&protobuf).is_none());
        let packet = Packet::decode(&protobuf).expect("decode check_env pb");
        assert_eq!(packet, Packet::Pb(TerminalPb::CheckEnvReq { request_id: 1 }));
    }

    #[test]
    fn a_truncated_frame_is_refused() {
        let mut encoded = Frame::encode(FrameType::Stdout, 1, b"payload");
        encoded.truncate(HEADER + 2);
        assert!(Frame::parse(&encoded).is_none());
    }

    #[test]
    fn session_fields_tolerate_a_short_response() {
        let session: SessionInfo = serde_json::from_str(r#"{"session_id":3,"name":"x"}"#).unwrap();
        assert_eq!(session.session_id, 3);
        assert_eq!(session.name, "x");
        assert_eq!(session.state, "");
    }

    #[test]
    fn terminal_pb_round_trips() {
        for msg in [
            TerminalPb::CheckEnvReq { request_id: 42 },
            TerminalPb::CheckEnvResp {
                request_id: 42,
                code: 2,
                message: "device_locked".into(),
            },
            TerminalPb::RenameSessionReq {
                request_id: 99,
                session_id: 3,
                name: "工作区".into(),
            },
            TerminalPb::RenameSessionResp {
                request_id: 99,
                session_id: 3,
                code: 0,
                message: "ok".into(),
            },
            TerminalPb::SessionChanged,
        ] {
            let packet = Packet::Pb(msg);
            let encoded = packet.encode().unwrap();
            let decoded = Packet::decode(&encoded).unwrap();
            assert_eq!(decoded, packet);
        }
    }

    #[test]
    fn native_message_round_trips() {
        let hello = Packet::Native(NativeMessage::Hello {
            version: 1,
            shells: vec![ShellOption {
                id: "pwsh".into(),
                label: "PowerShell 7".into(),
            }],
            elevation_allowed: true,
            elevation_available: true,
            elevation_reason: None,
        });
        let encoded = hello.encode().unwrap();
        assert_eq!(Packet::decode(&encoded).unwrap(), hello);

        let meta = Packet::Native(NativeMessage::SessionsMeta {
            items: vec![NativeSessionMeta {
                session_id: 1,
                title: Some("vim".into()),
                shell_label: Some("zsh".into()),
                exit_code: None,
                elevated: true,
            }],
        });
        let encoded = meta.encode().unwrap();
        assert_eq!(Packet::decode(&encoded).unwrap(), meta);
    }

    #[test]
    fn osc_title_extracts_latest() {
        let data = b"hello \x1b]0;first\x07 middle \x1b]2;second title\x1b\\ tail";
        assert_eq!(
            extract_latest_osc_title(data).as_deref(),
            Some("second title")
        );
    }

    #[test]
    fn open_payload_deserializes_lossy_option() {
        let cases = [
            (
                r#"{"cols":80,"rows":24,"shell":"zsh","name":"s1"}"#,
                "",
            ),
            (
                r#"{"cols":80,"rows":24,"option":null,"shell":"zsh","name":"s1"}"#,
                "",
            ),
            (
                r#"{"cols":80,"rows":24,"option":"cli_mux","shell":"zsh","name":"s1"}"#,
                "cli_mux",
            ),
            (
                r#"{"cols":80,"rows":24,"option":"mobile_v2","shell":"zsh","name":"s1"}"#,
                "mobile_v2",
            ),
            (
                r#"{"cols":80,"rows":24,"option":123,"shell":"zsh","name":"s1"}"#,
                "123",
            ),
            (
                r#"{"cols":80,"rows":24,"option":{"mux":true},"shell":"zsh","name":"s1"}"#,
                r#"{"mux":true}"#,
            ),
        ];
        for (raw, expected_option) in cases {
            let parsed: OpenPayload = serde_json::from_str(raw).unwrap();
            assert_eq!(parsed.cols, 80, "{raw}");
            assert_eq!(parsed.rows, 24, "{raw}");
            assert_eq!(parsed.option, expected_option, "{raw}");
            assert_eq!(parsed.shell.as_deref(), Some("zsh"), "{raw}");
            assert_eq!(parsed.name.as_deref(), Some("s1"), "{raw}");
        }
    }

    #[test]
    fn open_payload_serializes_cli_mux_and_omits_none_fields() {
        let payload = OpenPayload {
            cols: 120,
            rows: 40,
            option: OPTION_CLI_MUX.to_owned(),
            shell: None,
            name: None,
            elevated: false,
        };
        let encoded = serde_json::to_string(&payload).unwrap();
        assert!(encoded.contains(r#""option":"cli_mux""#), "{encoded}");
        assert!(!encoded.contains("shell"), "{encoded}");
        assert!(!encoded.contains("name"), "{encoded}");
    }
}
