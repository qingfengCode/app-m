//! Tauri 命令层：应用的增删改查、进程生命周期、配置读写与日志读取。
//!
//! ## 错误返回约定
//!
//! 命令统一返回 `Result<CommandResult<T>, String>`，两类失败分工如下：
//!
//! - **可预期的业务失败**（参数校验不通过、应用正在运行、应用不存在等）：
//!   返回 `Ok(CommandResult::error("面向用户的中文说明"))`，
//!   前端通过 `res.code !== 0` 分支处理并用 `msg` 提示用户。
//! - **意外的基础设施失败**（文件读写失败、JSON 解析失败、端口占用等）：
//!   返回 `Err(String)`，前端走 catch 分支。
//!
//! 业务失败不要写成 `Err`：那样前端只能显示兜底文案，用户看不到具体原因。
//! 当前实现里命令返回值只有上述两种写法，内部辅助函数（如 validate_probe_config）
//! 可以用 `Result<(), String>` 传递消息，由调用方转成 `CommandResult::error`。
use crate::models::{
    now_ts, AddAppParams, AppConfig, AppInstance, AppProcessEntry, AppRuntimeInfo, AppState,
    AppType, BatchStartResult, CommandResult, ConnectionStat, LogEntry, LogSink, MetricPoint,
    PersistData, ReadyCheckKind, StartFailure, StaticServerConfig, SystemInfo, UpdateAppParams,
    UpdateSortOrderParams, MAX_LOGS,
};
use crate::monitor::{collect_tree, wait_ready};
use crate::static_server;
use crate::tools::{self, PortMapping};
use notify::{
    Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessesToUpdate};
use tauri::AppHandle;
use tauri::Manager;
use tauri::State;

/// 发送停止信号后，等待进程退出的超时秒数；超时后恢复可操作状态并提示
pub(crate) const CLOSE_TIMEOUT_SECS: i64 = 15;

/// Windows CREATE_NO_WINDOW：调用外部命令（taskkill / ipconfig / netstat 等）时不弹控制台窗口
#[cfg(target_os = "windows")]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn get_data_file_path(state: &State<'_, AppState>) -> String {
    let dir = state.app_data_dir.lock().unwrap().clone();
    std::path::Path::new(&dir)
        .join("apps.json")
        .to_string_lossy()
        .to_string()
}

/// 追加写入错误日志（release 版无控制台，写文件才能排查问题）
pub(crate) fn log_error(state: &State<'_, AppState>, msg: &str) {
    let dir = state.app_data_dir.lock().unwrap().clone();
    let path = std::path::Path::new(&dir).join("error.log");
    let line = format!("[{}] {}\n", now_ts(), msg);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

pub(crate) fn save_apps_to_disk(state: &State<'_, AppState>) {
    let dir = state.app_data_dir.lock().unwrap().clone();
    let path = std::path::Path::new(&dir).join("apps.json");
    let tmp_path = std::path::Path::new(&dir).join("apps.json.tmp");
    let apps = state.apps.lock().unwrap();
    let mut instances: Vec<AppInstance> = apps
        .values()
        .map(|i| {
            let mut inst = i.clone();
            inst.process_info = None;
            inst
        })
        .collect();
    instances.sort_by_key(|a| a.config.sort_order);
    let data = PersistData { apps: instances };
    match serde_json::to_string_pretty(&data) {
        Ok(json) => {
            // 先写临时文件再原子替换：避免进程被强杀时留下损坏的 apps.json
            if let Err(e) = fs::write(&tmp_path, json) {
                log_error(state, &format!("写入临时配置失败: {}", e));
            } else if let Err(e) = fs::rename(&tmp_path, &path) {
                log_error(state, &format!("替换配置文件失败: {}", e));
            }
        }
        Err(e) => {
            log_error(state, &format!("序列化配置失败: {}", e));
        }
    }
}

/// 重置实例的运行相关状态（config 与 exit_reason 由调用方按语义设置）
pub(crate) fn reset_instance_running_state(instance: &mut AppInstance) {
    instance.running = false;
    instance.pid = None;
    instance.start_time = None;
    instance.wrapper_pid = None;
    instance.wrapper_start_time = None;
    instance.ready = false;
    instance.process_info = None;
    instance.started_at = None;
    instance.stopping = false;
    instance.stop_requested_at = None;
}

/// 新建一个应用的日志接收器（内存缓冲 + 文件落盘），并从日志文件回填历史，
/// 这样程序重启后仍能看到上次的日志
fn make_log_sink(state: &State<'_, AppState>, config: &AppConfig) -> Arc<Mutex<LogSink>> {
    let path = state.log_file_path(config);
    let entries = crate::models::read_tail_entries(&path, MAX_LOGS);
    Arc::new(Mutex::new(LogSink::new(entries, Some(path))))
}

pub(crate) fn push_to_buffer(
    log_buffers: &Mutex<HashMap<String, Arc<Mutex<LogSink>>>>,
    app_id: &str,
    level: &str,
    content: &str,
) {
    let buffers = log_buffers.lock().unwrap();
    if let Some(buf) = buffers.get(app_id) {
        buf.lock().unwrap().push(level, content);
    }
}

/// 校验就绪 / 健康探测配置：选了探测方式却没填目标时直接拒绝，
/// 否则后端会静默不探测，界面永远停在"启动中"、健康检查也形同虚设
fn validate_probe_config(
    ready_check: &ReadyCheckKind,
    ready_value: Option<&str>,
    health_check: &ReadyCheckKind,
    health_value: Option<&str>,
) -> Result<(), String> {
    if *ready_check != ReadyCheckKind::None
        && ready_value.map(|v| v.trim().is_empty()).unwrap_or(true)
    {
        return Err("已启用就绪探测，请填写探测目标（端口 / 网址 / 日志关键字）".to_string());
    }
    if *health_check != ReadyCheckKind::None
        && health_value.map(|v| v.trim().is_empty()).unwrap_or(true)
    {
        return Err("已启用健康检查，请填写检查目标（端口 / 网址）".to_string());
    }
    if *health_check == ReadyCheckKind::Log {
        return Err("健康检查不支持日志关键字，请改用 TCP 或 HTTP".to_string());
    }
    Ok(())
}

/// 批量 / 自启动的启动计划项：在锁内把配置快照出来，
/// 之后在锁外做启动与就绪等待
struct StartPlan {
    id: String,
    app_type: AppType,
    delay_seconds: u32,
    static_server: Option<StaticServerConfig>,
    ready_check: ReadyCheckKind,
    ready_check_value: Option<String>,
    ready_timeout_secs: u32,
}

/// 逐行读取子进程输出并写入日志缓冲。
///
/// 用 `read_until` + `from_utf8_lossy` 而不是 `lines().flatten()`：
/// `lines()` 遇到非法 UTF-8 会产出 `Err`，`flatten()` 跳过错误后会继续读取，
/// 一旦子进程持续输出坏字节就会空转；这里按字节读，坏字节替换为占位符，
/// 既不丢后续日志，也只会在真正的 I/O 错误时退出线程。
fn pipe_output_to_log<R: std::io::Read + Send + 'static>(
    reader: R,
    log_buf: Arc<Mutex<LogSink>>,
    level: &'static str,
) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut buf: Vec<u8> = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let line = line.trim_end_matches(['\r', '\n']);
                    log_buf.lock().unwrap().push(level, line);
                }
                Err(e) => {
                    log_buf
                        .lock()
                        .unwrap()
                        .push("error", &format!("读取进程输出失败: {}", e));
                    break;
                }
            }
        }
    });
}

fn build_command(instance: &AppInstance) -> Command {
    let mut cmd = if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.args(["/C", &instance.config.command]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", &instance.config.command]);
        c
    };

    if let Some(ref work_dir) = instance.config.work_dir {
        if !work_dir.is_empty() {
            cmd.current_dir(work_dir);
        }
    }

    if let Some(ref env_vars) = instance.config.env_vars {
        for (key, value) in env_vars {
            cmd.env(key, value);
        }
    }

    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }

    cmd
}

/// 控制台宿主进程：由系统为命令行程序拉起，不代表用户启动的应用
#[cfg(target_os = "windows")]
fn is_console_host(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name.eq_ignore_ascii_case("conhost.exe") || name.eq_ignore_ascii_case("openconsole.exe")
}

