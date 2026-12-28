//! `OpenUUYC terminal --device ...` 的远端分支。
//!
//! 有 GUI 在跑时经本机控制通道复用它的终端连接；没有 GUI 时自己起一个
//! 私有服务。支持 `--list`、`--shells`、`--shell`、`--kill`、`--rename` 与锁屏密码验证。

use super::protocol::{SessionInfo, ShellOption, zeroize_string};
use super::{relay, service, tty};
use crate::account::{client::AuthenticatedClient, edition::Edition};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const SIZE_TICK: Duration = Duration::from_millis(200);

#[derive(Clone, Debug)]
pub(crate) struct CliOptions<'a> {
    pub(crate) edition: Edition,
    pub(crate) session: Option<&'a str>,
    pub(crate) list: bool,
    pub(crate) new: bool,
    pub(crate) shell: Option<String>,
    pub(crate) shells: bool,
    pub(crate) kill: bool,
    pub(crate) rename: Option<String>,
    pub(crate) elevated: bool,
    pub(crate) device: Option<String>,
    pub(crate) device_id: Option<String>,
    pub(crate) via_gui: bool,
}

pub(crate) fn run(opts: CliOptions<'_>) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(run_async(opts))
}

async fn run_async(opts: CliOptions<'_>) -> Result<()> {
    let direct_id = opts
        .device_id
        .as_deref()
        .filter(|_| opts.via_gui && opts.device.is_none());
    let client = if direct_id.is_none() {
        Some(Arc::new(AuthenticatedClient::from_saved_session(
            opts.edition,
        )?))
    } else {
        None
    };
    let target = match direct_id {
        Some(id) => {
            crate::account::api::validate_device_id(id)?;
            id.to_owned()
        }
        None => {
            resolve_id(
                client.as_deref().expect("没有直连设备时一定加载了登录态"),
                opts.device.as_deref(),
                opts.device_id.as_deref(),
            )
            .await?
        }
    };

    let mut private_relay = None;
    let (port, token) = match relay::connect_gui().await {
        Some((port, token)) => (port, token),
        None if opts.via_gui => bail!("OpenUUYC 控制中心没有运行，无法接入远端终端"),
        None => {
            let client = client.as_ref().context("OpenUUYC 控制中心没有运行")?;
            let handle = service::start_for(Arc::clone(client), &target).await?;
            let private = relay::start_private(handle).await?;
            let port = private.port;
            let token = private.token.clone();
            private_relay = Some(private);
            (port, token)
        }
    };

    let exec_result = execute_via_relay(&opts, port, &token, &target).await;

    if let Some(private) = private_relay {
        private.shutdown().await;
        service::shutdown_all().await;
    }
    if let Some(client) = client {
        client.close().await;
    }
    exec_result
}

async fn execute_via_relay(
    opts: &CliOptions<'_>,
    port: u16,
    token: &str,
    target: &str,
) -> Result<()> {
    let edition = opts.edition;
    if opts.shells {
        let shells = relay_shells(edition, port, token, target)?;
        print_shells(&shells);
        return Ok(());
    }
    if opts.list {
        let sessions = relay_list(edition, port, token, target)?;
        print_sessions(&sessions);
        return Ok(());
    }
    if opts.kill {
        let sid = parse_session_id(opts.session)?;
        relay_kill(edition, port, token, target, sid)?;
        println!("已结束远端终端会话 {sid}。");
        return Ok(());
    }
    if let Some(ref new_name) = opts.rename {
        let sid = parse_session_id(opts.session)?;
        relay_rename(edition, port, token, target, sid, new_name)?;
        println!("已将远端终端会话 {sid} 重命名为 {new_name}。");
        return Ok(());
    }

    let (cols, rows) = tty::size();
    if !tty::is_terminal() {
        bail!("请在终端里运行，输入不是一个终端");
    }
    let (session_id, name, shell) = if opts.new {
        (None, opts.session.map(str::to_owned), opts.shell.clone())
    } else {
        (Some(parse_session_id(opts.session)?), None, None)
    };

    let port_c = port;
    let token_c = token.to_owned();
    let target_c = target.to_owned();
    let elevated = opts.new && opts.elevated;
    tokio::task::spawn_blocking(move || {
        attach_blocking(
            edition,
            port_c,
            token_c,
            target_c,
            session_id,
            name,
            shell,
            cols,
            rows,
            elevated,
        )
    })
    .await?
}

fn parse_session_id(session: Option<&str>) -> Result<u32> {
    session
        .context("缺少会话编号")?
        .parse::<u32>()
        .context("会话编号应为数字")
}

