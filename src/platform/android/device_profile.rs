//! Android 设备硬件信息采集（通过 `getprop` / `/proc/meminfo` / 持久化 machine-id）。
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::process::Command;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Hardware {
    pub name: String,
    pub system_uuid: String,
    pub machine_guid: String,
    pub os: String,
    pub base_board: String,
    pub cpu: String,
    pub video: Vec<String>,
    pub mac: String,
    pub memory: i64,
    pub screen: String,
    pub errors: Vec<String>,
}

const SYSTEM_NAMESPACE: uuid::Uuid = uuid::Uuid::from_u128(0x6c4e2f91_9d3a_4e7b_8a12_5d0b3c7e9a44);

fn getprop(key: &str) -> String {
    Command::new("/system/bin/getprop")
        .arg(key)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

fn machine_id() -> Result<uuid::Uuid> {
    let dir = crate::platform::host_service::vault::root()?;
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("machine-id");
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(id) = uuid::Uuid::try_parse(text.trim())
        && !id.is_nil()
    {
        return Ok(id);
    }
    // 尝试用 Android ro.serialno 派生稳定 ID，否则生成随机 UUID 并持久化
    let serial = getprop("ro.serialno");
    let id = if !serial.is_empty() && serial != "unknown" {
        uuid::Uuid::new_v5(&SYSTEM_NAMESPACE, serial.as_bytes())
    } else {
        uuid::Uuid::new_v4()
    };
    std::fs::write(&path, id.to_string()).context("写入 Android machine-id 失败")?;
    Ok(id)
}

pub(crate) fn computer_name() -> Result<String> {
    let brand = getprop("ro.product.brand");
    let model = getprop("ro.product.model");
    let name = format!("{brand} {model}").trim().to_owned();
    Ok(if name.is_empty() {
        "Android Phone".into()
    } else {
        name
    })
}

fn read_mem_mb() -> i64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|l| l.strip_prefix("MemTotal:"))
                .and_then(|v| v.split_whitespace().next())
                .and_then(|n| n.parse::<i64>().ok())
        })
        .map(|kb| kb / 1024)
        .unwrap_or(0)
}

fn read_mac() -> String {
    for iface in ["wlan0", "eth0", "rmnet_data0"] {
        let p = format!("/sys/class/net/{iface}/address");
        if let Ok(mac) = std::fs::read_to_string(p) {
            let trimmed = mac.trim();
            if !trimmed.is_empty() && trimmed != "00:00:00:00:00:00" {
                return trimmed.to_owned();
            }
        }
    }
    "02:00:00:00:00:00".into()
}

impl Hardware {
    pub fn read() -> Result<Self> {
        let machine = machine_id()?;
        let rel = getprop("ro.build.version.release");
        let sdk = getprop("ro.build.version.sdk");
        let soc = {
            let s = getprop("ro.soc.model");
            if s.is_empty() {
                getprop("ro.hardware")
            } else {
                s
            }
        };
        let disp = super::agent::display();
        Ok(Self {
            name: computer_name()?,
            system_uuid: uuid::Uuid::new_v5(&SYSTEM_NAMESPACE, machine.as_bytes())
                .to_string()
                .to_uppercase(),
            machine_guid: machine.to_string(),
            os: format!("Android {rel} (SDK {sdk})"),
            base_board: getprop("ro.product.board"),
            cpu: if soc.is_empty() { "ARM64".into() } else { soc },
            video: vec!["MediaCodec Hardware".into()],
            mac: read_mac(),
            memory: read_mem_mb(),
            screen: format!("{}x{}", disp.width, disp.height),
            errors: Vec::new(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WallpaperSource {
    pub path: std::path::PathBuf,
}

impl WallpaperSource {
    pub(crate) fn cached(&self) -> bool {
        false
    }
}

pub(crate) fn wallpaper_source() -> Result<WallpaperSource> {
    bail!("Android 模块不上报桌面壁纸")
}

pub(crate) fn wallpaper_image(_source: &WallpaperSource, _logo: bool) -> Result<Vec<u8>> {
    bail!("Android 模块不上报桌面壁纸")
}
