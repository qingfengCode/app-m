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

/// 读取 hosts 文件正文。带 UTF-8 BOM 的文件里 BOM 会粘在首行行首：不清掉的话
/// `#` 开头的首行不被当成注释，保存时整行丢失
fn read_hosts_file(path: &str) -> Result<String, String> {
    let content = fs::read_to_string(path).map_err(|e| format!("读取 hosts 文件失败: {}", e))?;
    Ok(content
        .strip_prefix('\u{feff}')
        .unwrap_or(&content)
        .to_string())
}

#[tauri::command(async)]
pub fn tool_read_hosts() -> Result<CommandResult<Vec<HostsEntry>>, String> {
    let path = get_hosts_path();

    if !std::path::Path::new(&path).exists() {
        return Ok(CommandResult::success(vec![]));
    }

    let content = read_hosts_file(&path)?;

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

/// 校验并规范化一条待写入的条目：去掉首尾空白，多个主机名之间统一成单个空格。
///
/// 条目是按 `"{ip} {host}"` 拼行的，里面夹一个换行就等于往系统文件里多写一行，
/// 所以控制字符一律拒绝；IP 中间也不能有空白（那是两条记录挤在了一格输入里）
fn normalize_hosts_entry(entry: &HostsEntryParams) -> Result<(String, String), String> {
    if entry
        .ip
        .chars()
        .chain(entry.host.chars())
        .any(char::is_control)
    {
        return Err(format!(
            "条目「{:?} {:?}」含有换行等控制字符，请检查输入",
            entry.ip, entry.host
        ));
    }
    let ip = entry.ip.trim();
    let hosts: Vec<&str> = entry.host.split_whitespace().collect();
    if ip.is_empty() || hosts.is_empty() {
        return Err("IP 和主机名都不能为空".to_string());
    }
    if ip.split_whitespace().count() != 1 {
        return Err(format!("IP 地址「{}」中间不能有空格", ip));
    }
    Ok((ip.to_string(), hosts.join(" ")))
}

/// 注释内容（`#` 之后的部分）与一条条目是否是同一行。
///
/// 两边都按空白切分再比：原文件常用制表符或多个空格对齐（Windows 自带的 hosts 就是），
/// 而解析出的主机名是用单个空格重新拼接的，逐字符比较永远对不上
fn is_same_entry(body: &str, ip: &str, host: &str) -> bool {
    body.split_whitespace()
        .eq(std::iter::once(ip).chain(host.split_whitespace()))
}

/// 按条目列表生成 hosts 文件全文：原有的注释与空行留在前面，其后是全部条目。
///
/// 被注释掉的条目（如 `# 127.0.0.1 example.com`）在界面上也是一条（禁用状态），
/// 保存时由列表重新生成，原文件里对应的注释行必须被认出来摘掉，否则每保存一次就多一条重复
fn build_hosts_content(original: &str, entries: &[(String, String, bool)]) -> String {
    // 沿用原文件的换行风格：Windows 自带的 hosts 是 CRLF，不该因为保存一次全文变成 LF
    let newline = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut comment_lines: Vec<&str> = Vec::new();
    for line in original.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            comment_lines.push(line);
        } else if trimmed.starts_with('#') {
            let body = trimmed.trim_start_matches('#');
            let listed = entries
                .iter()
                .any(|(ip, host, _)| is_same_entry(body, ip, host));
            if !listed {
                comment_lines.push(line);
            }
        }
    }

    let mut new_content = String::new();
    for line in &comment_lines {
        new_content.push_str(line);
        new_content.push_str(newline);
    }

    if !comment_lines.is_empty() {
        new_content.push_str(newline);
    }

    for (ip, host, enabled) in entries {
        if *enabled {
            new_content.push_str(&format!("{} {}{}", ip, host, newline));
        } else {
            new_content.push_str(&format!("# {} {}{}", ip, host, newline));
        }
    }

    new_content
}

#[tauri::command(async)]
pub fn tool_write_hosts(params: WriteHostsParams) -> Result<CommandResult<String>, String> {
    let path = get_hosts_path();

    // 条目先逐条校验并规范化：有一项不合法就整次不写，原文件不动
    let entries: Vec<(String, String, bool)> = match params
        .entries
        .iter()
        .map(|entry| normalize_hosts_entry(entry).map(|(ip, host)| (ip, host, entry.enabled)))
        .collect()
    {
        Ok(entries) => entries,
        Err(msg) => return Ok(CommandResult::error(msg)),
    };

    let original = if std::path::Path::new(&path).exists() {
        read_hosts_file(&path)?
    } else {
        String::new()
    };

    if !original.is_empty() {
        let backup_path = format!("{}.app-m.bak", path);
        let _ = fs::write(&backup_path, &original);
    }

    let new_content = build_hosts_content(&original, &entries);

    fs::write(&path, new_content)
        .map_err(|e| format!("写入 hosts 文件失败: {}，可能需要管理员权限运行本程序", e))?;

    Ok(CommandResult::success("hosts 文件已更新".to_string()))
}

