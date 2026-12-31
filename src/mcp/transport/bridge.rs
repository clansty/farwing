//! Cross-platform GUI bridge: Windows named pipe (same user SID) and Linux
//! Unix Domain Socket (`$XDG_RUNTIME_DIR/openuuyc-mcp-bridge.sock`, mode `0600`,
//! `SO_PEERCRED` same-UID check).

#[cfg(windows)]
#[path = "bridge_win.rs"]
mod platform_impl;

#[cfg(target_os = "linux")]
#[path = "bridge_linux.rs"]
mod platform_impl;

#[cfg(any(windows, target_os = "linux"))]
pub use platform_impl::*;

#[cfg(not(any(windows, target_os = "linux")))]
mod platform_impl {
    use crate::mcp::engine::{McpEngine, RequestDispatcher};
    use crate::mcp::policy::PolicyConfig;
    use crate::mcp::protocol::{JsonRpcNotification, JsonRpcRequest, JsonRpcResponse};
    use anyhow::{Result, bail};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum BridgeReconnectMode {
        AutoFallbackStandalone,
        AttachOnly,
        RelaunchGuiHost,
    }

    pub struct BridgeServer;
    impl BridgeServer {
        pub fn start(
            _engine: Arc<McpEngine>,
            _runtime: tokio::runtime::Handle,
            _initial_enabled: bool,
        ) -> Result<Self> {
            bail!("当前平台暂不支持 MCP 控制中心桥接服务")
        }
        pub fn set_enabled(&self, _enabled: bool) {}
        pub fn is_enabled(&self) -> bool {
            false
        }
        pub fn active_clients(&self) -> u64 {
            0
        }
    }

    pub struct BridgeClientDispatcher {
        notifications: broadcast::Sender<JsonRpcNotification>,
    }
    impl BridgeClientDispatcher {
        pub fn try_connect(
            _client_label: &str,
            _policy: &PolicyConfig,
            _mode: BridgeReconnectMode,
            _timeout: Duration,
        ) -> Result<Option<Arc<Self>>> {
            Ok(None)
        }
        pub fn new_auto(_client_label: &str, _policy: &PolicyConfig) -> Result<Arc<Self>> {
            bail!("当前平台暂不支持 MCP 控制中心桥接")
        }
        pub fn server_pid(&self) -> u32 {
            0
        }
        pub fn is_bridge_connected(&self) -> bool {
            false
        }
        pub async fn shutdown(&self) {}
    }

    #[async_trait::async_trait]
    impl RequestDispatcher for BridgeClientDispatcher {
        async fn dispatch(
            &self,
            _request: JsonRpcRequest,
            _cancel: CancellationToken,
            _on_progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
        ) -> Option<JsonRpcResponse> {
            None
        }
        fn subscribe_notifications(&self) -> broadcast::Receiver<JsonRpcNotification> {
            self.notifications.subscribe()
        }
    }
}
