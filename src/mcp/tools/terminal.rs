//! Domain 3: Remote Terminal (ConPTY / Linux PTY) — both structured single-command
//! execution (`terminal_exec`) and full interactive multi-tab PTY sessions.
//! Backed by `crate::features::terminal::service` and `vt100` screen parsing.

use super::{RegisteredTool, opt_bool, opt_str, opt_u64, req_str};
use crate::features::terminal::service::{self as term_svc, ClientInput, ServiceOutput};
use crate::mcp::engine::{McpDeviceSession, SessionTier, ToolContext};
use crate::mcp::policy::PermissionProfile;
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub struct McpTerminalTab {
    pub session_id: u32,
    pub name: String,
    pub elevated: bool,
    pub input: mpsc::Sender<ClientInput>,
    pub parser: Arc<Mutex<vt100::Parser>>,
    pub exited: Arc<Mutex<Option<Option<i32>>>>,
}

impl McpTerminalTab {
    pub fn plain_text(&self, include_history: bool) -> String {
        let mut parser = self.parser.lock().unwrap_or_else(|e| e.into_inner());
        let screen = parser.screen();
        if include_history {
            let prev = screen.scrollback();
            parser.screen_mut().set_scrollback(usize::MAX);
            let mut chunks = Vec::new();
            let mut cursor = parser.screen().scrollback();
            loop {
                chunks.push(parser.screen().contents());
                if cursor == 0 {
                    break;
                }
                let step = usize::from(parser.screen().size().0).max(1);
                cursor = cursor.saturating_sub(step);
                parser.screen_mut().set_scrollback(cursor);
            }
            parser.screen_mut().set_scrollback(prev);
            chunks.join("\n")
        } else {
            screen.contents()
        }
    }

    pub fn cursor(&self) -> (u16, u16) {
        self.parser
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .screen()
            .cursor_position()
    }

    pub fn size(&self) -> (u16, u16) {
        self.parser
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .screen()
            .size()
    }

