//! 系统工具箱：hosts 文件管理、DNS 缓存刷新、进程 / 端口查询与结束进程。

use crate::commands::{kill_tree, CREATE_NO_WINDOW};
use crate::models::{AppState, CommandResult};
use serde::{Deserialize, Serialize};
use std::fs;
use std::process::Command;
use sysinfo::{Pid, ProcessesToUpdate};
use tauri::State;

/// hosts 文件中的一条记录（含被注释掉的条目）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostsEntry {
    pub ip: String,
    pub host: String,
    pub enabled: bool,
    pub original_line: String,
    pub line_number: usize,
}

fn get_hosts_path() -> String {
    #[cfg(target_os = "windows")]
    {
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        format!("{}\\System32\\drivers\\etc\\hosts", system_root)
    }
    #[cfg(not(target_os = "windows"))]
    {
        "/etc/hosts".to_string()
    }
}

#[tauri::command(async)]
pub fn tool_read_hosts() -> Result<CommandResult<Vec<HostsEntry>>, String> {
    let path = get_hosts_path();

    if !std::path::Path::new(&path).exists() {
        return Ok(CommandResult::success(vec![]));
    }

    let content = fs::read_to_string(&path).map_err(|e| format!("读取 hosts 文件失败: {}", e))?;

    let mut entries: Vec<HostsEntry> = Vec::new();
    for (i, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // 被注释的 hosts 条目（如 `# 127.0.0.1 example.com`）按禁用状态解析，保证 UI 可见
        if trimmed.starts_with('#') {
            let body = trimmed.trim_start_matches('#').trim();
            if is_commented_hosts_entry(body) {
                let parts: Vec<&str> = body.split_whitespace().collect();
                if parts.len() >= 2 {
                    entries.push(HostsEntry {
                        ip: parts[0].to_string(),
                        host: parts[1..].join(" "),
                        enabled: false,
                        original_line: line.to_string(),
                        line_number: i + 1,
                    });
                }
            }
            continue;
        }

        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 2 {
            entries.push(HostsEntry {
                ip: parts[0].to_string(),
                host: parts[1..].join(" "),
                enabled: true,
                original_line: line.to_string(),
                line_number: i + 1,
            });
        }
    }

    Ok(CommandResult::success(entries))
}

/// 判断注释内容是否为「被注释的 hosts 条目」（首段形如 IP 地址、后跟主机名）
fn is_commented_hosts_entry(body: &str) -> bool {
    let mut parts = body.split_whitespace();
    match parts.next() {
        Some(first) => {
            let ip_like = !first.is_empty()
                && first
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.' || c == ':');
            ip_like && parts.next().is_some()
        }
        None => false,
    }
}

#[derive(Debug, Deserialize)]
pub struct WriteHostsParams {
    pub entries: Vec<HostsEntryParams>,
}

#[derive(Debug, Deserialize)]
pub struct HostsEntryParams {
    pub ip: String,
    pub host: String,
    pub enabled: bool,
}

#[tauri::command(async)]
pub fn tool_write_hosts(params: WriteHostsParams) -> Result<CommandResult<String>, String> {
    let path = get_hosts_path();

    let original = if std::path::Path::new(&path).exists() {
        fs::read_to_string(&path).map_err(|e| format!("读取 hosts 文件失败: {}", e))?
    } else {
        String::new()
    };

    if !original.is_empty() {
        let backup_path = format!("{}.app-m.bak", path);
        let _ = fs::write(&backup_path, &original);
    }

    // 当前条目（含禁用）的键，用于剔除文件中对应的旧注释行，避免禁用条目重复累积
    let managed_keys: Vec<(String, String)> = params
        .entries
        .iter()
        .map(|e| (e.ip.clone(), e.host.clone()))
        .collect();

    let mut comment_lines: Vec<String> = Vec::new();
    for line in original.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            comment_lines.push(line.to_string());
        } else if trimmed.starts_with('#') {
            let body = trimmed.trim_start_matches('#').trim();
            let is_managed = managed_keys
                .iter()
                .any(|(ip, host)| body == format!("{} {}", ip, host));
            if !is_managed {
                comment_lines.push(line.to_string());
            }
        }
    }

    let mut new_content = String::new();

    for comment in &comment_lines {
        new_content.push_str(comment);
        new_content.push('\n');
    }

    if !comment_lines.is_empty() {
        new_content.push('\n');
    }

    for entry in &params.entries {
        let line = if entry.enabled {
            format!("{} {}\n", entry.ip, entry.host)
        } else {
            format!("# {} {}\n", entry.ip, entry.host)
        };
        new_content.push_str(&line);
    }

    fs::write(&path, new_content)
        .map_err(|e| format!("写入 hosts 文件失败: {}，可能需要管理员权限运行本程序", e))?;

    Ok(CommandResult::success("hosts 文件已更新".to_string()))
}

