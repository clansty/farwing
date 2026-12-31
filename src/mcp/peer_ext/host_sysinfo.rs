//! Host-side zero-shell structured system snapshot & OpenUUYC host diagnostics (`OUMCP01`).

#[cfg(windows)]
mod imp {
use crate::features::host::Lease;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
    TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::AF_INET;
use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::SystemInformation::{
    GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};

pub(crate) async fn handle_system_snapshot(
    include_processes: bool,
    include_ports: bool,
    lease: Lease,
) -> Result<Value> {
    tokio::task::spawn_blocking(move || {
        let hostname = std::env::var("COMPUTERNAME").unwrap_or_default();
        let username = std::env::var("USERNAME").unwrap_or_default();
        let uptime_secs = unsafe { GetTickCount64() } / 1000;
        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        let memory = read_memory_info();
        let disks = read_disks();
        let screens: Vec<Value> = crate::features::host::capture::screens()
            .unwrap_or_default()
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "label": s.label(),
                    "width": s.width,
                    "height": s.height,
                    "fps": s.fps,
                    "dpi_scale": s.dpi_scale,
                    "primary": s.primary,
                })
            })
            .collect();

        let (proc_list, pid_to_name) = if include_processes || include_ports {
            read_processes()
        } else {
            (Vec::new(), HashMap::new())
        };

        let listening_ports = if include_ports {
            read_listening_tcp_ports(&pid_to_name)
        } else {
            Vec::new()
        };

        let mut payload = json!({
            "hostname": hostname,
            "username": username,
            "os": "Windows",
            "arch": std::env::consts::ARCH,
            "uptime_secs": uptime_secs,
            "logical_cpus": logical_cpus,
            "memory": memory,
            "disks": disks,
            "screens": screens,
            "openuuyc": build_openuuyc_info(&lease),
        });
        if include_processes {
            payload["processes"] = json!(proc_list);
        }
        if include_ports {
            payload["listening_tcp_ports"] = json!(listening_ports);
        }
        Ok(payload)
    })
    .await
    .context("系统快照采集线程中断")?
}

pub(crate) async fn handle_openuuyc_info(lease: Lease) -> Result<Value> {
    tokio::task::spawn_blocking(move || Ok(build_openuuyc_info(&lease)))
        .await
        .context("读取 OpenUUYC 宿主信息中断")?
}

fn build_openuuyc_info(lease: &Lease) -> Value {
    let resident_managed = crate::platform::windows::host_service::resident::is_owner()
        || crate::platform::windows::host_service::resident::managed();
    let virtual_display_installed =
        crate::platform::display::virtual_driver::Driver::device_instance().is_ok();
    let adapters: Vec<Value> =
        crate::platform::surface::D3D11SurfaceWriter::hardware_adapter_fingerprints()
            .unwrap_or_default()
            .into_iter()
            .map(|(vendor, device, name, _)| {
                json!({
                    "vendor_id": format!("0x{vendor:04x}"),
                    "device_id": format!("0x{device:04x}"),
                    "name": name,
                })
            })
            .collect();

    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "resident_service_managed": resident_managed,
        "virtual_display_driver_installed": virtual_display_installed,
        "is_assistance": lease.is_assistance(),
        "terminal_allowed": lease.terminal_allowed(),
        "terminal_admin_allowed": lease.terminal_admin_allowed(),
        "file_access_allowed": lease.file_access(),
        "clipboard_allowed": lease.clipboard_settings().enabled,
        "window_protection_active": lease.window_protection().is_some(),
        "assist_temp_exec": lease.assist_temp_exec(),
        "assist_temp_files": lease.assist_temp_files(),
        "gpu_adapters": adapters,
    })
}

fn read_memory_info() -> Value {
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_ok() {
        json!({
            "load_pct": mem.dwMemoryLoad,
            "total_mb": mem.ullTotalPhys / (1024 * 1024),
            "available_mb": mem.ullAvailPhys / (1024 * 1024),
        })
    } else {
        json!({})
    }
}

fn read_disks() -> Vec<Value> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for bit in 0..26u32 {
        if (mask & (1 << bit)) == 0 {
            continue;
        }
        let letter = (b'A' + bit as u8) as char;
        let root = format!("{letter}:\\");
        let wide: Vec<u16> = root.encode_utf16().chain(Some(0)).collect();
        let dtype = unsafe { GetDriveTypeW(windows::core::PCWSTR(wide.as_ptr())) };
        // 3 = DRIVE_FIXED, 2 = DRIVE_REMOVABLE
        if dtype != 3 && dtype != 2 {
            continue;
        }
        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut free_total = 0u64;
        if unsafe {
            GetDiskFreeSpaceExW(
                windows::core::PCWSTR(wide.as_ptr()),
                Some(&mut free_avail),
                Some(&mut total),
                Some(&mut free_total),
            )
        }
        .is_ok()
        {
            out.push(json!({
                "drive": root,
                "kind": if dtype == 3 { "fixed" } else { "removable" },
                "total_gb": ((total as f64) / 1_073_741_824.0 * 10.0).round() / 10.0,
                "free_gb": ((free_avail as f64) / 1_073_741_824.0 * 10.0).round() / 10.0,
            }));
        }
    }
    out
}