async fn resolve_id(
    client: &AuthenticatedClient,
    device: Option<&str>,
    device_id: Option<&str>,
) -> Result<String> {
    let device = super::client::resolve_device(client, device, device_id).await?;
    Ok(device.device_id)
}

fn print_sessions(sessions: &[SessionInfo]) {
    if sessions.is_empty() {
        println!("对端没有活跃终端会话。");
        return;
    }
    for session in sessions {
        println!(
            "{:>3}  {}  {}  {}",
            session.session_id,
            if session.name.is_empty() {
                "未命名"
            } else {
                &session.name
            },
            session.state_label(),
            session.shell,
        );
    }
}

fn print_shells(shells: &[ShellOption]) {
    if shells.is_empty() {
        println!("对端未上报可选 Shell 列表（使用对端默认 Shell）。");
        return;
    }
    for shell in shells {
        println!("{:<16}  {}", shell.id, shell.label);
    }
}

fn request(port: u16, token: &str, mut value: Value) -> Result<TcpStream> {
    value["token"] = Value::String(token.to_owned());
    let mut stream = TcpStream::connect(("127.0.0.1", port)).context("连不上本机终端控制通道")?;
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
    let mut line = serde_json::to_vec(&value)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.flush()?;
    Ok(stream)
}

enum ReplyError {
    Locked(String),
    Other(anyhow::Error),
}

fn read_reply(reader: &mut impl BufRead) -> std::result::Result<Value, ReplyError> {
    let mut line = String::new();
    if let Err(err) = reader.read_line(&mut line).context("读取终端控制回复失败") {
        return Err(ReplyError::Other(err));
    }
    if line.is_empty() {
        return Err(ReplyError::Other(anyhow::anyhow!("终端控制通道提前关闭")));
    }
    let reply: Value = match serde_json::from_str(line.trim()).context("终端控制回复不是 JSON") {
        Ok(v) => v,
        Err(err) => return Err(ReplyError::Other(err)),
    };
    if !reply["ok"].as_bool().unwrap_or(false) {
        let msg = reply["message"]
            .as_str()
            .unwrap_or("终端控制请求失败")
            .to_owned();
        if reply["locked"].as_bool().unwrap_or(false) {
            return Err(ReplyError::Locked(msg));
        }
        return Err(ReplyError::Other(anyhow::anyhow!("{msg}")));
    }
    Ok(reply)
}

fn prompt_unlock_and_retry<T>(
    edition: Edition,
    port: u16,
    token: &str,
    target: &str,
    mut op: impl FnMut() -> std::result::Result<T, ReplyError>,
) -> Result<T> {
    match op() {
        Ok(val) => Ok(val),
        Err(ReplyError::Other(err)) => Err(err),
        Err(ReplyError::Locked(msg)) => {
            if !tty::is_terminal() {
                bail!("{msg}");
            }
            eprintln!("提示：{msg}");
            let mut password = tty::read_password("请输入被控端锁屏密码：")?;
            let unlock_res = relay_unlock(edition, port, token, target, &password);
            zeroize_string(&mut password);
            unlock_res?;
            match op() {
                Ok(val) => Ok(val),
                Err(ReplyError::Locked(msg)) => bail!("{msg}"),
                Err(ReplyError::Other(err)) => Err(err),
            }
        }
    }
}

fn relay_unlock(
    edition: Edition,
    port: u16,
    token: &str,
    target: &str,
    password: &str,
) -> Result<()> {
    let mut payload = json!({
        "action": "unlock",
        "edition": edition,
        "device_id": target,
        "password": password,
    });
    let stream = request(port, token, payload.clone())?;
    if let Some(Value::String(s)) = payload.get_mut("password") {
        zeroize_string(s);
    }
    let mut reader = BufReader::new(stream);
    match read_reply(&mut reader) {
        Ok(_) => Ok(()),
        Err(ReplyError::Locked(msg)) => bail!("{msg}"),
        Err(ReplyError::Other(err)) => Err(err),
    }
}

fn relay_list(edition: Edition, port: u16, token: &str, target: &str) -> Result<Vec<SessionInfo>> {
    prompt_unlock_and_retry(edition, port, token, target, || {
        let stream = request(
            port,
            token,
            json!({"action": "list", "edition": edition, "device_id": target}),
        )
        .map_err(ReplyError::Other)?;
        let mut reader = BufReader::new(stream);
        let reply = read_reply(&mut reader)?;
        serde_json::from_value(reply["sessions"].clone())
            .context("终端会话列表格式无效")
            .map_err(ReplyError::Other)
    })
}