/// Windows 下 `cmd /C <command>` 会先启动 cmd.exe 再派生子进程，
/// 监控到的进程其实是 cmd 包装进程。这里轮询解析出真实的子进程 PID（取树中最深的叶子）。
#[cfg(target_os = "windows")]
fn resolve_real_process(root_pid: u32) -> u32 {
    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut system = sysinfo::System::new();
    let mut best = root_pid;
    let mut best_depth = 0;
    let mut stable = 0;
    let mut last_leaf = root_pid;

    while Instant::now() < deadline {
        system.refresh_processes(ProcessesToUpdate::All, true);

        // 从 root 向下走到最深的子进程
        let mut cur = root_pid;
        let mut depth = 0;
        loop {
            let root_ref = Pid::from_u32(cur);
            let mut children: Vec<u32> = system
                .processes()
                .values()
                .filter(|p| p.parent() == Some(root_ref))
                // cmd.exe 会额外拉起的控制台宿主不是用户启动的应用，
                // 否则会把它当成"真实进程"记录并在关闭时误操作
                .filter(|p| !is_console_host(p.name()))
                .map(|p| p.pid().as_u32())
                .collect();
            if children.is_empty() {
                break;
            }
            // 多个子进程时取 PID 最大的（较晚创建的）
            children.sort_unstable();
            cur = *children.last().unwrap();
            depth += 1;
            if depth > 10 {
                break;
            }
        }

        if depth > best_depth {
            best_depth = depth;
            best = cur;
        }

        if depth >= 1 {
            if cur == last_leaf {
                stable += 1;
                if stable >= 2 {
                    break;
                }
            } else {
                stable = 0;
                last_leaf = cur;
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    if best_depth >= 1 {
        best
    } else {
        root_pid
    }
}

#[cfg(not(target_os = "windows"))]
fn resolve_real_process(root_pid: u32) -> u32 {
    root_pid
}

/// 启动进程并登记跟踪信息。
///
/// 返回 `None` 表示启动成功；`Some(错误原因)` 表示 spawn 失败（如命令或工作目录不存在），
/// 同时失败原因会写入 `instance.exit_reason`，让卡片横幅与启动弹窗都能直接看到。
fn spawn_and_track(
    instance: &mut AppInstance,
    tag: &str,
    children: &Mutex<HashMap<String, std::process::Child>>,
    log_buffers: &Mutex<HashMap<String, Arc<Mutex<LogSink>>>>,
    job_object: &crate::job_object::JobObject,
    error_log_dir: &std::path::Path,
) -> Option<String> {
    let mut cmd = build_command(instance);
    let app_id = instance.config.id.clone();
    match cmd.spawn() {
        Ok(mut child) => {
            let pid = child.id();
            let real_pid = resolve_real_process(pid);
            let now = now_ts();
            instance.pid = Some(real_pid);
            instance.start_time = process_start_time(real_pid);
            // 包装进程是进程树的根，存活判定与资源聚合以它为准
            instance.wrapper_pid = Some(pid);
            instance.wrapper_start_time = process_start_time(pid);
            // 配置了就绪探测时先标记未就绪，由后台任务探测通过后置为已就绪
            instance.ready = instance.config.ready_check == ReadyCheckKind::None;
            instance.running = true;
            instance.process_info = None;
            instance.started_at = Some(now);
            instance.exit_reason = None;
            instance.manual_stop = false;
            instance.stopping = false;
            instance.stop_requested_at = None;

            if let Err(e) = job_object.assign_process(&mut child) {
                crate::models::append_error_log(
                    error_log_dir,
                    &format!("无法将进程 {} 分配到 Job Object: {}", pid, e),
                );
            }

            let log_msg = if tag.is_empty() {
                if real_pid != pid {
                    format!("启动成功，PID: {}（包装进程 {}）", real_pid, pid)
                } else {
                    format!("启动成功，PID: {}", pid)
                }
            } else if real_pid != pid {
                format!("{}启动成功，PID: {}（包装进程 {}）", tag, real_pid, pid)
            } else {
                format!("{}启动成功，PID: {}", tag, pid)
            };
            push_to_buffer(log_buffers, &app_id, "info", &log_msg);

            if let Some(stdout) = child.stdout.take() {
                let buf = log_buffers.lock().unwrap().get(&app_id).cloned();
                if let Some(log_buf) = buf {
                    pipe_output_to_log(stdout, log_buf, "info");
                }
            }

            if let Some(stderr) = child.stderr.take() {
                let buf = log_buffers.lock().unwrap().get(&app_id).cloned();
                if let Some(log_buf) = buf {
                    pipe_output_to_log(stderr, log_buf, "error");
                }
            }

            children.lock().unwrap().insert(app_id, child);
            None
        }
        Err(e) => {
            let msg = format!("{}启动失败: {}", tag, e);
            push_to_buffer(log_buffers, &app_id, "error", &msg);
            // 落到实例上：卡片横幅（!running && exit_reason）直接展示失败原因
            instance.exit_reason = Some(format!("启动失败: {}", e));
            Some(e.to_string())
        }
    }
}

/// 在持有 apps 锁时调用会导致 resolve_real_process 最长阻塞 1.5 秒，
/// 阻塞所有其他命令（含 UI 轮询）。此函数将实例移出 map 后在锁外执行 spawn，
/// 完成后写回，避免长阻塞。
///
/// 返回值与 [`spawn_and_track`] 一致：`None` 成功，`Some(错误原因)` 失败。
pub(crate) fn spawn_and_track_unlocked(
    state: &State<'_, AppState>,
    id: &str,
    tag: &str,
) -> Option<String> {
    let mut instance = {
        let mut apps = state.apps.lock().unwrap();
        match apps.remove(id) {
            Some(inst) => inst,
            None => return Some("应用不存在".to_string()),
        }
    };
    let error_log_dir = state.data_dir();
    let err = spawn_and_track(
        &mut instance,
        tag,
        &state.children,
        &state.log_buffers,
        &state.job_object,
        &error_log_dir,
    );
    state.apps.lock().unwrap().insert(id.to_string(), instance);
    err
}

/// 启动静态服务器并回写实例状态（running / ready / server_port / started_at）。
///
/// 是单个启动、重启、批量启动与随管理器启动四条路径的共用实现。
/// 成功日志文案 `success_tpl` 中的 `{port}` 会被实际端口替换；失败日志为 `{fail_prefix}: {错误}`。
/// 返回实际监听端口。
async fn launch_static_server(
    state: &State<'_, AppState>,
    id: &str,
    sc: &StaticServerConfig,
    success_tpl: &str,
    fail_prefix: &str,
) -> Result<u16, String> {
    match static_server::start_static_server(sc, state.data_dir()).await {
        Ok(abort_handle) => {
            state
                .running_servers
                .lock()
                .unwrap()
                .insert(id.to_string(), abort_handle);
            let mut apps = state.apps.lock().unwrap();
            if let Some(inst) = apps.get_mut(id) {
                inst.running = true;
                inst.ready = true;
                inst.server_port = Some(sc.port);
                inst.started_at = Some(now_ts());
                push_to_buffer(
                    &state.log_buffers,
                    id,
                    "info",
                    &success_tpl.replace("{port}", &sc.port.to_string()),
                );
            }
            Ok(sc.port)
        }
        Err(e) => {
            // 实例可能已被并发删除；存在才写日志
            let mut apps = state.apps.lock().unwrap();
            if apps.get_mut(id).is_some() {
                push_to_buffer(
                    &state.log_buffers,
                    id,
                    "error",
                    &format!("{}: {}", fail_prefix, e),
                );
            }
            Err(e.to_string())
        }
    }
}

pub fn kill_tree(pid: u32) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let output = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match output {
            Ok(o) => o.status.success(),
            Err(_) => false,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let output = Command::new("kill").args(["-9", &pid.to_string()]).output();
        match output {
            Ok(o) => o.status.success(),
            Err(_) => false,
        }
    }
}

/// 仅终止单个进程（不递归树杀）：
/// Windows 下等价于 Task Manager 的"结束进程"，Unix 下发送 SIGTERM 优雅退出
fn kill_process(pid: u32) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let output = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match output {
            Ok(o) => o.status.success(),
            Err(_) => false,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let output = Command::new("kill").args([&pid.to_string()]).output();
        match output {
            Ok(o) => o.status.success(),
            Err(_) => false,
        }
    }
}

/// 优雅关闭：向进程发送关闭信号（不强制）
/// Windows 下 taskkill 不带 /F 会向进程窗口发送 WM_CLOSE；Unix 下 kill 发送 SIGTERM
fn kill_gracefully(pid: u32, expected_start_time: Option<u64>) -> bool {
    // 该 PID 已不再指向记录的进程（可能被系统回收）时放弃操作
    if !pid_identity_matches(pid, expected_start_time) {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let output = Command::new("taskkill")
            .args(["/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match output {
            Ok(o) => o.status.success(),
            Err(_) => false,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let output = Command::new("kill").args([&pid.to_string()]).output();
        match output {
            Ok(o) => o.status.success(),
            Err(_) => false,
        }
    }
}

/// 判断指定 PID 的进程是否仍然存活
fn is_process_alive(pid: u32) -> bool {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(pid)]), false);
    sys.process(Pid::from_u32(pid)).is_some()
}

/// 校验进程快照与记录的创建时间是否指向同一个进程。
///
/// Windows 会回收并重新分配 PID。只判断"这个 PID 上还有进程在跑"会把无关进程
/// 误认成待关闭的应用——包括本程序自己的 WebView2 子进程（`msedgewebview2.exe`）。
/// 一旦对它执行 `taskkill /F /T`，WebView2 进程组会被整棵杀掉，而父进程
/// app-m.exe 仍然存活，窗口就会永久黑屏且无法自行恢复。
pub(crate) fn process_identity_matches(
    process: &sysinfo::Process,
    expected_start_time: Option<u64>,
) -> bool {
    // 旧版本配置没有记录创建时间，无法确认身份，一律按不匹配处理
    matches!(expected_start_time, Some(expected) if process.start_time() == expected)
}

/// 查询进程创建时间（Unix 秒），记录身份供后续校验
pub(crate) fn process_start_time(pid: u32) -> Option<u64> {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(pid)]), false);
    sys.process(Pid::from_u32(pid)).map(|p| p.start_time())
}