#[tauri::command(async)]
pub fn tool_flush_dns() -> Result<CommandResult<String>, String> {
    #[cfg(target_os = "windows")]
    {
        use crate::commands::decode_process_output;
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
                    let stderr = decode_process_output(&o.stderr);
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

#[cfg(test)]
mod hosts_tests {
    use super::{build_hosts_content, normalize_hosts_entry, HostsEntryParams};

    fn entry(ip: &str, host: &str) -> HostsEntryParams {
        HostsEntryParams {
            ip: ip.to_string(),
            host: host.to_string(),
            enabled: false,
        }
    }

    /// Windows 自带的 hosts 用制表符对齐。被注释的条目在界面上也是一条，保存时由列表重新生成：
    /// 原文件里那一行必须被认出来摘掉——此前逐字符比较对不上，每保存一次就多一条重复
    #[test]
    fn tab_aligned_commented_entries_are_replaced_not_duplicated() {
        let original = "# Copyright (c) Microsoft Corp.\r\n#\t127.0.0.1       localhost\r\n#\t::1             localhost\r\n10.0.0.1\tsrv1\tsrv2\r\n";
        let entries = [
            ("127.0.0.1".to_string(), "localhost".to_string(), false),
            ("::1".to_string(), "localhost".to_string(), true),
            ("10.0.0.1".to_string(), "srv1 srv2".to_string(), true),
        ];

        let content = build_hosts_content(original, &entries);

        // 无关注释保留，换行风格沿用原文件的 CRLF
        assert!(content.starts_with("# Copyright (c) Microsoft Corp.\r\n"));
        assert!(content.contains("# 127.0.0.1 localhost\r\n"), "{content}");
        assert!(content.contains("::1 localhost\r\n"), "{content}");
        assert_eq!(content.matches("localhost").count(), 2, "{content}");
        // 制表符写法的旧行不再留下，多个主机名规范成单空格分隔
        assert!(content.contains("10.0.0.1 srv1 srv2\r\n"), "{content}");
        assert_eq!(content.matches("srv1").count(), 1, "{content}");
    }

    /// 与列表无关的注释——包括长得像条目的——不能因为保存而丢失
    #[test]
    fn unrelated_comment_lines_are_kept() {
        let original =
            "# 102.54.94.97 rhino.acme.com # source server\n# plain note\n\n127.0.0.1 old\n";
        let entries: Vec<(String, String, bool)> =
            vec![("10.0.0.1".to_string(), "new".to_string(), true)];

        let content = build_hosts_content(original, &entries);

        assert_eq!(
            content,
            "# 102.54.94.97 rhino.acme.com # source server\n# plain note\n\n\n10.0.0.1 new\n"
        );
    }

    /// 条目里夹一个换行等于往系统文件里多写一行，必须在写盘之前拦下；
    /// 首尾空白与主机名之间的多余空格则顺手规范掉
    #[test]
    fn entries_are_normalized_and_line_injection_is_rejected() {
        let (ip, host) = normalize_hosts_entry(&entry("  127.0.0.1 ", "  foo   bar ")).unwrap();
        assert_eq!(ip, "127.0.0.1");
        assert_eq!(host, "foo bar");

        assert!(normalize_hosts_entry(&entry("127.0.0.1\n10.0.0.1", "evil")).is_err());
        assert!(normalize_hosts_entry(&entry("127.0.0.1", "evil\n10.0.0.5 x")).is_err());
        assert!(normalize_hosts_entry(&entry("127.0.0.1 10.0.0.2", "foo")).is_err());
        assert!(normalize_hosts_entry(&entry("   ", "foo")).is_err());
        assert!(normalize_hosts_entry(&entry("127.0.0.1", "  ")).is_err());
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
    // 结束进程树是递归的，而且本程序一退出，Job Object 里由它启动的应用会全部随之结束：
    // 对自身下手等于把 App-M 连同它管理的所有应用一起带走
    if pid == std::process::id() {
        return Ok(CommandResult::error(
            "不能终止 App-M 自身的进程（会连带关闭由它启动的所有应用）".to_string(),
        ));
    }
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