#[tauri::command(async)]
pub fn tool_flush_dns() -> Result<CommandResult<String>, String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let output = Command::new("ipconfig")
            .args(["/flushdns"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        match output {
            Ok(o) => {
                if o.status.success() {
                    Ok(CommandResult::success("DNS 缓存已刷新".to_string()))
                } else {
                    let stderr = String::from_utf8_lossy(&o.stderr);
                    Ok(CommandResult::error(format!("刷新 DNS 失败: {}", stderr)))
                }
            }
            Err(e) => Ok(CommandResult::error(format!("执行 ipconfig 失败: {}", e))),
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        Ok(CommandResult::error("此功能仅支持 Windows"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessItem {
    pub pid: u32,
    pub name: String,
    pub cpu_usage: f32,
    pub memory_bytes: u64,
    pub memory_mb: f64,
}

#[tauri::command(async)]
pub fn tool_find_process(
    state: State<'_, AppState>,
    keyword: String,
) -> Result<CommandResult<Vec<ProcessItem>>, String> {
    if keyword.is_empty() {
        return Ok(CommandResult::success(vec![]));
    }
    let mut sys = state.system.lock().unwrap();
    sys.refresh_processes(ProcessesToUpdate::All, true);

    let kw = keyword.to_lowercase();
    let mut results: Vec<ProcessItem> = sys
        .processes()
        .iter()
        .filter(|(_, p)| p.name().to_string_lossy().to_lowercase().contains(&kw))
        .map(|(pid, p)| {
            let mem = p.memory();
            ProcessItem {
                pid: pid.as_u32(),
                name: p.name().to_string_lossy().to_string(),
                cpu_usage: (p.cpu_usage() * 100.0).round() / 100.0,
                memory_bytes: mem,
                memory_mb: (mem as f64 / 1024.0 / 1024.0 * 100.0).round() / 100.0,
            }
        })
        .collect();

    results.sort_by(|a, b| {
        b.cpu_usage
            .partial_cmp(&a.cpu_usage)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(CommandResult::success(results))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortMapping {
    pub protocol: String,
    pub local_addr: String,
    pub port: u16,
    pub pid: u32,
    pub process_name: String,
    pub state: String,
}

#[tauri::command(async)]
pub fn tool_find_port(
    state: State<'_, AppState>,
    port: u16,
) -> Result<CommandResult<Vec<PortMapping>>, String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // 不能用 -p TCP：它只显示 IPv4 的 TCP，IPv6 监听（TCPv6，如 [::]:port）会被整行过滤掉，
        // 导致"明明有监听却查不到端口"。改为全量 -ano 输出后按协议列过滤 TCP/TCPv6。
        let output = Command::new("netstat")
            .args(["-ano"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        let output = match output {
            Ok(o) => o,
            Err(e) => return Ok(CommandResult::error(format!("执行 netstat 失败: {}", e))),
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut results: Vec<PortMapping> = Vec::new();

        let mut sys = state.system.lock().unwrap();
        sys.refresh_processes(ProcessesToUpdate::All, true);

        for line in stdout.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 5 {
                continue;
            }

            let proto = parts[0];
            if !proto.starts_with("TCP") {
                continue;
            }

            let local_addr = parts[1];
            if let Some(addr_port) = local_addr.rfind(':') {
                let p: u16 = match local_addr[addr_port + 1..].parse() {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if p != port {
                    continue;
                }

                let pid: u32 = match parts[parts.len() - 1].parse() {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                let conn_state = if parts.len() >= 5 {
                    parts[3].to_string()
                } else {
                    String::new()
                };

                let process_name = sys
                    .process(Pid::from_u32(pid))
                    .map(|p| p.name().to_string_lossy().to_string())
                    .unwrap_or_else(|| "未知".to_string());

                results.push(PortMapping {
                    protocol: proto.to_string(),
                    local_addr: local_addr.to_string(),
                    port: p,
                    pid,
                    process_name,
                    state: conn_state,
                });
            }
        }

        Ok(CommandResult::success(results))
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (state, port);
        Ok(CommandResult::error("此功能仅支持 Windows"))
    }
}

#[tauri::command(async)]
pub fn tool_kill_pid(pid: u32) -> Result<CommandResult<String>, String> {
    let killed = kill_tree(pid);
    if killed {
        Ok(CommandResult::success(format!("进程 {} 已终止", pid)))
    } else {
        Ok(CommandResult::error(format!(
            "终止进程 {} 失败，可能进程不存在或权限不足",
            pid
        )))
    }
}