    pub fn exit_state(&self) -> Option<Option<i32>> {
        *self.exited.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_status".into(),
                description: "Inspect remote terminal readiness, lock status, available shells (PowerShell 7 / PowerShell / CMD / Git Bash / WSL / bash), elevation capability, and existing persistent remote terminal sessions.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_unlock".into(),
                description: "Unlock a password-locked remote terminal session using the remote account password. Password is zeroized and never logged.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "password"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "password": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_exec".into(),
                description: "Execute a command or process on the remote device and return clean stdout/stderr and exit code. On OpenUUYC-to-OpenUUYC peers, automatically uses native structured process execution (zero ConPTY scraping, supports program+args[], separate stderr, and peer-approved temporary diagnostic execution in Remote Assistance). Setting elevated=true requires admin profile.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "command": { "type": "string", "description": "Shell command line to execute (required unless `program` is provided)" },
                        "program": { "type": "string", "description": "Direct executable path/name to spawn without shell escaping (OpenUUYC-to-OpenUUYC)" },
                        "args": { "type": "array", "items": { "type": "string" }, "description": "Argument array when using `program`" },
                        "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Optional extra environment variables (OpenUUYC-to-OpenUUYC)" },
                        "shell": { "type": "string", "description": "Optional shell id/name from terminal_status (e.g. pwsh, powershell, cmd, bash)" },
                        "cwd": { "type": "string", "description": "Optional working directory" },
                        "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600, "default": 60 },
                        "elevated": { "type": "boolean", "default": false, "description": "Run in elevated administrator daemon (requires admin profile and host permission)" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_open".into(),
                description: "Open a new interactive persistent remote terminal session (survives OpenUUYC updates/restarts). Returns session_id for subsequent write/read/signal/kill calls.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "shell": { "type": "string", "default": "" },
                        "name": { "type": "string", "default": "" },
                        "cols": { "type": "integer", "minimum": 20, "maximum": 500, "default": 120 },
                        "rows": { "type": "integer", "minimum": 5, "maximum": 200, "default": 36 },
                        "elevated": { "type": "boolean", "default": false }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_attach".into(),
                description: "Attach to an existing persistent remote terminal session by session_id (listed in terminal_status).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "session_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "session_id": { "type": "integer" },
                        "cols": { "type": "integer", "default": 120 },
                        "rows": { "type": "integer", "default": 36 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_write".into(),
                description: "Send raw text/stdin bytes to an open interactive terminal session (append '\\r' or '\\n' to submit a line).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "session_id", "data"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "session_id": { "type": "integer" },
                        "data": { "type": "string" },
                        "wait_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "default": 250, "description": "Optional milliseconds to wait before returning the updated terminal screen" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_read".into(),
                description: "Read the rendered clean plain-text viewport (or full scrollback history) of an interactive terminal session, along with cursor position and exit status.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "session_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "session_id": { "type": "integer" },
                        "include_history": { "type": "boolean", "default": false, "description": "Include scrollback history buffer above current viewport" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_signal".into(),
                description: "Send a control signal (e.g. SIGINT / Ctrl+C, SIGTERM) or resize an interactive terminal session.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "session_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "session_id": { "type": "integer" },
                        "signal": { "type": "string", "description": "Signal name such as SIGINT, SIGTERM, SIGKILL" },
                        "cols": { "type": "integer" },
                        "rows": { "type": "integer" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_kill".into(),
                description: "Terminate and remove a persistent remote terminal session by session_id.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "session_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "session_id": { "type": "integer" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::destructive()),
            },
            required_profile: PermissionProfile::Operator,
        },
    ]
}

async fn ensure_terminal_ready(
    ctx: &ToolContext<'_>,
    sess: &Arc<McpDeviceSession>,
) -> Result<term_svc::Handle> {
    ensure!(
        !sess.is_assistance,
        "当前会话为远程协助连接，协议与安全边界不开放后台远程终端"
    );
    let existing = sess
        .terminal
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(h) = existing {
        return Ok(h);
    }
    let client = ctx.engine.authenticated_client()?;
    let h = term_svc::start_for(client, &sess.device_id).await?;
    let mut slot = sess.terminal.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = slot.as_ref() {
        Ok(prev.clone())
    } else {
        *slot = Some(h.clone());
        Ok(h)
    }
}

pub fn read_tab_plain_text(
    sess: &Arc<McpDeviceSession>,
    session_id: u32,
    include_history: bool,
) -> Result<String> {
    let tab = sess
        .terminal_tabs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session_id)
        .cloned()
        .ok_or_else(|| anyhow!("未找到已挂载的终端会话 {session_id}"))?;
    Ok(tab.plain_text(include_history))
}

async fn open_or_attach_tab(
    sess: &Arc<McpDeviceSession>,
    handle: &term_svc::Handle,
    session_id: Option<u32>,
    name: Option<String>,
    shell: Option<String>,
    cols: u16,
    rows: u16,
    elevated: bool,
) -> Result<Arc<McpTerminalTab>> {
    let attach = handle.attach(session_id, name, shell, cols, rows, elevated)?;
    let info = tokio::time::timeout(Duration::from_secs(20), attach.ready)
        .await
        .map_err(|_| anyhow!("等待远端终端会话就绪超时"))?
        .map_err(|_| anyhow!("终端服务提前关闭"))??;
    let parser = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 2000)));
    let exited = Arc::new(Mutex::new(None));
    let tab_parser = Arc::clone(&parser);
    let tab_exited = Arc::clone(&exited);
    let mut output = attach.output;
    tokio::spawn(async move {
        while let Some(msg) = output.recv().await {
            match msg {
                ServiceOutput::Data(bytes) => {
                    tab_parser
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .process(&bytes);
                }
                ServiceOutput::Exit(code) => {
                    *tab_exited.lock().unwrap_or_else(|e| e.into_inner()) = Some(code);
                    break;
                }
                ServiceOutput::Error(reason) => {
                    tracing::debug!(%reason, "MCP terminal tab error");
                }
            }
        }
    });
    let tab = Arc::new(McpTerminalTab {
        session_id: info.handle,
        name: info.name,
        elevated,
        input: attach.input,
        parser,
        exited,
    });
    sess.terminal_tabs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(tab.session_id, Arc::clone(&tab));
    Ok(tab)
}

