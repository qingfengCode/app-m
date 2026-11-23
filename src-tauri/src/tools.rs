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

/// `netstat -ano` 输出中的一行连接记录，TCP / UDP 统一结构（UDP 无状态列，state 为空串）
#[derive(Debug, Clone)]
pub(crate) struct NetstatRow {
    pub protocol: String,
    pub local_addr: String,
    pub port: u16,
    pub pid: u32,
    pub state: String,
}

/// 执行 `netstat -ano` 并解析出全部 TCP / UDP 连接行。
///
/// 注意：此函数会同步执行外部命令（约上百毫秒），调用方不要持有 AppState.system 锁。
pub(crate) fn netstat_rows() -> Result<Vec<NetstatRow>, String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // 不能加 -p TCP：它只显示 IPv4 的 TCP，IPv6 监听（TCPv6，如 [::]:port）会被整行过滤掉，
        // 导致"明明有监听却查不到端口"，因此取全量 -ano 输出后交给 parse_netstat_stdout 按协议前缀区分
        let output = Command::new("netstat")
            .args(["-ano"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("执行 netstat 失败: {}", e))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(parse_netstat_stdout(&stdout))
    }

    #[cfg(not(target_os = "windows"))]
    {
        Err("此功能仅支持 Windows".to_string())
    }
}

/// 解析 `netstat -ano` 的输出。
///
/// TCP 行有 5 列（协议 本地地址 远程地址 状态 PID），UDP 行只有 4 列（无状态，PID 在第 4 列）；
/// 本地地址用 `rfind(':')` 切端口以兼容 IPv6 的 `[::]:port` 写法。
fn parse_netstat_stdout(stdout: &str) -> Vec<NetstatRow> {
    let mut rows: Vec<NetstatRow> = Vec::new();

    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }

        let proto = parts[0];
        let is_tcp = proto.starts_with("TCP");
        let is_udp = proto.starts_with("UDP");
        if !is_tcp && !is_udp {
            continue;
        }
        if is_tcp && parts.len() < 5 {
            continue;
        }

        let local_addr = parts[1];
        let Some(colon) = local_addr.rfind(':') else {
            continue;
        };
        let Ok(port) = local_addr[colon + 1..].parse::<u16>() else {
            continue;
        };
        // TCP 的 PID 在最后一列（状态之后），UDP 的 PID 在第 4 列
        let pid_col = if is_tcp { parts.len() - 1 } else { 3 };
        let Ok(pid) = parts[pid_col].parse::<u32>() else {
            continue;
        };
        let state = if is_tcp {
            parts[3].to_string()
        } else {
            String::new()
        };

        rows.push(NetstatRow {
            protocol: proto.to_string(),
            local_addr: local_addr.to_string(),
            port,
            pid,
            state,
        });
    }

    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 覆盖 IPv4 / IPv6 TCP 监听、非 LISTENING 状态、UDP（无状态列）与应跳过的行
    #[test]
    fn parse_netstat_stdout_handles_tcp_udp_and_ipv6() {
        let stdout = "\
  协议  本地地址          远程地址        状态           PID\n\
  TCP    127.0.0.1:5173         0.0.0.0:0              LISTENING       1234\n\
  TCP    [::]:5173             [::]:0                 LISTENING       1234\n\
  TCP    192.168.1.5:5173      203.0.113.7:443        ESTABLISHED     1234\n\
  TCP    192.168.1.5:5174      203.0.113.7:443        CLOSE_WAIT      0\n\
  UDP    0.0.0.0:5353          *:*                                    5678\n\
  UDP    [::]:5353             *:*                                    5678\n\
\n";

        let rows = parse_netstat_stdout(stdout);
        assert_eq!(rows.len(), 6);

        assert_eq!(rows[0].protocol, "TCP");
        assert_eq!(rows[0].local_addr, "127.0.0.1:5173");
        assert_eq!(rows[0].port, 5173);
        assert_eq!(rows[0].pid, 1234);
        assert_eq!(rows[0].state, "LISTENING");

        // IPv6 监听行：端口不能被 `:5173` 之外的冒号干扰
        assert_eq!(rows[1].local_addr, "[::]:5173");
        assert_eq!(rows[1].port, 5173);
        assert_eq!(rows[1].state, "LISTENING");

        // 非 LISTENING 的 TCP 行也要保留（连接统计需要）
        assert_eq!(rows[2].state, "ESTABLISHED");
        assert_eq!(rows[3].state, "CLOSE_WAIT");

        // UDP 行 4 列布局：PID 在第 4 列、state 为空
        assert_eq!(rows[4].protocol, "UDP");
        assert_eq!(rows[4].port, 5353);
        assert_eq!(rows[4].pid, 5678);
        assert_eq!(rows[4].state, "");
        assert_eq!(rows[5].local_addr, "[::]:5353");
    }

    /// 表头、空行与畸形行都不应产生记录
    #[test]
    fn parse_netstat_stdout_skips_invalid_lines() {
        let stdout = "\
Active Connections\n\
\n\
  TCP    0.0.0.0:0    0.0.0.0:0\n\
  TCP    no-port-here    0.0.0.0:0    LISTENING    1\n\
  ICMP    1.2.3.4    5.6.7.8    9\n";
        assert!(parse_netstat_stdout(stdout).is_empty());
    }
}

#[tauri::command(async)]
pub fn tool_find_port(
    state: State<'_, AppState>,
    port: u16,
) -> Result<CommandResult<Vec<PortMapping>>, String> {
    let rows = match netstat_rows() {
        Ok(r) => r,
        // 非 Windows 或 netstat 执行失败属于业务层面的不可用，沿用中文提示下发前端
        Err(e) => return Ok(CommandResult::error(e)),
    };

    let mut sys = state.system.lock().unwrap();
    sys.refresh_processes(ProcessesToUpdate::All, true);

    let mut results: Vec<PortMapping> = Vec::new();
    for row in rows {
        // 端口占用查询沿用只看 TCP 的口径，UDP 无"监听/占用"语义不参与判断
        if !row.protocol.starts_with("TCP") || row.port != port {
            continue;
        }

        let process_name = sys
            .process(Pid::from_u32(row.pid))
            .map(|p| p.name().to_string_lossy().to_string())
            .unwrap_or_else(|| "未知".to_string());

        results.push(PortMapping {
            protocol: row.protocol,
            local_addr: row.local_addr,
            port: row.port,
            pid: row.pid,
            process_name,
            state: row.state,
        });
    }

    Ok(CommandResult::success(results))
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