fn read_processes() -> (Vec<Value>, HashMap<u32, String>) {
    let mut list = Vec::new();
    let mut map = HashMap::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return (list, map);
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe {
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let nul = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = OsString::from_wide(&entry.szExeFile[..nul])
                    .to_string_lossy()
                    .into_owned();
                let pid = entry.th32ProcessID;
                map.insert(pid, name.clone());
                if list.len() < 200 {
                    list.push(json!({
                        "pid": pid,
                        "ppid": entry.th32ParentProcessID,
                        "threads": entry.cntThreads,
                        "name": name,
                    }));
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    (list, map)
}

fn read_listening_tcp_ports(pid_to_name: &HashMap<u32, String>) -> Vec<Value> {
    let mut size = 0u32;
    unsafe {
        let _ = GetExtendedTcpTable(
            None,
            &mut size,
            true,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
    }
    if size == 0 || size > 4 * 1024 * 1024 {
        return Vec::new();
    }
    let padded = (size as usize).saturating_add(4096);
    let mut words = vec![0u32; padded.div_ceil(4)];
    let mut buf_len = (words.len() * 4) as u32;
    let rc = unsafe {
        GetExtendedTcpTable(
            Some(words.as_mut_ptr() as *mut _),
            &mut buf_len,
            true,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if rc != 0 {
        return Vec::new();
    }
    let table = unsafe { &*(words.as_ptr() as *const MIB_TCPTABLE_OWNER_PID) };
    let max_fit = (words.len() * 4)
        .saturating_sub(std::mem::size_of::<u32>())
        / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
    let count = (table.dwNumEntries as usize).min(max_fit).min(256);
    let rows = unsafe {
        std::slice::from_raw_parts(table.table.as_ptr() as *const MIB_TCPROW_OWNER_PID, count)
    };
    rows.iter()
        .map(|r| {
            let ip = std::net::Ipv4Addr::from(r.dwLocalAddr.to_ne_bytes());
            let port = u16::from_be((r.dwLocalPort & 0xFFFF) as u16);
            let pid = r.dwOwningPid;
            json!({
                "addr": ip.to_string(),
                "port": port,
                "pid": pid,
                "process": pid_to_name.get(&pid).cloned().unwrap_or_default(),
            })
        })
        .collect()
}

}

#[cfg(not(windows))]
mod imp {
    use crate::features::host::Lease;
    use anyhow::{Context, Result};
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::fs;
    use std::net::{Ipv4Addr, Ipv6Addr};

    pub(crate) async fn handle_system_snapshot(
        include_processes: bool,
        include_ports: bool,
        lease: Lease,
    ) -> Result<Value> {
        tokio::task::spawn_blocking(move || {
            let hostname = fs::read_to_string("/etc/hostname")
                .map(|s| s.trim().to_owned())
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| std::env::var("HOSTNAME").ok())
                .unwrap_or_default();
            let username = std::env::var("USER")
                .or_else(|_| std::env::var("LOGNAME"))
                .unwrap_or_default();
            let uptime_secs = read_uptime_secs();
            let loadavg = read_loadavg();
            let logical_cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1);
            let memory = read_meminfo();
            let screens: Vec<Value> = crate::features::host::capture::screens()
                .unwrap_or_default()
                .into_iter()
                .map(|s| {
                    json!({
                        "id": s.id,
                        "label": s.label(),
                        "width": s.width,
                        "height": s.height,
                        "fps": s.fps,
                        "dpi_scale": s.dpi_scale,
                        "primary": s.primary,
                    })
                })
                .collect();

            let mut payload = json!({
                "hostname": hostname,
                "username": username,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "uptime_secs": uptime_secs,
                "loadavg": loadavg,
                "logical_cpus": logical_cpus,
                "memory": memory,
                "screens": screens,
                "openuuyc": build_openuuyc_info(&lease),
            });
            if include_processes {
                payload["processes"] = json!(read_processes());
            }
            if include_ports {
                payload["listening_tcp_ports"] = json!(read_listening_tcp_ports());
            }
            Ok(payload)
        })
        .await
        .context("系统快照采集线程中断")?
    }

    pub(crate) async fn handle_openuuyc_info(lease: Lease) -> Result<Value> {
        tokio::task::spawn_blocking(move || Ok(build_openuuyc_info(&lease)))
            .await
            .context("读取 OpenUUYC 宿主信息中断")?
    }

    fn build_openuuyc_info(lease: &Lease) -> Value {
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "is_assistance": lease.is_assistance(),
            "terminal_allowed": lease.terminal_allowed(),
            "terminal_admin_allowed": lease.terminal_admin_allowed(),
            "file_access_allowed": lease.file_access(),
            "clipboard_allowed": lease.clipboard_settings().enabled,
            "window_protection_active": lease.window_protection().is_some(),
            "assist_temp_exec": lease.assist_temp_exec(),
            "assist_temp_files": lease.assist_temp_files(),
        })
    }

    fn read_uptime_secs() -> u64 {
        fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
            .map(|v| v.max(0.0) as u64)
            .unwrap_or(0)
    }

    fn read_loadavg() -> Value {
        let Ok(content) = fs::read_to_string("/proc/loadavg") else {
            return json!([]);
        };
        let vals: Vec<f64> = content
            .split_whitespace()
            .take(3)
            .filter_map(|s| s.parse::<f64>().ok())
            .collect();
        json!(vals)
    }

    fn parse_meminfo(content: &str) -> Value {
        let mut map = HashMap::<&str, u64>::new();
        for line in content.lines() {
            let Some((key, rest)) = line.split_once(':') else {
                continue;
            };
            if let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
            {
                map.insert(key.trim(), kb);
            }
        }
        let total_kb = map.get("MemTotal").copied().unwrap_or(0);
        let avail_kb = map
            .get("MemAvailable")
            .copied()
            .or_else(|| map.get("MemFree").copied())
            .unwrap_or(0);
        let load_pct = if total_kb > 0 {
            ((total_kb.saturating_sub(avail_kb) * 100) / total_kb) as u32
        } else {
            0
        };
        json!({
            "load_pct": load_pct,
            "total_mb": total_kb / 1024,
            "available_mb": avail_kb / 1024,
        })
    }

    fn read_meminfo() -> Value {
        fs::read_to_string("/proc/meminfo")
            .map(|c| parse_meminfo(&c))
            .unwrap_or_else(|_| json!({}))
    }

    fn read_processes() -> Vec<Value> {
        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut list = Vec::new();
        for entry in entries.flatten() {
            if list.len() >= 200 {
                break;
            }
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let dir = entry.path();
            let Ok(comm) = fs::read_to_string(dir.join("comm")) else {
                continue;
            };
            let cmdline = fs::read(dir.join("cmdline"))
                .ok()
                .map(|bytes| {
                    bytes
                        .split(|&b| b == 0)
                        .filter(|s| !s.is_empty())
                        .map(|s| String::from_utf8_lossy(s).into_owned())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            let (ppid, threads) = fs::read_to_string(dir.join("stat"))
                .ok()
                .and_then(|stat| {
                    let close = stat.rfind(')')?;
                    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
                    let ppid = fields.get(1)?.parse::<u32>().ok()?;
                    let threads = fields.get(17)?.parse::<u32>().ok().unwrap_or(1);
                    Some((ppid, threads))
                })
                .unwrap_or((0, 1));
            list.push(json!({
                "pid": pid,
                "ppid": ppid,
                "threads": threads,
                "name": comm.trim(),
                "cmdline": cmdline,
            }));
        }
        list
    }

    fn parse_proc_net_tcp(content: &str, ipv6: bool) -> Vec<Value> {
        let mut out = Vec::new();
        for line in content.lines().skip(1) {
            if out.len() >= 256 {
                break;
            }
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 4 || fields[3] != "0A" {
                continue;
            }
            let Some((addr_hex, port_hex)) = fields[1].split_once(':') else {
                continue;
            };
            let Ok(port) = u16::from_str_radix(port_hex, 16) else {
                continue;
            };
            let addr = if ipv6 {
                if addr_hex.len() != 32 {
                    continue;
                }
                let mut bytes = [0u8; 16];
                for chunk in 0..4 {
                    let start = chunk * 8;
                    let Ok(word) = u32::from_str_radix(&addr_hex[start..start + 8], 16) else {
                        continue;
                    };
                    bytes[chunk * 4..chunk * 4 + 4].copy_from_slice(&word.to_ne_bytes());
                }
                Ipv6Addr::from(bytes).to_string()
            } else {
                let Ok(raw) = u32::from_str_radix(addr_hex, 16) else {
                    continue;
                };
                Ipv4Addr::from(raw.to_ne_bytes()).to_string()
            };
            out.push(json!({
                "addr": addr,
                "port": port,
            }));
        }
        out
    }

    fn read_listening_tcp_ports() -> Vec<Value> {
        let mut out = Vec::new();
        if let Ok(v4) = fs::read_to_string("/proc/net/tcp") {
            out.extend(parse_proc_net_tcp(&v4, false));
        }
        if let Ok(v6) = fs::read_to_string("/proc/net/tcp6") {
            out.extend(parse_proc_net_tcp(&v6, true));
        }
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_meminfo_and_tcp_listen_rows() {
            let mem = parse_meminfo("MemTotal:       16384000 kB\nMemAvailable:    8192000 kB\n");
            assert_eq!(mem["total_mb"], 16000);
            assert_eq!(mem["available_mb"], 8000);
            assert_eq!(mem["load_pct"], 50);

            let tcp = "  sl  local_address rem_address   st\n                       0: 0100007F:1F90 00000000:0000 0A\n                       1: 0100007F:1F91 0100007F:9999 01\n";
            let rows = parse_proc_net_tcp(tcp, false);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["addr"], "127.0.0.1");
            assert_eq!(rows[0]["port"], 8080);
        }
    }
}

pub(crate) use imp::{handle_openuuyc_info, handle_system_snapshot};