/// 记录中的 PID 是否仍是当初启动的那个进程（按 PID 终止进程前必须确认）
fn pid_identity_matches(pid: u32, expected_start_time: Option<u64>) -> bool {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(pid)]), false);
    sys.process(Pid::from_u32(pid))
        .map(|p| process_identity_matches(p, expected_start_time))
        .unwrap_or(false)
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    /// 创建时间必须可读且在多次刷新之间保持不变，否则身份校验会把正常运行的
    /// 应用误判为"已退出"（启动记录与刷新结果永远对不上）
    #[test]
    fn start_time_is_stable_across_refreshes() {
        let pid = std::process::id();
        let first = process_start_time(pid).expect("当前进程应能取到创建时间");
        let second = process_start_time(pid).expect("当前进程应能取到创建时间");
        assert_eq!(first, second, "创建时间在刷新之间发生变化");
        assert!(pid_identity_matches(pid, Some(first)), "同一进程应校验通过");
    }

    /// 选了探测方式却没填目标必须被拒绝，否则后端静默不探测：
    /// 界面永远停在"启动中"，健康检查也形同虚设
    #[test]
    fn probe_config_requires_target() {
        use crate::models::ReadyCheckKind as Kind;
        assert!(validate_probe_config(&Kind::None, None, &Kind::None, None).is_ok());
        assert!(validate_probe_config(&Kind::Tcp, Some("5173"), &Kind::None, None).is_ok());
        assert!(validate_probe_config(&Kind::Tcp, None, &Kind::None, None).is_err());
        assert!(validate_probe_config(&Kind::Http, Some("   "), &Kind::None, None).is_err());
        assert!(
            validate_probe_config(&Kind::None, None, &Kind::Http, Some("http://127.0.0.1:1/"))
                .is_ok()
        );
        assert!(validate_probe_config(&Kind::None, None, &Kind::Tcp, None).is_err());
        // 日志关键字不支持作为健康检查方式
        assert!(validate_probe_config(&Kind::None, None, &Kind::Log, Some("ready")).is_err());
    }

    /// PID 存活但创建时间不同（Windows 回收 PID 的情形）必须判定为不匹配，
    /// 这是避免误杀无关进程（如本程序自己的 WebView2 子进程）的关键
    #[test]
    fn mismatched_start_time_is_rejected() {
        let pid = std::process::id();
        let actual = process_start_time(pid).expect("当前进程应能取到创建时间");
        assert!(
            !pid_identity_matches(pid, Some(actual + 1)),
            "创建时间不同不应通过校验"
        );
        assert!(
            !pid_identity_matches(pid, None),
            "缺少创建时间时不应通过校验"
        );
    }
}

#[cfg(test)]
mod spawn_tests {
    use super::*;

    /// spawn 失败（工作目录不存在）时必须返回错误原因并落到 exit_reason：
    /// 启动弹窗的失败提示与卡片横幅都依赖这条链路，此前原因只进日志、界面看不到
    #[test]
    fn spawn_failure_sets_exit_reason() {
        let mut work_dir = std::env::temp_dir();
        work_dir.push(format!("app-m-no-such-dir-{}", std::process::id()));

        let config = AppConfig {
            id: "spawn-fail-test".to_string(),
            name: "spawn 失败测试".to_string(),
            app_type: AppType::Command,
            command: "echo hi".to_string(),
            work_dir: Some(work_dir.to_string_lossy().to_string()),
            description: None,
            color: None,
            auto_start: false,
            group: None,
            env_vars: None,
            sort_order: 0,
            delay_seconds: 0,
            static_server: None,
            url: None,
            watch_restart: false,
            watch_dirs: None,
            exit_restart: false,
            ready_check: ReadyCheckKind::None,
            ready_check_value: None,
            ready_timeout_secs: 30,
            health_check: ReadyCheckKind::None,
            health_check_value: None,
            health_interval_secs: 30,
            health_failure_threshold: 3,
            max_health_restarts: 10,
        };
        let mut instance = AppInstance {
            config: config.clone(),
            pid: None,
            start_time: None,
            wrapper_pid: None,
            wrapper_start_time: None,
            ready: false,
            running: false,
            process_info: None,
            started_at: None,
            server_port: None,
            exit_reason: None,
            manual_stop: false,
            stopping: false,
            stop_requested_at: None,
        };

        let sink = Arc::new(Mutex::new(LogSink::new(Vec::new(), None)));
        let mut buffers = HashMap::new();
        buffers.insert(config.id.clone(), sink);
        let children = Mutex::new(HashMap::new());
        let job_object = crate::job_object::JobObject::new().expect("创建 Job Object 失败");

        let err = spawn_and_track(
            &mut instance,
            "测试",
            &children,
            &Mutex::new(buffers),
            &job_object,
            std::path::Path::new(""),
        )
        .expect("工作目录不存在时 spawn 必须失败");

        assert!(!err.is_empty(), "失败原因不能是空串");
        assert!(!instance.running);
        let reason = instance
            .exit_reason
            .expect("失败原因必须落到 exit_reason 供卡片横幅展示");
        assert!(
            reason.starts_with("启动失败"),
            "横幅文案应以「启动失败」开头: {reason}"
        );
        assert!(
            reason.contains(&err),
            "exit_reason 应包含底层错误串: {reason} / {err}"
        );
    }
}

pub(crate) fn kill_child(
    children: &Mutex<HashMap<String, std::process::Child>>,
    id: &str,
    force: bool,
    real_pid: Option<u32>,
    expected_start_time: Option<u64>,
) -> bool {
    let mut children = children.lock().unwrap();
    if let Some(child) = children.get_mut(id) {
        let pid = child.id();
        if force {
            // 强制关闭：递归终止整棵进程树
            let tree_killed = kill_tree(pid);
            let _ = child.kill();
            if tree_killed {
                true
            } else {
                // taskkill 可能报告失败但进程已实际退出，以存活状态为准
                !is_process_alive(pid)
            }
        } else {
            // 关闭：先向真实进程发送优雅关闭信号并等待其退出；
            // 超时未退出或无法发送信号时，回退为强制终止单个进程（不递归树杀）
            let (target, target_start) = match real_pid {
                // 记录的真实进程已不存在时 PID 可能已被回收，不要对它下手
                Some(pid) if pid_identity_matches(pid, expected_start_time) => {
                    (pid, expected_start_time)
                }
                Some(_) => return false,
                // 没有真实进程记录：用会话内 Child 句柄的 PID，句柄本身即可证明身份，
                // 再读取一次创建时间用于后续复核
                None => (pid, process_start_time(pid)),
            };
            if kill_gracefully(target, target_start) {
                let deadline = Instant::now() + Duration::from_millis(1500);
                let mut sys = sysinfo::System::new();
                while Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(150));
                    sys.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(target)]), false);
                    if sys.process(Pid::from_u32(target)).is_none() {
                        return true;
                    }
                }
            }
            let _ = child.kill();
            // 等待期间目标进程可能已退出且 PID 被回收，复核身份后才强制终止
            if pid_identity_matches(target, target_start) {
                let _ = kill_process(target);
                !is_process_alive(target)
            } else {
                true
            }
        }
    } else if force {
        // 缺少 Child 句柄（如进程由上次会话遗留、load_apps 只恢复了 pid）时，
        // 直接按真实 PID 终止进程树，避免误报"已强制关闭"
        match real_pid {
            Some(pid) if pid_identity_matches(pid, expected_start_time) => kill_tree(pid),
            // 该 PID 已不再指向记录的进程：视为已关闭，由调用方重置状态
            Some(_) => true,
            None => false,
        }
    } else {
        false
    }
}

pub(crate) fn stop_file_watcher(state: &State<'_, AppState>, id: &str) {
    state.file_watchers.lock().unwrap().remove(id);
}