fn relay_shells(
    edition: Edition,
    port: u16,
    token: &str,
    target: &str,
) -> Result<Vec<ShellOption>> {
    prompt_unlock_and_retry(edition, port, token, target, || {
        let stream = request(
            port,
            token,
            json!({"action": "shells", "edition": edition, "device_id": target}),
        )
        .map_err(ReplyError::Other)?;
        let mut reader = BufReader::new(stream);
        let reply = read_reply(&mut reader)?;
        serde_json::from_value(reply["shells"].clone())
            .context("可用 Shell 列表格式无效")
            .map_err(ReplyError::Other)
    })
}

fn relay_kill(
    edition: Edition,
    port: u16,
    token: &str,
    target: &str,
    session_id: u32,
) -> Result<()> {
    prompt_unlock_and_retry(edition, port, token, target, || {
        let stream = request(
            port,
            token,
            json!({"action": "kill", "edition": edition, "device_id": target, "session": session_id}),
        )
        .map_err(ReplyError::Other)?;
        let mut reader = BufReader::new(stream);
        let _ = read_reply(&mut reader)?;
        Ok(())
    })
}

fn relay_rename(
    edition: Edition,
    port: u16,
    token: &str,
    target: &str,
    session_id: u32,
    name: &str,
) -> Result<()> {
    prompt_unlock_and_retry(edition, port, token, target, || {
        let stream = request(
            port,
            token,
            json!({"action": "rename", "edition": edition, "device_id": target, "session": session_id, "name": name}),
        )
        .map_err(ReplyError::Other)?;
        let mut reader = BufReader::new(stream);
        let _ = read_reply(&mut reader)?;
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
fn attach_blocking(
    edition: Edition,
    port: u16,
    token: String,
    target: String,
    session: Option<u32>,
    name: Option<String>,
    shell: Option<String>,
    cols: u16,
    rows: u16,
    elevated: bool,
) -> Result<()> {
    let (mut stream, mut reader) = prompt_unlock_and_retry(edition, port, &token, &target, || {
        let stream = request(
            port,
            &token,
            json!({
                "action": "attach",
                "edition": edition,
                "device_id": target,
                "session": session,
                "name": name,
                "shell": shell,
                "cols": cols,
                "rows": rows,
                "elevated": elevated,
            }),
        )
        .map_err(ReplyError::Other)?;
        let mut reader = BufReader::new(stream.try_clone().map_err(|e| ReplyError::Other(e.into()))?);
        let reply = read_reply(&mut reader)?;
        let _handle = reply["handle"].as_u64().unwrap_or_default();
        Ok((stream, reader))
    })?;
    reader.get_ref().set_read_timeout(None).ok();
    stream.set_read_timeout(None).ok();

    let _raw = tty::RawMode::enter()?;
    let stop = Arc::new(AtomicBool::new(false));
    let out_stop = Arc::clone(&stop);
    let out_thread = std::thread::spawn(move || {
        let mut stdout = std::io::stdout();
        while let Ok((kind, payload)) = read_frame(&mut reader) {
            match kind {
                relay::FRAME_OUTPUT => {
                    if stdout.write_all(&payload).is_err() || stdout.flush().is_err() {
                        break;
                    }
                }
                relay::FRAME_EXIT => break,
                _ => {}
            }
        }
        out_stop.store(true, Ordering::Relaxed);
    });

    let mut write_stream = stream.try_clone()?;
    let in_stop = Arc::clone(&stop);
    let _in_thread = std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buffer = [0u8; 4096];
        while !in_stop.load(Ordering::Relaxed) {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if write_frame(&mut write_stream, relay::FRAME_INPUT, &buffer[..read]).is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let mut applied = (cols, rows);
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(SIZE_TICK);
        let size = tty::size();
        if size != applied && size != (0, 0) {
            applied = size;
            let mut payload = [0u8; 4];
            payload[..2].copy_from_slice(&size.0.to_le_bytes());
            payload[2..].copy_from_slice(&size.1.to_le_bytes());
            if write_frame(&mut stream, relay::FRAME_RESIZE, &payload).is_err() {
                break;
            }
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = out_thread.join();
    Ok(())
}

fn write_frame(stream: &mut impl Write, kind: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut header = [0u8; 5];
    header[0] = kind;
    header[1..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    stream.write_all(&header)?;
    stream.write_all(payload)?;
    stream.flush()
}

fn read_frame(reader: &mut impl Read) -> std::io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header)?;
    let length = u32::from_le_bytes(header[1..].try_into().expect("四字节"));
    let mut payload = vec![0u8; length as usize];
    reader.read_exact(&mut payload)?;
    Ok((header[0], payload))
}
