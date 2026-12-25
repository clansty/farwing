use crate::features::host::wol::packet::LanInfo;
use anyhow::{Result, bail};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

pub(crate) mod setup {
    use anyhow::{Result, bail};
    use serde::{Deserialize, Serialize};
    use tokio_util::sync::CancellationToken;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct AdapterKey {
        pub guid: String,
        pub mac: String,
    }
    impl AdapterKey {
        pub fn validate(&self) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Default, Serialize, Deserialize)]
    pub(crate) struct Property {
        pub key: String,
        pub value: String,
        pub writable: bool,
    }
    impl Property {
        pub fn title(&self) -> &str {
            &self.key
        }
        pub fn enabled(&self) -> Option<bool> {
            None
        }
    }

    #[derive(Clone, Serialize, Deserialize)]
    pub(crate) struct Adapter {
        pub key: AdapterKey,
        pub name: String,
        pub description: String,
        pub index: u32,
        pub connected: bool,
        pub items: Vec<Property>,
        pub errors: Vec<String>,
    }

    pub(crate) fn inspect(
        _key: Option<&AdapterKey>,
        _refresh: bool,
        _cancel: &CancellationToken,
    ) -> Result<Vec<Adapter>> {
        Ok(Vec::new())
    }
    pub(crate) fn configure(_key: &AdapterKey, _cancel: &CancellationToken) -> Result<Vec<Adapter>> {
        bail!("Android 设备不支持配置网卡 WoL")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Interface {
    pub index: u32,
    pub luid: u64,
    pub name: String,
    pub mac: [u8; 6],
    pub ip: Ipv4Addr,
    pub prefix: u8,
    pub default_metric: Option<u64>,
}
impl Interface {
    pub fn registration(&self) -> LanInfo {
        LanInfo {
            mac: String::new(),
            inner_ip: String::new(),
            subnet_mask: String::new(),
        }
    }
}

pub(crate) fn inventory() -> Result<Vec<Interface>> {
    Ok(Vec::new())
}

#[derive(Default)]
pub(crate) struct Changes {
    pub revision: AtomicU64,
    pub notify: tokio::sync::Notify,
}
pub(crate) struct Watcher;
impl Watcher {
    pub fn new(_changes: Arc<Changes>) -> Result<Self> {
        Ok(Self)
    }
}

#[derive(Default)]
pub(crate) struct Sent {
    pub attempted: u32,
    pub sent: u32,
}
pub(crate) fn send(
    _interface: &Interface,
    _packet: &[u8; 102],
    _destinations: &[SocketAddrV4],
    _valid: impl Fn() -> bool,
) -> Result<Sent> {
    bail!("Android 模块不支持发送 WOL")
}