pub(crate) fn start_file_watcher(state: &State<'_, AppState>, app: &AppHandle, id: &str) {
    let (dirs, app_id) = {
        let apps = state.apps.lock().unwrap();
        if let Some(instance) = apps.get(id) {
            if !instance.config.watch_restart {
                return;
            }
            let mut dirs_to_watch = Vec::new();
            if let Some(ref watch_dirs) = instance.config.watch_dirs {
                for d in watch_dirs {
                    if !d.trim().is_empty() {
                        dirs_to_watch.push(d.trim().to_string());
                    }
                }
            }
            if dirs_to_watch.is_empty() {
                if let Some(ref work_dir) = instance.config.work_dir {
                    if !work_dir.trim().is_empty() {
                        dirs_to_watch.push(work_dir.trim().to_string());
                    }
                }
            }
            if dirs_to_watch.is_empty() {
                return;
            }
            (dirs_to_watch, id.to_string())
        } else {
            return;
        }
    };

    let (tx, rx) = mpsc::channel::<Result<Event, notify::Error>>();

    let mut watcher: RecommendedWatcher = match RecommendedWatcher::new(
        move |res| {
            let _ = tx.send(res);
        },
        NotifyConfig::default().with_poll_interval(Duration::from_secs(2)),
    ) {
        Ok(w) => w,
        Err(e) => {
            log_error(state, &format!("文件监控创建失败: {}", e));
            return;
        }
    };

    for dir in &dirs {
        let path = std::path::Path::new(dir);
        if path.exists() {
            if let Err(e) = watcher.watch(path, RecursiveMode::Recursive) {
                log_error(state, &format!("监控目录失败 {}: {}", dir, e));
            }
        }
    }

    state
        .file_watchers
        .lock()
        .unwrap()
        .insert(id.to_string(), watcher);

    // 通过 AppHandle 在子线程中重新获取 State，避免使用 unsafe 延长生命周期
    let app_handle = app.clone();
    let watch_id = app_id.clone();
    std::thread::spawn(move || {
        let state = app_handle.state::<AppState>();
        let mut last_restart = std::time::Instant::now();
        let debounce = Duration::from_secs(2);
        loop {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(Ok(event)) => {
                    if matches!(
                        event.kind,
                        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                    ) {
                        if last_restart.elapsed() < debounce {
                            continue;
                        }
                        last_restart = std::time::Instant::now();

                        let apps_map = state.apps.lock().unwrap();
                        if let Some(instance) = apps_map.get(&watch_id) {
                            if !instance.running {
                                drop(apps_map);
                                continue;
                            }
                        } else {
                            drop(apps_map);
                            break;
                        }
                        drop(apps_map);

                        let app_type = {
                            let apps_map = state.apps.lock().unwrap();
                            apps_map.get(&watch_id).map(|i| i.config.app_type.clone())
                        };
                        let Some(app_type) = app_type else { break };

                        match app_type {
                            AppType::StaticServer => {
                                {
                                    let mut apps_map = state.apps.lock().unwrap();
                                    if let Some(inst) = apps_map.get_mut(&watch_id) {
                                        push_to_buffer(
                                            &state.log_buffers,
                                            &watch_id,
                                            "info",
                                            "文件变更，准备自动重启...",
                                        );
                                        reset_instance_running_state(inst);
                                        inst.server_port = None;
                                        inst.exit_reason = None;
                                    }
                                }
                                std::thread::sleep(Duration::from_millis(300));
                            }
                            AppType::Command => {
                                let (prev_pid, prev_start_time) = {
                                    let mut apps_map = state.apps.lock().unwrap();
                                    if let Some(inst) = apps_map.get_mut(&watch_id) {
                                        push_to_buffer(
                                            &state.log_buffers,
                                            &watch_id,
                                            "info",
                                            "文件变更，准备自动重启...",
                                        );
                                        let prev = (inst.pid, inst.start_time);
                                        reset_instance_running_state(inst);
                                        inst.exit_reason = Some("文件变更自动重启".to_string());
                                        prev
                                    } else {
                                        (None, None)
                                    }
                                };
                                kill_child(
                                    &state.children,
                                    &watch_id,
                                    true,
                                    prev_pid,
                                    prev_start_time,
                                );
                                state.children.lock().unwrap().remove(&watch_id);
                                std::thread::sleep(Duration::from_millis(500));
                            }
                        }

                        match app_type {
                            AppType::Command => {
                                if spawn_and_track_unlocked(&state, &watch_id, "自动重启").is_none()
                                {
                                    push_to_buffer(
                                        &state.log_buffers,
                                        &watch_id,
                                        "info",
                                        "文件变更自动重启成功",
                                    );
                                } else {
                                    push_to_buffer(
                                        &state.log_buffers,
                                        &watch_id,
                                        "error",
                                        "文件变更自动重启失败",
                                    );
                                }
                            }
                            AppType::StaticServer => {
                                // 先停止旧服务器任务并释放端口，否则同端口重新 bind 必然失败
                                if let Some(handle) =
                                    state.running_servers.lock().unwrap().remove(&watch_id)
                                {
                                    handle.abort();
                                }
                                // 等待旧任务退出、端口释放
                                std::thread::sleep(Duration::from_millis(150));
                                let sc_clone;
                                let port;
                                {
                                    let apps_map = state.apps.lock().unwrap();
                                    if let Some(inst) = apps_map.get(&watch_id) {
                                        if let Some(ref sc) = inst.config.static_server {
                                            sc_clone = sc.clone();
                                            port = sc.port;
                                        } else {
                                            continue;
                                        }
                                    } else {
                                        break;
                                    }
                                }
                                match tauri::async_runtime::block_on(async {
                                    static_server::start_static_server(&sc_clone, state.data_dir())
                                        .await
                                }) {
                                    Ok(abort_handle) => {
                                        state
                                            .running_servers
                                            .lock()
                                            .unwrap()
                                            .insert(watch_id.clone(), abort_handle);
                                        let mut apps_map = state.apps.lock().unwrap();
                                        if let Some(inst) = apps_map.get_mut(&watch_id) {
                                            inst.running = true;
                                            inst.ready = true;
                                            inst.server_port = Some(port);
                                            inst.started_at = Some(now_ts());
                                            push_to_buffer(
                                                &state.log_buffers,
                                                &watch_id,
                                                "info",
                                                &format!("文件变更自动重启成功，端口: {}", port),
                                            );
                                        }
                                    }
                                    Err(e) => {
                                        let apps_map = state.apps.lock().unwrap();
                                        if apps_map.contains_key(&watch_id) {
                                            push_to_buffer(
                                                &state.log_buffers,
                                                &watch_id,
                                                "error",
                                                &format!("文件变更自动重启失败: {}", e),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(Err(_)) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let apps_map = state.apps.lock().unwrap();
                    if !apps_map.contains_key(&watch_id) {
                        break;
                    }
                    drop(apps_map);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        state.file_watchers.lock().unwrap().remove(&watch_id);
    });
}

#[tauri::command]
pub fn add_app(
    state: State<'_, AppState>,
    params: AddAppParams,
) -> Result<CommandResult<AppConfig>, String> {
    let app_type = params.app_type.clone().unwrap_or(AppType::Command);
    if params.name.is_empty() {
        return Ok(CommandResult::error("名称不能为空"));
    }
    if matches!(app_type, AppType::Command) && params.command.is_empty() {
        return Ok(CommandResult::error("命令不能为空"));
    }
    if let Err(msg) = validate_probe_config(
        &params.ready_check.clone().unwrap_or_default(),
        params.ready_check_value.as_deref(),
        &params.health_check.clone().unwrap_or_default(),
        params.health_check_value.as_deref(),
    ) {
        return Ok(CommandResult::error(msg));
    }

    if matches!(app_type, AppType::StaticServer) {
        if params.static_server.is_none() {
            return Ok(CommandResult::error("静态服务器配置不能为空"));
        }
        let sc = params.static_server.as_ref().unwrap();
        if sc.root_dir.is_empty() {
            return Ok(CommandResult::error("静态文件目录不能为空"));
        }
        if sc.port == 0 {
            return Ok(CommandResult::error("端口号无效"));
        }
    }

    let sort_order = state.alloc_sort_order();
    let config = crate::models::create_app_config(params, sort_order);
    let config_clone = config.clone();

    let instance = AppInstance {
        config: config_clone,
        pid: None,
        start_time: None,
        wrapper_pid: None,
        wrapper_start_time: None,
        ready: false,
        running: false,
        process_info: None,
        started_at: None,
        server_port: None,
        exit_reason: None,
        manual_stop: false,
        stopping: false,
        stop_requested_at: None,
    };

    let id = config.id.clone();
    let sink = make_log_sink(&state, &instance.config);
    state.apps.lock().unwrap().insert(id.clone(), instance);

    state.log_buffers.lock().unwrap().insert(id, sink);

    save_apps_to_disk(&state);

    Ok(CommandResult::success(config))
}

#[tauri::command]
pub fn update_app(
    state: State<'_, AppState>,
    params: UpdateAppParams,
) -> Result<CommandResult<AppConfig>, String> {
    let mut apps = state.apps.lock().unwrap();

    if let Err(msg) = validate_probe_config(
        &params.ready_check.clone().unwrap_or_default(),
        params.ready_check_value.as_deref(),
        &params.health_check.clone().unwrap_or_default(),
        params.health_check_value.as_deref(),
    ) {
        return Ok(CommandResult::error(msg));
    }

    if let Some(instance) = apps.get_mut(&params.id) {
        if instance.running {
            return Ok(CommandResult::error("应用正在运行，请先关闭后再编辑"));
        }

        instance.config.name = params.name;
        if let Some(app_type) = params.app_type {
            instance.config.app_type = app_type;
        }
        instance.config.command = params.command;
        instance.config.work_dir = params.work_dir;
        instance.config.description = params.description;
        instance.config.color = params.color;
        instance.config.auto_start = params.auto_start.unwrap_or(false);
        instance.config.group = params.group;
        instance.config.env_vars = params.env_vars;
        instance.config.delay_seconds = params.delay_seconds.unwrap_or(0);
        // 静态服务器端口校验（port=0 会绑定随机端口，导致 UI 显示端口与实际不符）
        if let Some(sc) = &params.static_server {
            if sc.port == 0 {
                return Ok(CommandResult::error("端口号无效"));
            }
        }
        instance.config.static_server = params.static_server;
        instance.config.url = params.url;
        instance.config.watch_restart = params.watch_restart.unwrap_or(false);
        instance.config.watch_dirs = params.watch_dirs;
        instance.config.exit_restart = params.exit_restart.unwrap_or(false);
        instance.config.ready_check = params.ready_check.unwrap_or_default();
        instance.config.ready_check_value = params.ready_check_value;
        instance.config.ready_timeout_secs = params.ready_timeout_secs.unwrap_or(30);
        instance.config.health_check = params.health_check.unwrap_or_default();
        instance.config.health_check_value = params.health_check_value;
        instance.config.health_interval_secs = params.health_interval_secs.unwrap_or(30);
        instance.config.health_failure_threshold =
            params.health_failure_threshold.unwrap_or(3).max(1);
        instance.config.max_health_restarts = params.max_health_restarts.unwrap_or(5);

        let config = instance.config.clone();
        drop(apps);
        save_apps_to_disk(&state);
        Ok(CommandResult::success(config))
    } else {
        Ok(CommandResult::error("应用不存在"))
    }
}

#[tauri::command]
pub fn delete_app(state: State<'_, AppState>, id: String) -> Result<CommandResult<()>, String> {
    let mut apps = state.apps.lock().unwrap();

    if let Some(instance) = apps.get(&id) {
        if instance.running {
            return Ok(CommandResult::error("应用正在运行，请先关闭后再删除"));
        }
        apps.remove(&id);
        drop(apps);
        state.log_buffers.lock().unwrap().remove(&id);
        state.reset_health(&id);
        // 指标与网络速率历史是另一个 map，不清理会随删除累积
        state.metrics.lock().unwrap().remove(&id);
        state.net_io_prev.lock().unwrap().remove(&id);
        if let Some(handle) = state.running_servers.lock().unwrap().remove(&id) {
            handle.abort();
        }
        stop_file_watcher(&state, &id);
        save_apps_to_disk(&state);
        Ok(CommandResult {
            code: 0,
            data: None,
            msg: "删除成功".to_string(),
        })
    } else {
        Ok(CommandResult::error("应用不存在"))
    }
}

#[tauri::command(async)]
pub fn list_apps(state: State<'_, AppState>) -> Result<CommandResult<Vec<AppInstance>>, String> {
    let apps = state.apps.lock().unwrap();
    let mut list: Vec<AppInstance> = apps.values().cloned().collect();
    list.sort_by_key(|a| a.config.sort_order);
    Ok(CommandResult::success(list))
}

#[tauri::command]
pub async fn start_app(
    state: State<'_, AppState>,
    app: AppHandle,
    id: String,
) -> Result<CommandResult<String>, String> {
    // 第一阶段：锁内确认状态并收集配置，锁在块结束时释放
    let app_type = {
        let mut apps = state.apps.lock().unwrap();
        let Some(instance) = apps.get_mut(&id) else {
            return Ok(CommandResult::error("应用不存在"));
        };

        if instance.running {
            return Ok(CommandResult::error("应用已经在运行中"));
        }

        instance.config.app_type.clone()
    };

    if app_type == AppType::Command {
        // 启动延迟：与批量启动保持一致，此前单个启动会静默忽略该配置
        let delay = state
            .apps
            .lock()
            .unwrap()
            .get(&id)
            .map(|i| i.config.delay_seconds)
            .unwrap_or(0);
        if delay > 0 {
            push_to_buffer(
                &state.log_buffers,
                &id,
                "info",
                &format!("按配置延迟 {} 秒后启动...", delay),
            );
            tokio::time::sleep(Duration::from_secs(delay as u64)).await;
        }
        // 锁外启动：避免 resolve_real_process 在锁内长阻塞
        match spawn_and_track_unlocked(&state, &id, "") {
            None => {
                let pid = state.apps.lock().unwrap().get(&id).and_then(|i| i.pid);
                if let Some(pid) = pid {
                    save_apps_to_disk(&state);
                    start_file_watcher(&state, &app, &id);
                    return Ok(CommandResult::success(pid.to_string()));
                }
                return Ok(CommandResult::error("启动失败: 未能获取进程 PID"));
            }
            // 失败原因透传给前端弹窗，exit_reason 已落实例供卡片横幅展示
            Some(err) => return Ok(CommandResult::error(format!("启动失败: {}", err))),
        }
    }

    let sc = {
        let apps = state.apps.lock().unwrap();
        let Some(sc) = apps.get(&id).and_then(|i| i.config.static_server.clone()) else {
            return Ok(CommandResult::error("缺少静态服务器配置"));
        };
        sc
    };

    match launch_static_server(
        &state,
        &id,
        &sc,
        "静态服务器启动，端口: {port}",
        "静态服务器启动失败",
    )
    .await
    {
        Ok(port) => {
            save_apps_to_disk(&state);
            start_file_watcher(&state, &app, &id);
            Ok(CommandResult::success(format!("http://localhost:{}", port)))
        }
        Err(e) => Ok(CommandResult::error(format!("启动失败: {}", e))),
    }
}

#[tauri::command]
pub async fn stop_app(
    state: State<'_, AppState>,
    id: String,
    force: bool,
) -> Result<CommandResult<()>, String> {
    // 锁内处理状态变更；Command 分支无 await，在锁内完成并返回
    {
        let mut apps = state.apps.lock().unwrap();
        let Some(instance) = apps.get_mut(&id) else {
            return Ok(CommandResult::error("应用不存在"));
        };
        if !instance.running {
            return Ok(CommandResult::error("应用未在运行中"));
        }

        match instance.config.app_type {
            AppType::StaticServer => {
                push_to_buffer(&state.log_buffers, &id, "info", "正在停止静态服务器...");
                instance.running = false;
                instance.ready = false;
                instance.pid = None;
                instance.start_time = None;
                instance.process_info = None;
                instance.started_at = None;
                instance.server_port = None;
                instance.exit_reason = Some("手动停止".to_string());
                instance.manual_stop = true;
                push_to_buffer(&state.log_buffers, &id, "info", "静态服务器已停止");
            }
            AppType::Command => {
                if force {
                    push_to_buffer(&state.log_buffers, &id, "info", "强制终止进程");
                    let real_pid = instance.pid;
                    let real_start_time = instance.start_time;
                    drop(apps);

                    let killed = kill_child(&state.children, &id, true, real_pid, real_start_time);
                    state.children.lock().unwrap().remove(&id);
                    stop_file_watcher(&state, &id);
                    save_apps_to_disk(&state);

                    if killed {
                        let mut apps = state.apps.lock().unwrap();
                        if let Some(instance) = apps.get_mut(&id) {
                            reset_instance_running_state(instance);
                            instance.exit_reason = Some("手动强制关闭".to_string());
                            instance.manual_stop = true;
                            push_to_buffer(&state.log_buffers, &id, "info", "已强制关闭");
                        }
                        return Ok(CommandResult {
                            code: 0,
                            data: None,
                            msg: "已强制关闭".to_string(),
                        });
                    }
                    push_to_buffer(
                        &state.log_buffers,
                        &id,
                        "error",
                        "关闭失败，进程可能仍在运行",
                    );
                    return Ok(CommandResult::error("关闭失败，进程可能仍在运行"));
                }

                // 普通关闭：仅向进程发送停止信号（WM_CLOSE / SIGTERM），不等待、不强杀；
                // 由后台刷新检测到进程退出后，再将状态更新为"已关闭"
                push_to_buffer(&state.log_buffers, &id, "info", "正在发送关闭信号...");
                let real_pid = instance.pid;
                let real_start_time = instance.start_time;
                drop(apps);

                match real_pid {
                    // PID 已被系统回收给其它进程时不再发送信号，按"已退出"处理，
                    // 否则可能把无关进程（含本程序自己的 WebView2 子进程）关掉
                    Some(pid) if !pid_identity_matches(pid, real_start_time) => {
                        {
                            let mut apps = state.apps.lock().unwrap();
                            if let Some(instance) = apps.get_mut(&id) {
                                reset_instance_running_state(instance);
                                instance.exit_reason = Some("进程已退出".to_string());
                                instance.manual_stop = true;
                            }
                        }
                        push_to_buffer(
                            &state.log_buffers,
                            &id,
                            "warn",
                            "记录的进程已不存在，已重置运行状态",
                        );
                        stop_file_watcher(&state, &id);
                        save_apps_to_disk(&state);
                        return Ok(CommandResult {
                            code: 0,
                            data: None,
                            msg: "进程已退出".to_string(),
                        });
                    }
                    Some(pid) if kill_gracefully(pid, real_start_time) => {
                        let now = now_ts();
                        {
                            let mut apps = state.apps.lock().unwrap();
                            if let Some(instance) = apps.get_mut(&id) {
                                instance.stopping = true;
                                instance.stop_requested_at = Some(now);
                                instance.manual_stop = true;
                            }
                        }
                        push_to_buffer(
                            &state.log_buffers,
                            &id,
                            "info",
                            &format!("已向 PID {} 发送关闭信号，等待进程退出", pid),
                        );
                        stop_file_watcher(&state, &id);
                        save_apps_to_disk(&state);
                        return Ok(CommandResult {
                            code: 0,
                            data: None,
                            msg: "已发送关闭信号，等待进程退出".to_string(),
                        });
                    }
                    Some(_) => {
                        // 控制台进程通常没有窗口，taskkill 不带 /F 会失败。
                        // 这时直接回退到强制结束整棵进程树，避免用户每次关闭都要再点一次强制关闭。
                        push_to_buffer(
                            &state.log_buffers,
                            &id,
                            "warn",
                            "进程没有可接收关闭信号的窗口，改为强制结束进程树",
                        );
                        let killed =
                            kill_child(&state.children, &id, true, real_pid, real_start_time);
                        state.children.lock().unwrap().remove(&id);
                        stop_file_watcher(&state, &id);

                        if killed {
                            {
                                let mut apps = state.apps.lock().unwrap();
                                if let Some(instance) = apps.get_mut(&id) {
                                    reset_instance_running_state(instance);
                                    instance.exit_reason = Some("手动强制关闭".to_string());
                                    instance.manual_stop = true;
                                }
                            }
                            save_apps_to_disk(&state);
                            push_to_buffer(&state.log_buffers, &id, "info", "已强制关闭");
                            return Ok(CommandResult {
                                code: 0,
                                data: None,
                                msg: "已关闭".to_string(),
                            });
                        }

                        push_to_buffer(
                            &state.log_buffers,
                            &id,
                            "error",
                            "关闭失败，进程可能仍在运行",
                        );
                        return Ok(CommandResult::error("关闭失败，进程可能仍在运行"));
                    }
                    None => return Ok(CommandResult::error("无法获取进程 PID")),
                }
            }
        }
    }
    // 锁已释放，继续静态服务器停止流程
    if let Some(handle) = state.running_servers.lock().unwrap().remove(&id) {
        handle.abort();
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    stop_file_watcher(&state, &id);
    save_apps_to_disk(&state);
    Ok(CommandResult {
        code: 0,
        data: None,
        msg: "静态服务器已停止".to_string(),
    })
}

#[tauri::command]
pub async fn restart_app(
    state: State<'_, AppState>,
    app: AppHandle,
    id: String,
) -> Result<CommandResult<String>, String> {
    let app_type = {
        let apps = state.apps.lock().unwrap();
        apps.get(&id)
            .map(|instance| instance.config.app_type.clone())
    };

    let Some(app_type) = app_type else {
        return Ok(CommandResult::error("应用不存在"));
    };

    let mut prev_process = (None, None);
    {
        let mut apps = state.apps.lock().unwrap();
        if let Some(instance) = apps.get_mut(&id) {
            if instance.running {
                match instance.config.app_type {
                    AppType::Command => {
                        push_to_buffer(&state.log_buffers, &id, "info", "重启：关闭旧进程");
                        prev_process = (instance.pid, instance.start_time);
                        reset_instance_running_state(instance);
                        instance.exit_reason = Some("重启".to_string());
                    }
                    AppType::StaticServer => {
                        push_to_buffer(&state.log_buffers, &id, "info", "重启：停止静态服务器");
                        reset_instance_running_state(instance);
                        instance.server_port = None;
                        instance.exit_reason = Some("重启".to_string());
                    }
                }
            }
        }
    }

    if app_type == AppType::Command {
        kill_child(&state.children, &id, true, prev_process.0, prev_process.1);
        state.children.lock().unwrap().remove(&id);
        stop_file_watcher(&state, &id);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    if app_type == AppType::StaticServer {
        if let Some(handle) = state.running_servers.lock().unwrap().remove(&id) {
            handle.abort();
        }
        stop_file_watcher(&state, &id);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    match app_type {
        AppType::Command => match spawn_and_track_unlocked(&state, &id, "重启") {
            None => {
                let pid = state.apps.lock().unwrap().get(&id).and_then(|i| i.pid);
                if let Some(pid) = pid {
                    save_apps_to_disk(&state);
                    start_file_watcher(&state, &app, &id);
                    Ok(CommandResult::success(pid.to_string()))
                } else {
                    Ok(CommandResult::error("重启失败: 未能获取进程 PID"))
                }
            }
            Some(err) => Ok(CommandResult::error(format!("重启失败: {}", err))),
        },
        AppType::StaticServer => {
            let sc_clone = {
                let apps = state.apps.lock().unwrap();
                match apps.get(&id) {
                    Some(instance) => match &instance.config.static_server {
                        Some(sc) => sc.clone(),
                        None => return Ok(CommandResult::error("缺少静态服务器配置")),
                    },
                    None => return Ok(CommandResult::error("应用不存在")),
                }
            };

            match launch_static_server(
                &state,
                &id,
                &sc_clone,
                "静态服务器重启成功，端口: {port}",
                "静态服务器重启失败",
            )
            .await
            {
                Ok(port) => {
                    save_apps_to_disk(&state);
                    start_file_watcher(&state, &app, &id);
                    Ok(CommandResult::success(format!("http://localhost:{}", port)))
                }
                Err(e) => Ok(CommandResult::error(format!("重启失败: {}", e))),
            }
        }
    }
}

#[tauri::command]
pub async fn start_all_apps(
    state: State<'_, AppState>,
) -> Result<CommandResult<BatchStartResult>, String> {
    // 先在锁内收集启动计划，锁在块结束时释放。
    // 计划里带上就绪探测配置：配置了探测的应用会等它真正就绪再启动下一个，
    // 替代"拍一个 delay_seconds 盲等"的做法
    let plan: Vec<StartPlan> = {
        let apps = state.apps.lock().unwrap();
        let mut sorted_ids: Vec<String> = apps
            .iter()
            .filter(|(_, i)| !i.running)
            .map(|(id, _)| id.clone())
            .collect();

        sorted_ids.sort_by(|a, b| {
            let a_order = apps.get(a).map(|i| i.config.sort_order).unwrap_or(0);
            let b_order = apps.get(b).map(|i| i.config.sort_order).unwrap_or(0);
            a_order.cmp(&b_order)
        });

        sorted_ids
            .into_iter()
            .filter_map(|id| {
                apps.get(&id).map(|i| StartPlan {
                    id,
                    app_type: i.config.app_type.clone(),
                    delay_seconds: i.config.delay_seconds,
                    static_server: i.config.static_server.clone(),
                    ready_check: i.config.ready_check.clone(),
                    ready_check_value: i.config.ready_check_value.clone(),
                    ready_timeout_secs: i.config.ready_timeout_secs,
                })
            })
            .collect()
    };

    let mut started: Vec<String> = Vec::new();
    let mut failed: Vec<StartFailure> = Vec::new();
    for StartPlan {
        id,
        app_type,
        delay_seconds: delay,
        static_server: sc,
        ready_check: ready_kind,
        ready_check_value: ready_value,
        ready_timeout_secs: ready_timeout,
    } in plan
    {
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(delay as u64)).await;
        }

        // 应用可能在排队期间被删除；取不到名称的直接跳过
        let name = state
            .apps
            .lock()
            .unwrap()
            .get(&id)
            .map(|i| i.config.name.clone());
        let Some(name) = name else { continue };

        match app_type {
            AppType::Command => match spawn_and_track_unlocked(&state, &id, "批量") {
                None => {
                    started.push(name);
                    // 等这个应用就绪后再启动下一个；超时也继续，避免卡死整批启动
                    if ready_kind != ReadyCheckKind::None {
                        if let Some(value) = ready_value {
                            wait_ready(&state, &id, &ready_kind, &value, ready_timeout).await;
                        }
                    }
                }
                Some(err) => failed.push(StartFailure { name, reason: err }),
            },
            AppType::StaticServer => {
                let result = match sc {
                    Some(sc) => {
                        launch_static_server(
                            &state,
                            &id,
                            &sc,
                            "批量启动静态服务器，端口: {port}",
                            "批量启动静态服务器失败",
                        )
                        .await
                    }
                    None => Err("缺少静态服务器配置".to_string()),
                };
                match result {
                    Ok(_) => started.push(name),
                    Err(e) => failed.push(StartFailure { name, reason: e }),
                }
            }
        }
    }

    save_apps_to_disk(&state);
    Ok(CommandResult::success(BatchStartResult { started, failed }))
}

#[tauri::command]
pub fn get_monitoring(state: State<'_, AppState>) -> Result<CommandResult<bool>, String> {
    let enabled = *state.monitoring_enabled.lock().unwrap();
    Ok(CommandResult::success(enabled))
}

#[tauri::command]
pub fn toggle_monitoring(
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<CommandResult<bool>, String> {
    *state.monitoring_enabled.lock().unwrap() = enabled;
    if !enabled {
        state.metrics.lock().unwrap().clear();
        state.net_io_prev.lock().unwrap().clear();
    }
    Ok(CommandResult::success(enabled))
}

#[tauri::command(async)]
pub fn get_metrics(
    state: State<'_, AppState>,
    id: String,
) -> Result<CommandResult<Vec<MetricPoint>>, String> {
    let metrics = state.metrics.lock().unwrap();
    let data = metrics.get(&id).cloned().unwrap_or_default();
    Ok(CommandResult::success(data))
}

/// 查询单个应用的实时运行信息：进程树明细、监听端口与 TCP 连接统计。
///
/// 由前端「运行信息」弹窗按需轮询，不并入 refresh_all 快照，
/// 避免 UI 未打开时监控循环也每轮执行一次 netstat。
#[tauri::command(async)]
pub fn get_app_runtime_info(
    state: State<'_, AppState>,
    id: String,
) -> Result<CommandResult<AppRuntimeInfo>, String> {
    // 先取快照立即释放 apps 锁：后面刷新进程表、执行 netstat 都是慢操作
    let (app_type, running, root_pid, server_port, server_cfg) = {
        let apps = state.apps.lock().unwrap();
        let Some(inst) = apps.get(&id) else {
            return Ok(CommandResult::error("应用不存在"));
        };
        (
            inst.config.app_type.clone(),
            inst.running,
            inst.wrapper_pid.or(inst.pid),
            inst.server_port
                .or(inst.config.static_server.as_ref().map(|sc| sc.port)),
            inst.config.static_server.clone(),
        )
    };

    if !running {
        return Ok(CommandResult::error("应用未运行"));
    }

    // 静态服务器监听在 App-M 自己的进程内，没有子进程树可查；
    // 端口取启动时记录的 server_port（绑定失败会在启动阶段报错，即真实监听端口）
    if matches!(app_type, AppType::StaticServer) {
        let Some(sc) = server_cfg else {
            return Ok(CommandResult::error("应用未配置静态服务器"));
        };
        let bind_addr = if sc.allow_lan { "0.0.0.0" } else { "127.0.0.1" };
        let port = server_port.unwrap_or(sc.port);
        let ports = vec![PortMapping {
            protocol: "TCP".to_string(),
            local_addr: format!("{}:{}", bind_addr, port),
            port,
            pid: std::process::id(),
            process_name: "app-m 静态服务器".to_string(),
            state: "LISTENING".to_string(),
        }];
        return Ok(CommandResult::success(AppRuntimeInfo {
            processes: vec![],
            ports,
            connections: vec![],
        }));
    }

    let Some(root) = root_pid else {
        return Ok(CommandResult::error("应用未运行"));
    };

    // 1) 进程树快照：刷新进程表 + 整棵树收集，需要持 system 锁
    let mut processes: Vec<AppProcessEntry> = {
        let mut sys = state.system.lock().unwrap();
        sys.refresh_processes(ProcessesToUpdate::All, true);
        collect_tree(&sys, Pid::from_u32(root))
            .iter()
            .filter_map(|pid| {
                sys.process(*pid).map(|p| AppProcessEntry {
                    pid: pid.as_u32(),
                    name: p.name().to_string_lossy().to_string(),
                    cpu_usage: p.cpu_usage(),
                    memory_mb: p.memory() as f64 / 1024.0 / 1024.0,
                })
            })
            .collect()
    };
    // 树根已消失（应用刚停止 / PID 被回收），按未运行处理更直观
    if processes.is_empty() {
        return Ok(CommandResult::error("应用未运行"));
    }
    processes.sort_by_key(|p| p.pid);

    // 2) netstat 约 100ms，必须在 system 锁外执行
    let rows = match tools::netstat_rows() {
        Ok(r) => r,
        Err(e) => return Ok(CommandResult::error(e)),
    };

    // 3) 用树内 PID 集合筛出监听端口与连接统计。树快照与 netstat 快照存在
    //    毫秒级时差属正常，由前端轮询自愈
    let tree_pids: HashSet<u32> = processes.iter().map(|p| p.pid).collect();
    let name_of = |pid: u32| {
        processes
            .iter()
            .find(|p| p.pid == pid)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "未知".to_string())
    };

    let mut ports: Vec<PortMapping> = Vec::new();
    let mut conn_counter: HashMap<String, u32> = HashMap::new();
    for row in rows {
        if !tree_pids.contains(&row.pid) {
            continue;
        }
        let is_tcp = row.protocol.starts_with("TCP");
        // 监听端口：TCP 取 LISTENING 行；UDP 无连接语义、天然处于监听态，全量保留
        if !is_tcp || row.state == "LISTENING" {
            ports.push(PortMapping {
                protocol: row.protocol,
                local_addr: row.local_addr,
                port: row.port,
                pid: row.pid,
                process_name: name_of(row.pid),
                state: if is_tcp {
                    row.state
                } else {
                    "LISTENING".to_string()
                },
            });
        } else {
            *conn_counter.entry(row.state).or_insert(0) += 1;
        }
    }

    let mut connections: Vec<ConnectionStat> = conn_counter
        .into_iter()
        .map(|(state, count)| ConnectionStat { state, count })
        .collect();
    connections.sort_by(|a, b| b.count.cmp(&a.count).then(a.state.cmp(&b.state)));

    Ok(CommandResult::success(AppRuntimeInfo {
        processes,
        ports,
        connections,
    }))
}

#[tauri::command]
pub async fn stop_all_apps(
    state: State<'_, AppState>,
) -> Result<CommandResult<Vec<String>>, String> {
    // 同时取出记录的进程身份，供无 Child 句柄（跨会话恢复）时按 PID 终止前校验
    let targets: Vec<(String, Option<u32>, Option<u64>)> = {
        let apps = state.apps.lock().unwrap();
        apps.iter()
            .filter(|(_, i)| i.running)
            .map(|(id, i)| (id.clone(), i.pid, i.start_time))
            .collect()
    };
    let ids: Vec<String> = targets.iter().map(|(id, _, _)| id.clone()).collect();

    let mut stopped = Vec::new();
    for (id, pid, start_time) in &targets {
        let _ = kill_child(&state.children, id, true, *pid, *start_time);
    }

    {
        let mut children = state.children.lock().unwrap();
        for id in &ids {
            children.remove(id);
        }
    }

    let server_ids: Vec<String> = {
        let apps = state.apps.lock().unwrap();
        apps.iter()
            .filter(|(_id, i)| i.running && matches!(i.config.app_type, AppType::StaticServer))
            .map(|(id, _)| id.clone())
            .collect()
    };

    for id in &server_ids {
        if let Some(handle) = state.running_servers.lock().unwrap().remove(id) {
            handle.abort();
        }
    }

    if !server_ids.is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    let mut apps = state.apps.lock().unwrap();
    for id in &ids {
        if let Some(instance) = apps.get_mut(id) {
            instance.running = false;
            instance.pid = None;
            instance.start_time = None;
            instance.process_info = None;
            instance.started_at = None;
            instance.server_port = None;
            instance.exit_reason = Some("批量关闭".to_string());
            instance.manual_stop = true;
            instance.stopping = false;
            instance.stop_requested_at = None;
            push_to_buffer(&state.log_buffers, id, "info", "批量关闭");
            stopped.push(instance.config.name.clone());
        }
    }

    drop(apps);
    for id in &ids {
        stop_file_watcher(&state, id);
    }
    save_apps_to_disk(&state);
    Ok(CommandResult::success(stopped))
}

#[tauri::command(async)]
pub fn get_app_logs(
    state: State<'_, AppState>,
    id: String,
) -> Result<CommandResult<Vec<LogEntry>>, String> {
    let buffers = state.log_buffers.lock().unwrap();
    if let Some(buf) = buffers.get(&id) {
        let logs = buf.lock().unwrap();
        return Ok(CommandResult::success(logs.entries.clone()));
    }
    Ok(CommandResult::success(vec![]))
}

#[tauri::command]
pub fn clear_app_logs(state: State<'_, AppState>, id: String) -> Result<CommandResult<()>, String> {
    let buffers = state.log_buffers.lock().unwrap();
    if let Some(buf) = buffers.get(&id) {
        buf.lock().unwrap().clear();
    }
    Ok(CommandResult {
        code: 0,
        data: None,
        msg: "日志已清空".to_string(),
    })
}

/// 在文件资源管理器里定位该应用的日志文件，便于检索历史日志
#[tauri::command(async)]
pub fn open_log_dir(
    state: State<'_, AppState>,
    id: String,
) -> Result<CommandResult<String>, String> {
    let path = {
        let apps = state.apps.lock().unwrap();
        match apps.get(&id) {
            Some(instance) => state.log_file_path(&instance.config),
            None => return Ok(CommandResult::error("应用不存在")),
        }
    };
    if !path.exists() {
        return Ok(CommandResult::error("日志文件尚未生成"));
    }
    let path_str = path.to_string_lossy().to_string();
    tauri_plugin_opener::reveal_item_in_dir(&path)
        .map_err(|e| format!("打开日志目录失败: {}", e))?;
    Ok(CommandResult::success(path_str))
}

/// 打开应用配置的工作目录（静态服务器使用文件根目录）。
/// 路径完全来自后端配置，前端只传应用 id，避免把任意路径交给文件管理器。
#[tauri::command(async)]
pub fn open_app_work_dir(
    state: State<'_, AppState>,
    id: String,
) -> Result<CommandResult<String>, String> {
    let dir = {
        let apps = state.apps.lock().unwrap();
        let Some(instance) = apps.get(&id) else {
            return Ok(CommandResult::error("应用不存在"));
        };
        match instance.config.app_type {
            AppType::StaticServer => instance
                .config
                .static_server
                .as_ref()
                .map(|server| server.root_dir.clone())
                .unwrap_or_default(),
            AppType::Command => instance.config.work_dir.clone().unwrap_or_default(),
        }
    };
    let dir = dir.trim();
    if dir.is_empty() {
        return Ok(CommandResult::error("该应用尚未配置工作目录"));
    }
    let path = Path::new(dir);
    if !path.exists() {
        return Ok(CommandResult::error(format!("工作目录不存在: {}", dir)));
    }
    if !path.is_dir() {
        return Ok(CommandResult::error(format!("工作目录不是文件夹: {}", dir)));
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        Command::new("explorer")
            .arg(path)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("打开工作目录失败: {}", e))?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("打开工作目录失败: {}", e))?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("打开工作目录失败: {}", e))?;
    }

    Ok(CommandResult::success(dir.to_string()))
}

#[tauri::command(async)]
pub fn get_system_info(state: State<'_, AppState>) -> Result<CommandResult<SystemInfo>, String> {
    // 数据由后台监控任务每 2 秒采样一次，这里直接读，不再占用主线程做 sysinfo 刷新
    let info = state.system_info.lock().unwrap().clone();
    Ok(CommandResult::success(info))
}

#[tauri::command(async)]
pub fn load_apps(state: State<'_, AppState>) -> Result<CommandResult<Vec<AppInstance>>, String> {
    let path = get_data_file_path(&state);
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        // 文件不存在（首次启动）或读取失败：返回空列表
        Err(_) => return Ok(CommandResult::success(vec![])),
    };
    let data = match serde_json::from_str::<PersistData>(&content) {
        Ok(d) => d,
        Err(e) => {
            // 文件损坏：先备份原文件，避免后续保存把空列表覆盖掉损坏文件
            let backup = format!("{}.corrupt.{}", path, now_ts());
            if let Err(r) = fs::rename(&path, &backup) {
                log_error(
                    &state,
                    &format!("配置解析失败且备份失败 {}: {} / {}", backup, e, r),
                );
            } else {
                log_error(&state, &format!("配置解析失败，已备份为 {}: {}", backup, e));
            }
            return Ok(CommandResult::error(format!(
                "配置文件损坏，原文件已备份（数据目录: {}），如需恢复可手动处理",
                path
            )));
        }
    };
    {
        let max_order = data
            .apps
            .iter()
            .map(|i| i.config.sort_order)
            .max()
            .unwrap_or(-1);
        state.init_sort_order(max_order);

        // 包装进程与主进程都要刷新：前者是进程树的根，后者用于展示与优雅关闭
        let pids: Vec<Pid> = data
            .apps
            .iter()
            .filter(|i| i.running)
            .flat_map(|i| [i.wrapper_pid, i.pid])
            .flatten()
            .map(Pid::from_u32)
            .collect();
        state
            .system
            .lock()
            .unwrap()
            .refresh_processes(ProcessesToUpdate::Some(&pids), true);

        // 存活预检：先单独持 system 锁（与 refresh_all 的 system -> apps 顺序一致），
        // 避免在持有 apps 锁时再取 system 锁造成跨线程死锁
        let mut alive_map: HashMap<String, Option<bool>> = HashMap::new();
        {
            let sys = state.system.lock().unwrap();
            for instance in &data.apps {
                if !instance.running {
                    continue;
                }
                let alive = match instance.config.app_type {
                    AppType::Command => {
                        // 包装进程还活着就说明这个命令仍在运行（即使内部进程被
                        // npm 之类重启过，主进程 PID 已经变了）
                        let wrapper_alive = match instance.wrapper_pid {
                            Some(pid) => sys
                                .process(Pid::from_u32(pid))
                                .map(|p| process_identity_matches(p, instance.wrapper_start_time))
                                .unwrap_or(false),
                            None => false,
                        };
                        // 退化为只记录主进程的情况（老版本数据）
                        let main_alive = instance
                            .pid
                            .map(|pid| {
                                // 必须比对创建时间：Windows 会回收 PID，
                                // 只判断"该 PID 上还有进程"会误判为仍在运行
                                sys.process(Pid::from_u32(pid))
                                    .map(|p| process_identity_matches(p, instance.start_time))
                                    .unwrap_or(false)
                            })
                            .unwrap_or(false);
                        if instance.pid.is_none() && instance.wrapper_pid.is_none() {
                            None
                        } else {
                            Some(wrapper_alive || main_alive)
                        }
                    }
                    AppType::StaticServer => Some(false),
                };
                alive_map.insert(instance.config.id.clone(), alive);
            }
        }

        let mut apps = state.apps.lock().unwrap();
        let mut buffers = state.log_buffers.lock().unwrap();
        for mut instance in data.apps {
            let id = instance.config.id.clone();

            if instance.running {
                match instance.config.app_type {
                    AppType::Command => {
                        if instance.pid.is_some()
                            && alive_map.get(&id).copied().flatten() == Some(false)
                        {
                            instance.running = false;
                            instance.pid = None;
                            instance.start_time = None;
                            instance.started_at = None;
                            instance.exit_reason = Some("进程已退出".to_string());
                        } else if instance.pid.is_none() {
                            instance.running = false;
                            instance.exit_reason = Some("进程信息丢失".to_string());
                        }
                    }
                    AppType::StaticServer => {
                        instance.running = false;
                        instance.server_port = None;
                        instance.exit_reason = Some("静态服务器需要重新启动".to_string());
                    }
                }
            }

            if let Some(existing) = apps.get_mut(&id) {
                // 已在内存中（例如导入配置后又重新加载）：只更新配置，
                // 保留运行期状态——否则正在运行的静态服务器会被标成已停止、
                // 手动停止标记（manual_stop）会被清掉进而被自动重启
                existing.config = instance.config;
                continue;
            }
            let sink = make_log_sink(&state, &instance.config);
            apps.insert(id.clone(), instance);
            buffers.insert(id, sink);
        }

        let mut list: Vec<AppInstance> = apps.values().cloned().collect();
        list.sort_by_key(|a| a.config.sort_order);
        Ok(CommandResult::success(list))
    }
}

#[tauri::command]
pub fn export_config(state: State<'_, AppState>) -> Result<CommandResult<String>, String> {
    let apps = state.apps.lock().unwrap();
    let mut instances: Vec<AppInstance> = apps
        .values()
        .map(|i| {
            let mut inst = i.clone();
            inst.running = false;
            inst.pid = None;
            inst.start_time = None;
            inst.wrapper_pid = None;
            inst.wrapper_start_time = None;
            inst.ready = false;
            inst.process_info = None;
            inst.started_at = None;
            inst.server_port = None;
            inst.exit_reason = None;
            inst
        })
        .collect();
    instances.sort_by_key(|a| a.config.sort_order);
    let data = PersistData { apps: instances };
    match serde_json::to_string_pretty(&data) {
        Ok(json) => Ok(CommandResult::success(json)),
        Err(e) => Ok(CommandResult::error(format!("导出失败: {}", e))),
    }
}

#[tauri::command]
pub fn import_config(
    state: State<'_, AppState>,
    json: String,
) -> Result<CommandResult<usize>, String> {
    match serde_json::from_str::<PersistData>(&json) {
        Ok(data) => {
            let mut count = 0;
            let mut apps = state.apps.lock().unwrap();
            let mut buffers = state.log_buffers.lock().unwrap();
            for mut instance in data.apps {
                if !apps.contains_key(&instance.config.id) {
                    // 跳过无效端口（port=0 会绑定随机端口，导致 UI 显示端口与实际不符）
                    if let Some(sc) = &instance.config.static_server {
                        if sc.port == 0 {
                            continue;
                        }
                    }
                    let id = instance.config.id.clone();
                    let sort_order = state.alloc_sort_order();
                    instance.config.sort_order = sort_order;
                    instance.running = false;
                    instance.pid = None;
                    instance.start_time = None;
                    instance.wrapper_pid = None;
                    instance.wrapper_start_time = None;
                    instance.ready = false;
                    instance.process_info = None;
                    instance.started_at = None;
                    instance.server_port = None;
                    instance.exit_reason = None;

                    let sink = make_log_sink(&state, &instance.config);
                    apps.insert(id.clone(), instance);
                    buffers.insert(id, sink);
                    count += 1;
                }
            }
            drop(apps);
            drop(buffers);
            save_apps_to_disk(&state);
            Ok(CommandResult::success(count))
        }
        Err(e) => Ok(CommandResult::error(format!("解析失败: {}", e))),
    }
}

#[tauri::command]
pub fn update_sort_order(
    state: State<'_, AppState>,
    params: UpdateSortOrderParams,
) -> Result<CommandResult<()>, String> {
    let mut apps = state.apps.lock().unwrap();
    for (id, order) in params.orders {
        if let Some(instance) = apps.get_mut(&id) {
            instance.config.sort_order = order;
        }
    }
    drop(apps);
    save_apps_to_disk(&state);
    Ok(CommandResult {
        code: 0,
        data: None,
        msg: "排序已更新".to_string(),
    })
}

#[tauri::command]
pub fn get_groups(state: State<'_, AppState>) -> Result<CommandResult<Vec<String>>, String> {
    let apps = state.apps.lock().unwrap();
    let mut groups: Vec<String> = apps
        .values()
        .filter_map(|i| i.config.group.clone())
        .collect();
    groups.sort();
    groups.dedup();
    Ok(CommandResult::success(groups))
}

#[tauri::command]
pub async fn start_auto_start_apps(
    state: State<'_, AppState>,
) -> Result<CommandResult<BatchStartResult>, String> {
    // 先在锁内收集启动计划，锁在块结束时释放。
    // 计划必须携带 app_type / static_server 配置：表单对静态服务器也开放
    // 「随管理器启动」，此前只按命令进程启动会让空命令进程随即退出
    let plan: Vec<StartPlan> = {
        let apps = state.apps.lock().unwrap();
        let mut sorted_ids: Vec<String> = apps
            .iter()
            .filter(|(_, i)| i.config.auto_start && !i.running)
            .map(|(id, _)| id.clone())
            .collect();

        sorted_ids.sort_by(|a, b| {
            let a_order = apps.get(a).map(|i| i.config.sort_order).unwrap_or(0);
            let b_order = apps.get(b).map(|i| i.config.sort_order).unwrap_or(0);
            a_order.cmp(&b_order)
        });

        sorted_ids
            .into_iter()
            .filter_map(|id| {
                apps.get(&id).map(|i| StartPlan {
                    id,
                    app_type: i.config.app_type.clone(),
                    delay_seconds: i.config.delay_seconds,
                    static_server: i.config.static_server.clone(),
                    ready_check: i.config.ready_check.clone(),
                    ready_check_value: i.config.ready_check_value.clone(),
                    ready_timeout_secs: i.config.ready_timeout_secs,
                })
            })
            .collect()
    };

    let mut started: Vec<String> = Vec::new();
    let mut failed: Vec<StartFailure> = Vec::new();
    for StartPlan {
        id,
        app_type,
        delay_seconds: delay,
        static_server: sc,
        ready_check: ready_kind,
        ready_check_value: ready_value,
        ready_timeout_secs: ready_timeout,
    } in plan
    {
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(delay as u64)).await;
        }

        let name = state
            .apps
            .lock()
            .unwrap()
            .get(&id)
            .map(|i| i.config.name.clone());
        let Some(name) = name else { continue };

        match app_type {
            AppType::Command => match spawn_and_track_unlocked(&state, &id, "自动") {
                None => {
                    started.push(name);
                    // 与批量启动一致：配置了就绪探测时等它就绪再启动下一个
                    if ready_kind != ReadyCheckKind::None {
                        if let Some(value) = ready_value {
                            wait_ready(&state, &id, &ready_kind, &value, ready_timeout).await;
                        }
                    }
                }
                Some(err) => failed.push(StartFailure { name, reason: err }),
            },
            AppType::StaticServer => {
                let result = match sc {
                    Some(sc) => {
                        launch_static_server(
                            &state,
                            &id,
                            &sc,
                            "自动启动静态服务器，端口: {port}",
                            "自动启动静态服务器失败",
                        )
                        .await
                    }
                    None => Err("缺少静态服务器配置".to_string()),
                };
                match result {
                    Ok(_) => started.push(name),
                    Err(e) => failed.push(StartFailure { name, reason: e }),
                }
            }
        }
    }

    save_apps_to_disk(&state);
    Ok(CommandResult::success(BatchStartResult { started, failed }))
}