fn tabs_map_json(tabs: &HashMap<u32, Arc<McpTerminalTab>>) -> Vec<Value> {
    tabs.values()
        .map(|t| {
            json!({
                "session_id": t.session_id,
                "name": t.name,
                "elevated": t.elevated,
                "size": t.size(),
                "exited": t.exit_state(),
            })
        })
        .collect()
}

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "terminal_status" => {
            let device_id = req_str(args, "device_id")?;
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                .await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            let sessions = handle.list().await.unwrap_or_default();
            let shells = handle.shells().await.unwrap_or_default();
            let open_tabs = tabs_map_json(
                &sess
                    .terminal_tabs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            );
            let snap = term_svc::snapshot(
                ctx.engine.active_edition(),
                &ctx.engine.controller_device_id(),
                device_id,
            );
            Ok(Some(CallToolResult::json(json!({
                "device_id": device_id,
                "sessions": sessions.iter().map(|s| json!({
                    "session_id": s.session_id,
                    "name": s.name,
                    "state": s.state,
                    "shell": s.shell,
                    "last_active_ms": s.last_active_ms,
                    "created_at_ms": s.created_at_ms,
                })).collect::<Vec<_>>(),
                "shells": shells.iter().map(|s| json!({
                    "id": s.id,
                    "label": s.label,
                })).collect::<Vec<_>>(),
                "open_tabs": open_tabs,
                "locked": snap.as_ref().is_some_and(|s| matches!(s.phase, term_svc::Phase::Locked { .. })),
            }))))
        }
        "terminal_unlock" => {
            let device_id = req_str(args, "device_id")?;
            let password = req_str(args, "password")?.to_owned();
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                .await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            handle.unlock(password).await?;
            Ok(Some(CallToolResult::json(json!({ "ok": true }))))
        }
        "terminal_open" => {
            let device_id = req_str(args, "device_id")?;
            let elevated = opt_bool(args, "elevated").unwrap_or(false);
            if elevated {
                ctx.policy.check_profile(
                    PermissionProfile::Admin,
                    "terminal_open(elevated=true)",
                )?;
            }
            let shell = opt_str(args, "shell")
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let tab_name = opt_str(args, "name")
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let cols = opt_u64(args, "cols").unwrap_or(120).clamp(20, 500) as u16;
            let rows = opt_u64(args, "rows").unwrap_or(36).clamp(5, 200) as u16;
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                .await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            let tab = open_or_attach_tab(&sess, &handle, None, tab_name, shell, cols, rows, elevated)
                .await?;
            Ok(Some(CallToolResult::json(json!({
                "session_id": tab.session_id,
                "name": tab.name,
                "elevated": tab.elevated,
                "cols": cols,
                "rows": rows,
            }))))
        }
        "terminal_attach" => {
            let device_id = req_str(args, "device_id")?;
            let session_id = opt_u64(args, "session_id")
                .ok_or_else(|| anyhow!("缺少必填整数参数 `session_id`"))?
                as u32;
            let cols = opt_u64(args, "cols").unwrap_or(120).clamp(20, 500) as u16;
            let rows = opt_u64(args, "rows").unwrap_or(36).clamp(5, 200) as u16;
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                .await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            let tab =
                open_or_attach_tab(&sess, &handle, Some(session_id), None, None, cols, rows, false)
                    .await?;
            Ok(Some(CallToolResult::json(json!({
                "session_id": tab.session_id,
                "name": tab.name,
                "elevated": tab.elevated,
                "screen": tab.plain_text(false),
            }))))
        }
        "terminal_write" => {
            let device_id = req_str(args, "device_id")?;
            let session_id = opt_u64(args, "session_id")
                .ok_or_else(|| anyhow!("缺少必填整数参数 `session_id`"))?
                as u32;
            let data = req_str(args, "data")?;
            let wait_ms = opt_u64(args, "wait_ms").unwrap_or(250).min(30_000);
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                .await?;
            let tab = sess
                .terminal_tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session_id)
                .cloned()
                .ok_or_else(|| anyhow!("终端会话 {session_id} 尚未打开或挂载"))?;
            tab.input
                .send(ClientInput::Data(data.as_bytes().to_vec()))
                .await
                .map_err(|_| anyhow!("终端输入通道已关闭"))?;
            if wait_ms > 0 {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                }
            }
            let (row, col) = tab.cursor();
            Ok(Some(CallToolResult::json(json!({
                "session_id": session_id,
                "screen": tab.plain_text(false),
                "cursor": { "row": row, "col": col },
                "exited": tab.exit_state(),
            }))))
        }
        "terminal_read" => {
            let device_id = req_str(args, "device_id")?;
            let session_id = opt_u64(args, "session_id")
                .ok_or_else(|| anyhow!("缺少必填整数参数 `session_id`"))?
                as u32;
            let include_history = opt_bool(args, "include_history").unwrap_or(false);
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                .await?;
            let tab = sess
                .terminal_tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session_id)
                .cloned()
                .ok_or_else(|| anyhow!("终端会话 {session_id} 尚未打开或挂载"))?;
            let (row, col) = tab.cursor();
            Ok(Some(CallToolResult::json(json!({
                "session_id": session_id,
                "text": tab.plain_text(include_history),
                "cursor": { "row": row, "col": col },
                "size": tab.size(),
                "exited": tab.exit_state(),
            }))))
        }
        "terminal_signal" => {
            let device_id = req_str(args, "device_id")?;
            let session_id = opt_u64(args, "session_id")
                .ok_or_else(|| anyhow!("缺少必填整数参数 `session_id`"))?
                as u32;
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                .await?;
            let tab = sess
                .terminal_tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session_id)
                .cloned()
                .ok_or_else(|| anyhow!("终端会话 {session_id} 尚未打开或挂载"))?;
            if let Some(sig) = opt_str(args, "signal") {
                let bytes = match sig.to_ascii_uppercase().as_str() {
                    "SIGINT" | "INT" | "CTRL+C" => vec![0x03],
                    "SIGTERM" | "TERM" => vec![0x03],
                    "EOF" | "CTRL+D" => vec![0x04],
                    other => bail!("暂不支持信号 `{other}`，可使用 SIGINT / EOF"),
                };
                let _ = tab.input.send(ClientInput::Data(bytes)).await;
            }
            if let (Some(cols), Some(rows)) = (opt_u64(args, "cols"), opt_u64(args, "rows")) {
                let cols = cols.clamp(20, 500) as u16;
                let rows = rows.clamp(5, 200) as u16;
                tab.parser
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .screen_mut()
                    .set_size(rows, cols);
                let _ = tab.input.send(ClientInput::Resize(cols, rows)).await;
            }
            Ok(Some(CallToolResult::json(json!({ "ok": true }))))
        }
        "terminal_kill" => {
            let device_id = req_str(args, "device_id")?;
            let session_id = opt_u64(args, "session_id")
                .ok_or_else(|| anyhow!("缺少必填整数参数 `session_id`"))?
                as u32;
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                .await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            handle.kill(session_id).await?;
            sess.terminal_tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session_id);
            Ok(Some(CallToolResult::json(json!({ "ok": true }))))
        }
        "terminal_exec" => {
            let device_id = req_str(args, "device_id")?;
            let command_opt = opt_str(args, "command").filter(|s| !s.trim().is_empty());
            let program_opt = opt_str(args, "program").filter(|s| !s.trim().is_empty());
            ensure!(
                command_opt.is_some() || program_opt.is_some(),
                "请提供 `command` 或 `program` 参数"
            );
            let prog_args: Vec<String> = args
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let env_map: std::collections::BTreeMap<String, String> = args
                .get("env")
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                })
                .unwrap_or_default();
            let shell = opt_str(args, "shell")
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let cwd = opt_str(args, "cwd").filter(|s| !s.is_empty());
            let timeout_secs = opt_u64(args, "timeout_secs").unwrap_or(60).clamp(1, 600);
            let elevated = opt_bool(args, "elevated").unwrap_or(false);
            if elevated {
                ctx.policy.check_profile(
                    PermissionProfile::Admin,
                    "terminal_exec(elevated=true)",
                )?;
            }
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                .await?;

            // 双端 OpenUUYC 优先走原生结构化 ExecProcess（无 ConPTY 抓取噪声，支持独立 stderr）。
            if !elevated
                && let Some(caps) = sess.probe_peer_ext(sess.is_assistance, &ctx.cancel).await
            {
                if caps.terminal_allowed {
                    let resp = sess
                        .peer_ext()
                        .call(
                            crate::mcp::peer_ext::McpPeerRequest::ExecProcess {
                                program: program_opt.map(str::to_owned),
                                args: prog_args,
                                command: command_opt.map(str::to_owned),
                                shell: shell.clone(),
                                cwd: cwd.map(str::to_owned),
                                env: env_map,
                                timeout_secs,
                                elevated: false,
                                max_output_bytes: 512 * 1024,
                            },
                            Duration::from_secs(timeout_secs + 10),
                            &ctx.cancel,
                        )
                        .await?;
                    if let crate::mcp::peer_ext::McpPeerResponse::Exec(res) = resp {
                        return Ok(Some(CallToolResult::json(json!({
                            "device_id": device_id,
                            "backend": "openuuyc_native_exec",
                            "program": res.program,
                            "exit_code": res.exit_code,
                            "timed_out": res.timed_out,
                            "truncated": res.truncated,
                            "elapsed_ms": res.elapsed_ms,
                            "stdout": res.stdout,
                            "stderr": res.stderr,
                            "output": res.stdout,
                        }))));
                    }
                } else if sess.is_assistance {
                    bail!(
                        "远程协助对端（OpenUUYC）尚未开启本次「临时诊断命令」授权；可请对方在控制中心「远程协助」页临时开启，或通过桌面交互排查"
                    );
                }
            }

            let command = command_opt.ok_or_else(|| {
                anyhow!("直启 `program` + `args` 需要双端 OpenUUYC（OUMCP01）；请改用 `command` 参数")
            })?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            let is_windows = sess.platform == 1;
            let marker = format!("__OU_MCP_DONE_{}__", uuid::Uuid::new_v4().simple());
            let script = if is_windows {
                let is_cmd = shell
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains("cmd"));
                if is_cmd {
                    match cwd {
                        Some(dir) => format!("cd /d \"{dir}\" && {command} & echo {marker}:%ERRORLEVEL%\r\n"),
                        None => format!("{command} & echo {marker}:%ERRORLEVEL%\r\n"),
                    }
                } else {
                    match cwd {
                        Some(dir) => format!("Set-Location -LiteralPath '{dir}'; {command}; Write-Output \"{marker}:$LASTEXITCODE\"\r\n"),
                        None => format!("{command}; Write-Output \"{marker}:$LASTEXITCODE\"\r\n"),
                    }
                }
            } else {
                match cwd {
                    Some(dir) => format!("cd '{dir}' && {command}; printf '\\n{marker}:%s\\n' \"$?\"\r\n"),
                    None => format!("{command}; printf '\\n{marker}:%s\\n' \"$?\"\r\n"),
                }
            };
            let tab = open_or_attach_tab(
                &sess,
                &handle,
                None,
                Some("mcp-exec".into()),
                shell,
                160,
                40,
                elevated,
            )
            .await?;
            let started = Instant::now();
            let deadline = started + Duration::from_secs(timeout_secs);
            tokio::time::sleep(Duration::from_millis(250)).await;
            let _ = tab.input.send(ClientInput::Data(script.into_bytes())).await;

            let mut exit_code: Option<i32> = None;
            let mut captured = String::new();
            let needle = format!("{marker}:");
            while Instant::now() < deadline {
                if ctx.cancel.is_cancelled() {
                    let _ = handle.kill(tab.session_id).await;
                    sess.terminal_tabs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&tab.session_id);
                    bail!("终端命令执行已取消");
                }
                let text = tab.plain_text(true);
                if let Some(pos) = text.rfind(&needle) {
                    let tail = &text[pos + needle.len()..];
                    let code_str = tail.lines().next().unwrap_or("").trim();
                    if let Ok(code) = code_str.parse::<i32>() {
                        exit_code = Some(code);
                    } else if code_str.is_empty() {
                        exit_code = Some(0);
                    }
                    captured = text[..pos].trim_end().to_owned();
                    break;
                }
                if tab.exit_state().is_some() {
                    captured = text;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let _ = handle.kill(tab.session_id).await;
            sess.terminal_tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&tab.session_id);

            let timed_out = exit_code.is_none() && Instant::now() >= deadline;
            Ok(Some(CallToolResult::json(json!({
                "output": captured,
                "exit_code": exit_code,
                "timed_out": timed_out,
                "elapsed_ms": started.elapsed().as_millis() as u64,
            }))))
        }
        _ => Ok(None),
    }
}
