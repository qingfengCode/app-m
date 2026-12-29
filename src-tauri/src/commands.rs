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
    AppType, BatchStartResult, BatchStopResult, CommandResult, ConnectionStat, LogEntry, LogSink,
    MetricPoint, PersistData, ReadyCheckKind, StartFailure, StaticServerConfig, SystemInfo,
    UpdateAppParams, UpdateSortOrderParams, AUTO_RESTART_HINT, MAX_LOGS,
};
use crate::monitor::{begin_run_health, collect_tree, wait_ready};
use crate::static_server;
use crate::tools::{self, PortMapping};
use notify::{
    event::{CreateKind, ModifyKind, RemoveKind},
    Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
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
    instance.log_cursor = None;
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

/// TCP 探测目标是否可用：只填端口，或 host:port（与运行时 `TcpStream::connect` 的写法一致）
fn is_tcp_probe_target(value: &str) -> bool {
    let value = value.trim();
    match value.rsplit_once(':') {
        Some((host, port)) => {
            !host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .is_empty()
                && port.parse::<u16>().is_ok()
        }
        None => value.parse::<u16>().is_ok(),
    }
}

/// HTTP 探测目标是否是带协议的完整地址
fn is_http_probe_target(value: &str) -> bool {
    reqwest::Url::parse(value.trim())
        .map(|url| matches!(url.scheme(), "http" | "https"))
        .unwrap_or(false)
}

/// 校验就绪 / 健康探测配置：选了探测方式却没填目标、或目标的格式运行时必然探测失败时直接拒绝，
/// 否则后端只会每次探测失败，界面永远停在"启动中"、健康检查也形同虚设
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
    for (kind, value, label) in [
        (ready_check, ready_value, "就绪探测"),
        (health_check, health_value, "健康检查"),
    ] {
        let value = value.unwrap_or_default().trim();
        if *kind == ReadyCheckKind::Tcp && !is_tcp_probe_target(value) {
            return Err(format!(
                "{}的 TCP 目标应为端口号（如 5173）或 host:port，当前填写的是「{}」",
                label, value
            ));
        }
        if *kind == ReadyCheckKind::Http && !is_http_probe_target(value) {
            return Err(format!(
                "{}的 HTTP 目标应为以 http:// 或 https:// 开头的完整地址，当前填写的是「{}」",
                label, value
            ));
        }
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

/// 把子进程输出解码成文本：合法 UTF-8 原样返回，否则按系统 ANSI 代码页解码。
///
/// 中文 Windows 上 cmd.exe 的报错（如"'vite' 不是内部或外部命令"）以及
/// Python / Java 等程序写出的字节是 GBK 而不是 UTF-8，一律按 UTF-8 解码
/// 会把中文整段变成占位符。逐行调用，同一输出流里 UTF-8 与 GBK 混行也能各自解对。
pub(crate) fn decode_process_output(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    #[cfg(target_os = "windows")]
    {
        // SAFETY: 无参数，只读取系统的 ANSI 代码页
        let code_page = unsafe { windows_sys::Win32::Globalization::GetACP() };
        decode_with_code_page(code_page, bytes)
    }
    #[cfg(not(target_os = "windows"))]
    {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// 按指定 Windows 代码页解码；转换失败时退回 `from_utf8_lossy`。
#[cfg(target_os = "windows")]
fn decode_with_code_page(code_page: u32, bytes: &[u8]) -> String {
    use windows_sys::Win32::Globalization::MultiByteToWideChar;

    let lossy = || String::from_utf8_lossy(bytes).into_owned();
    let Ok(byte_len) = i32::try_from(bytes.len()) else {
        return lossy();
    };
    // SAFETY: 入参均为有效指针与长度；输出缓冲区按第一次调用返回的长度分配，
    // 第二次调用不会越界写入。该 API 不读写任何 Rust 侧可见的状态。
    unsafe {
        let wide_len = MultiByteToWideChar(
            code_page,
            0,
            bytes.as_ptr(),
            byte_len,
            std::ptr::null_mut(),
            0,
        );
        if wide_len <= 0 {
            return lossy();
        }
        let mut wide = vec![0u16; wide_len as usize];
        let written = MultiByteToWideChar(
            code_page,
            0,
            bytes.as_ptr(),
            byte_len,
            wide.as_mut_ptr(),
            wide_len,
        );
        if written <= 0 {
            return lossy();
        }
        String::from_utf16(&wide[..written as usize]).unwrap_or_else(|_| lossy())
    }
}

/// 读取子进程输出的下一行：行内容写入 `buf`（不含行尾符），返回读到的字节数，0 表示流已结束。
///
/// 行尾可以是 `\n`，也可以是不跟 `\n` 的 `\r`。不能用 `read_until(b'\n')`：
/// curl、git 这类工具的进度条只用 `\r` 原地刷新，要等到下一个 `\n` 才有输出，
/// 日志会迟迟不出现，最后还挤成一行。`\r\n` 算一个行尾——它可能落在两次读取之间，
/// 靠 `after_cr` 记住上一行是以 `\r` 结束的，接下来的 `\n` 就是它的后半段而不是空行
fn read_output_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    after_cr: &mut bool,
) -> std::io::Result<usize> {
    let mut read = 0usize;
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                read += 1;
                match byte[0] {
                    b'\n' if *after_cr => *after_cr = false,
                    b'\n' => break,
                    b'\r' => {
                        *after_cr = true;
                        break;
                    }
                    _ => {
                        *after_cr = false;
                        buf.push(byte[0]);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(read)
}

/// 逐行读取子进程输出并写入日志缓冲。
///
/// 按字节读而不是 `lines().flatten()`：
/// `lines()` 遇到非法 UTF-8 会产出 `Err`，`flatten()` 跳过错误后会继续读取，
/// 一旦子进程持续输出坏字节就会空转；这里读完整行再交给 [`decode_process_output`]，
/// 既不丢后续日志，也只会在真正的 I/O 错误时退出线程
fn pipe_output_to_log<R: std::io::Read + Send + 'static>(
    reader: R,
    log_buf: Arc<Mutex<LogSink>>,
    level: &'static str,
) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut buf: Vec<u8> = Vec::new();
        let mut after_cr = false;
        loop {
            buf.clear();
            match read_output_line(&mut reader, &mut buf, &mut after_cr) {
                Ok(0) => break,
                // 空行不记：除了输出里真实的空行，`\r\r\n` 这类混合行尾也会读出空行
                Ok(_) if buf.is_empty() => continue,
                Ok(_) => {
                    let line = decode_process_output(&buf);
                    log_buf.lock().unwrap().push(level, &line);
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
    #[cfg(target_os = "windows")]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        // 启动命令是一整条交给 cmd 解析的命令行，不是普通参数，必须原样拼进去。
        // 按参数转义的话其中的引号会被改写成 `\"`：`node -e "console.log(1)"`
        // 拿到的是带字面引号的字符串，什么都不输出
        let mut c = Command::new("cmd");
        c.raw_arg("/C").raw_arg(&instance.config.command);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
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
fn is_console_host(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name.eq_ignore_ascii_case("conhost.exe") || name.eq_ignore_ascii_case("openconsole.exe")
}

/// Windows 为崩溃的进程拉起的错误报告进程
fn is_crash_reporter(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name.eq_ignore_ascii_case("werfault.exe") || name.eq_ignore_ascii_case("werfaultsecure.exe")
}

/// 系统为一个进程拉起的辅助进程：控制台宿主、崩溃报告。
///
/// 它们不是用户启动的应用，却可能比所属进程多活几秒。判断"应用还剩哪些进程在跑"时必须排除，
/// 否则一次正常退出或崩溃都会被误报成"还有进程留在后台"
pub(crate) fn is_os_helper_process(name: &std::ffi::OsStr) -> bool {
    is_console_host(name) || is_crash_reporter(name)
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

/// 以 `root_pid` 为根的整棵进程树的 PID（含根自身）。
/// 用于启动后把抢先创建、没赶上 Job Object 继承的进程补登记进去，
/// 见 [`crate::job_object::JobObject::adopt_tree`]
#[cfg(target_os = "windows")]
fn current_tree_pids(root_pid: u32) -> Vec<u32> {
    let mut system = sysinfo::System::new();
    system.refresh_processes(ProcessesToUpdate::All, true);
    collect_tree(&system, Pid::from_u32(root_pid))
        .iter()
        .map(|p| p.as_u32())
        .collect()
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
            // 一拿到句柄就先归入 Job Object：包装进程此后派生的子进程才会自动继承。
            // 此前要等子进程树稳定（0.3~1.5 秒）之后才登记，那时真正干活的进程早已创建、
            // 不在 Job 里——本程序异常退出时随之结束的只有 cmd.exe，应用本身留在后台
            if let Err(e) = job_object.assign_process(&mut child) {
                crate::models::append_error_log(
                    error_log_dir,
                    &format!("无法将进程 {} 分配到 Job Object: {}", pid, e),
                );
            }
            let real_pid = resolve_real_process(pid);
            // 从创建到归入之间抢先创建的子进程不会被追溯，等树稳定后把整棵树补登记一遍；
            // 之后监控任务每轮还会再补，树里再冒出来的进程也不会漏
            #[cfg(target_os = "windows")]
            job_object.adopt_tree(&current_tree_pids(pid));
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
            // 进程由本程序亲手启动：之后的意外退出才归退出自动重启管
            instance.auto_restart_armed = true;
            instance.stopping = false;
            instance.stop_requested_at = None;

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
            // 日志方式的就绪探测只认本次启动之后的输出。游标取在管理器自己写的「启动成功」
            // 那一行之后，关键字不会恰好撞上这一行
            instance.log_cursor = log_buffers
                .lock()
                .unwrap()
                .get(&app_id)
                .map(|buf| buf.lock().unwrap().cursor());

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
/// 阻塞所有其他命令（含 UI 轮询）。这里只在锁内确认状态，spawn 本身放在锁外。
///
/// 实例在 spawn 期间仍然留在 map 里（只打上 `starting` 标记），而不是先摘出来再放回去：
/// 这 0.3~1.5 秒里界面轮询拿到的列表必须仍然包含这个应用，否则卡片会整块消失又出现；
/// 同时标记本身也是互斥闸门，两个并发的启动请求不会各拉起一个进程。
///
/// 返回值与 [`spawn_and_track`] 一致：`None` 成功，`Some(错误原因)` 失败。
pub(crate) fn spawn_and_track_unlocked(
    state: &State<'_, AppState>,
    id: &str,
    tag: &str,
) -> Option<String> {
    let mut instance = {
        let mut apps = state.apps.lock().unwrap();
        let Some(instance) = apps.get_mut(id) else {
            return Some("应用不存在".to_string());
        };
        if instance.starting {
            return Some("应用正在启动中，请稍候".to_string());
        }
        if instance.running {
            return Some("应用已经在运行中".to_string());
        }
        instance.starting = true;
        instance.clone()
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
    instance.starting = false;

    let mut apps = state.apps.lock().unwrap();
    // 失败时 clone 上只多了 exit_reason（启动失败原因），写回后卡片横幅才能展示
    if let Some(current) = apps.get_mut(id) {
        // 配置以当前值为准：spawn 这 0.3~1.5 秒里它可能被别的命令改过（拖拽排序、重新加载配置），
        // 而 clone 是启动前的快照，整个覆盖回去会把那些改动吞掉
        instance.config = current.config.clone();
        *current = instance;
        drop(apps);
        if err.is_none() {
            begin_run_health(&state.health, id);
        }
        return err;
    }
    // 启动期间应用被删除：不再写回，刚拉起的进程一并收掉（Child 句柄刚插进去，一定走得到按句柄结束）
    drop(apps);
    kill_child(
        &state.children,
        id,
        ProcessKey::default(),
        ProcessKey::default(),
    );
    state.children.lock().unwrap().remove(id);
    Some("应用已被删除".to_string())
}

/// 用户发起的启动：单个启动、重启、批量启动都走这里。
///
/// 与自动重启的区别在于先清掉上一轮的探测状态与退出重启额度：上一轮崩溃把额度耗尽后，
/// 手动拉起的进程再挂必须还能被自动重启，提示里承诺过的「手动启动可恢复」说的就是这个
pub(crate) fn start_app_process(
    state: &State<'_, AppState>,
    id: &str,
    tag: &str,
) -> Option<String> {
    state.reset_health(id);
    spawn_and_track_unlocked(state, id, tag)
}

/// 重启流程里"旧进程已结束、新进程还没拉起"的间隙过后，确认没有别的操作插队
/// （手动启动、删除）。插队了就放弃本次重启，交给插队的那个操作
pub(crate) fn is_awaiting_restart(state: &State<'_, AppState>, id: &str) -> bool {
    state
        .apps
        .lock()
        .unwrap()
        .get(id)
        .map(|i| !i.running && !i.starting)
        .unwrap_or(false)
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
                // exit_reason 只说明上一次为什么没在运行：这次起来了就撤掉横幅
                inst.exit_reason = None;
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
            let mut apps = state.apps.lock().unwrap();
            // 实例可能已被并发删除；存在才写日志与失败原因
            if let Some(inst) = apps.get_mut(id) {
                // 端口被占、目录不存在……与命令应用启动失败同样落到实例上：
                // 卡片横幅直接能看到原因，不用翻日志
                inst.exit_reason = Some(format!("启动失败: {}", e));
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

/// 手动停止后的收尾：退出自动重启随之解除，也不留警告横幅。
///
/// `exit_reason` 只用于说明异常退出 / 启动失败：用户自己停掉（或批量关闭、重启）的应用
/// 再挂一个「已关闭」的警告横幅、再弹一条「进程退出通知」，只会把真正的异常提示淹没掉
pub(crate) fn mark_manually_stopped(instance: &mut AppInstance) {
    instance.auto_restart_armed = false;
    instance.exit_reason = None;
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
pub(crate) fn is_process_alive(pid: u32) -> bool {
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

/// 一个进程的身份：PID 加创建时间。单独的 PID 不够，理由见 [`process_identity_matches`]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ProcessKey {
    pub pid: Option<u32>,
    pub start_time: Option<u64>,
}

impl ProcessKey {
    pub(crate) fn new(pid: Option<u32>, start_time: Option<u64>) -> Self {
        Self { pid, start_time }
    }

    /// 是否记录过一个进程（不关心它现在是否还在）
    pub(crate) fn is_recorded(&self) -> bool {
        self.pid.is_some()
    }

    /// 记录的进程是否还在，且确实是当初的那一个
    pub(crate) fn is_alive(&self) -> bool {
        match self.pid {
            Some(pid) => pid_identity_matches(pid, self.start_time),
            None => false,
        }
    }

    /// 记录的进程还在且身份相符时给出它的 PID，之后才能对它下手
    pub(crate) fn alive_pid(&self) -> Option<u32> {
        if self.is_alive() {
            self.pid
        } else {
            None
        }
    }
}

impl AppInstance {
    /// 进程树的根：实际 spawn 出来的包装进程（cmd / shell）。旧数据只记录了主进程，退回主进程
    pub(crate) fn wrapper_key(&self) -> ProcessKey {
        match self.wrapper_pid {
            Some(pid) => ProcessKey::new(Some(pid), self.wrapper_start_time),
            None => self.main_key(),
        }
    }

    /// 主进程：展示给用户、优雅关闭的目标
    pub(crate) fn main_key(&self) -> ProcessKey {
        ProcessKey::new(self.pid, self.start_time)
    }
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

    /// 目标格式在运行时必然探测失败的也要拒绝：此前只在运行时一次次超时，界面永远停在"启动中"
    #[test]
    fn probe_target_with_unusable_format_is_rejected() {
        use crate::models::ReadyCheckKind as Kind;
        // TCP：端口、host:port、带方括号的 IPv6 都可以
        assert!(validate_probe_config(&Kind::Tcp, Some(" 5173 "), &Kind::None, None).is_ok());
        assert!(
            validate_probe_config(&Kind::Tcp, Some("192.168.1.5:8080"), &Kind::None, None).is_ok()
        );
        assert!(validate_probe_config(&Kind::Tcp, Some("[::1]:5173"), &Kind::None, None).is_ok());
        let tcp_err =
            validate_probe_config(&Kind::Tcp, Some("localhost"), &Kind::None, None).unwrap_err();
        assert!(
            tcp_err.contains("就绪探测") && tcp_err.contains("localhost"),
            "{tcp_err}"
        );

        assert!(validate_probe_config(
            &Kind::Http,
            Some("https://example.com/health"),
            &Kind::None,
            None
        )
        .is_ok());
        // 缺协议、或不是 HTTP 协议
        assert!(validate_probe_config(
            &Kind::Http,
            Some("127.0.0.1:5173/health"),
            &Kind::None,
            None
        )
        .is_err());
        assert!(
            validate_probe_config(&Kind::Http, Some("ftp://example.com"), &Kind::None, None)
                .is_err()
        );
        // 日志关键字是任意文本，不做格式校验
        assert!(validate_probe_config(&Kind::Log, Some("Local:"), &Kind::None, None).is_ok());
        // 健康检查走同一套规则，提示里点名是哪一项
        let health_err =
            validate_probe_config(&Kind::None, None, &Kind::Http, Some("localhost")).unwrap_err();
        assert!(health_err.starts_with("健康检查"), "{health_err}");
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
            auto_restart_armed: false,
            starting: false,
            stopping: false,
            stop_requested_at: None,
            log_cursor: None,
        };

        let sink = Arc::new(Mutex::new(LogSink::new(Vec::new(), None)));
        let mut buffers = HashMap::new();
        buffers.insert(config.id.clone(), sink);
        let children = Mutex::new(HashMap::new());
        let job_object = crate::job_object::JobObject::new();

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

/// 起真实的 `cmd /C <命令>`，把「启动 → 登记身份 → 记日志游标 → 整树终止」这条链路连起来验证。
/// 这些都不依赖 Tauri 的 State，纯函数单测又覆盖不到 `taskkill` 与子进程输出的真实行为
#[cfg(all(test, target_os = "windows"))]
mod process_lifecycle_tests {
    use super::*;
    use crate::monitor::surviving_descendants;
    use std::process::Child;
    use std::time::Instant;

    const ID: &str = "lifecycle-test";

    fn instance_of(command: &str) -> AppInstance {
        let config = AppConfig {
            id: ID.to_string(),
            name: "lifecycle".to_string(),
            app_type: AppType::Command,
            command: command.to_string(),
            work_dir: None,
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
            max_health_restarts: 5,
        };
        AppInstance {
            config,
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
            auto_restart_armed: false,
            starting: false,
            stopping: false,
            stop_requested_at: None,
            log_cursor: None,
        }
    }

    /// 起真实进程得到的一整套跟踪状态。`job` 必须活到测试结束：
    /// Job 句柄一关闭，里面的进程就全部结束——这正是它存在的意义
    struct Spawned {
        instance: AppInstance,
        children: Mutex<HashMap<String, Child>>,
        sink: Arc<Mutex<LogSink>>,
        job: crate::job_object::JobObject,
    }

    /// `sink` 是这个应用已有的日志缓冲（可预先放入"上一轮"的输出）
    fn spawn(command: &str, sink: Arc<Mutex<LogSink>>) -> Spawned {
        let mut instance = instance_of(command);
        let mut buffers = HashMap::new();
        buffers.insert(ID.to_string(), sink.clone());
        let children = Mutex::new(HashMap::new());
        let job = crate::job_object::JobObject::new();
        assert!(
            job.is_available(),
            "Job Object 创建失败时整树下线的保证不成立"
        );
        let err = spawn_and_track(
            &mut instance,
            "测试",
            &children,
            &Mutex::new(buffers),
            &job,
            Path::new(""),
        );
        assert!(err.is_none(), "{err:?}");
        Spawned {
            instance,
            children,
            sink,
            job,
        }
    }

    fn fresh_sink() -> Arc<Mutex<LogSink>> {
        Arc::new(Mutex::new(LogSink::new(Vec::new(), None)))
    }

    /// `taskkill` 返回时进程未必已经从进程表消失，给它一点时间
    fn wait_until_gone(pid: u32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while is_process_alive(pid) {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    /// `root` 派生出的第一个子进程（控制台宿主除外），等它出现
    fn first_child_pid(root: u32) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut sys = sysinfo::System::new();
            sys.refresh_processes(ProcessesToUpdate::All, true);
            let child = collect_tree(&sys, Pid::from_u32(root))
                .into_iter()
                .find(|pid| {
                    pid.as_u32() != root
                        && sys
                            .process(*pid)
                            .is_some_and(|p| !is_console_host(p.name()))
                });
            if let Some(pid) = child {
                return pid.as_u32();
            }
            assert!(Instant::now() < deadline, "子进程一直没有出现");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn stop(spawned: &Spawned) {
        let Spawned {
            instance, children, ..
        } = spawned;
        assert!(kill_child(
            children,
            ID,
            instance.wrapper_key(),
            instance.main_key()
        ));
        for pid in [instance.wrapper_pid, instance.pid].into_iter().flatten() {
            assert!(wait_until_gone(pid), "进程 {pid} 应随整棵进程树一起结束");
        }
    }

    fn assert_alive(instance: &AppInstance) {
        for pid in [instance.wrapper_pid, instance.pid].into_iter().flatten() {
            assert!(is_process_alive(pid), "进程 {pid} 应仍在运行");
        }
    }

    /// 启动后登记的是包装进程（树的根）与主进程两个身份，结束时要整棵树收干净
    #[test]
    fn spawned_process_is_tracked_and_killed_as_a_whole_tree() {
        let spawned = spawn("ping -n 60 127.0.0.1", fresh_sink());
        let instance = &spawned.instance;

        assert!(instance.running);
        let wrapper_pid = instance.wrapper_pid.expect("应记录包装进程");
        // `cmd /C ping`：真实进程是 cmd 派生出的 ping，比包装进程深一层
        let main_pid = instance.pid.expect("应记录主进程");
        assert_ne!(wrapper_pid, main_pid);
        assert!(
            pid_identity_matches(wrapper_pid, instance.wrapper_start_time),
            "记录的包装进程身份应能通过校验：启动时记下的创建时间={:?}，此刻查到={:?}",
            instance.wrapper_start_time,
            process_start_time(wrapper_pid)
        );
        assert!(
            pid_identity_matches(main_pid, instance.start_time),
            "记录的主进程身份应能通过校验：启动时记下的创建时间={:?}，此刻查到={:?}",
            instance.start_time,
            process_start_time(main_pid)
        );
        assert!(instance.log_cursor.is_some(), "启动时应记下日志游标");

        stop(&spawned);
    }

    /// Job Object 的全部意义所在：持有 Job 句柄的本程序没了，整棵进程树要跟着一起结束。
    /// 此前包装进程要等子进程树稳定之后才登记进 Job，而 cmd 派生出的真正进程创建在登记之前、
    /// 不会继承——Job 关闭时只有 cmd.exe 死掉，应用本身留在后台
    #[test]
    fn closing_the_job_takes_the_whole_tree_down() {
        let spawned = spawn("ping -n 60 127.0.0.1", fresh_sink());
        let instance = &spawned.instance;
        let (wrapper_pid, main_pid) = (instance.wrapper_pid.unwrap(), instance.pid.unwrap());
        assert_alive(instance);

        // 等价于本程序退出（含异常退出）：最后一个 Job 句柄被关闭
        drop(spawned.job);

        assert!(wait_until_gone(wrapper_pid), "包装进程应随 Job 关闭结束");
        assert!(
            wait_until_gone(main_pid),
            "包装进程派生的子进程也必须在 Job 里，否则本程序异常退出后它会残留在后台"
        );
    }

    /// 已经在跑的进程树也能被补登记：模拟"包装进程登记之前就抢先创建出来"的子进程。
    /// 补登记要幂等——监控任务每轮都会调用它
    #[test]
    fn already_running_tree_can_be_adopted_into_the_job() {
        // 未经 spawn_and_track：这些进程不在任何 Job 里
        let mut child = Command::new("cmd")
            .args(["/C", "ping -n 60 127.0.0.1 > nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let wrapper_pid = child.id();
        let main_pid = first_child_pid(wrapper_pid);

        let job = crate::job_object::JobObject::new();
        assert!(job.is_available());
        assert_eq!(job.adopt_tree(&[wrapper_pid, main_pid]), 2);
        assert_eq!(
            job.adopt_tree(&[wrapper_pid, main_pid]),
            0,
            "已在 Job 里的进程不应被重复登记"
        );
        // 已经不存在的 PID 只是跳过
        assert_eq!(job.adopt_tree(&[u32::MAX]), 0);

        drop(job);
        assert!(wait_until_gone(wrapper_pid));
        assert!(wait_until_gone(main_pid));
        // 回收句柄；走到这里说明包装进程确实结束了（否则 wait 会一直等下去）
        let _ = child.wait();
    }

    /// 日志方式的就绪探测只认本次启动之后的输出：游标要落在真实的启动路径上——
    /// 管理器自己写的「启动成功」之后、子进程输出之前，上一轮留在缓冲区里的关键字不会命中
    #[test]
    fn log_cursor_marks_where_this_run_output_begins() {
        let sink = fresh_sink();
        sink.lock()
            .unwrap()
            .push("info", "上一轮的输出: SERVER_READY");
        let spawned = spawn("echo SERVER_READY && ping -n 60 127.0.0.1 > nul", sink);

        let cursor = spawned.instance.log_cursor.expect("启动时应记下日志游标");
        // 子进程的输出由独立线程读取，等它进入缓冲区
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let guard = spawned.sink.lock().unwrap();
            let window = guard.entries_since(cursor);
            if window.iter().any(|e| e.content.contains("SERVER_READY")) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "本次启动的输出没有进入日志，游标之后只有: {:?}",
                window.iter().map(|e| &e.content).collect::<Vec<_>>()
            );
            // 读取子进程输出的线程要往缓冲区里写，别攥着锁睡
            drop(guard);
            std::thread::sleep(Duration::from_millis(20));
        }

        let sink = spawned.sink.lock().unwrap();
        let lines: Vec<&str> = sink
            .entries_since(cursor)
            .iter()
            .map(|e| e.content.trim())
            .collect();
        assert!(
            lines.contains(&"SERVER_READY"),
            "本次启动的输出应在游标之后的窗口里: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.contains("上一轮")),
            "游标之后的窗口里不该出现上一轮的输出: {lines:?}"
        );

        drop(sink);
        stop(&spawned);
    }

    /// 启动命令是一整条交给 cmd 解析的命令行，其中的引号必须原样到达程序。
    /// 按普通参数转义时引号会被改写成 `\"`：`node -e "console.log(1)"` 拿到的是带字面引号的
    /// 字符串，什么都不输出；`echo "a b"` 会把反斜杠一起打印出来
    #[test]
    fn quotes_in_the_command_reach_the_program_verbatim() {
        let spawned = spawn("echo [\"a b\"] && ping -n 60 127.0.0.1 > nul", fresh_sink());
        let deadline = Instant::now() + Duration::from_secs(5);
        let lines = loop {
            let lines: Vec<String> = spawned
                .sink
                .lock()
                .unwrap()
                .entries
                .iter()
                .map(|e| e.content.trim().to_string())
                .collect();
            if lines.iter().any(|line| line.starts_with('[')) {
                break lines;
            }
            assert!(
                Instant::now() < deadline,
                "命令的输出没有进入日志: {lines:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            lines.contains(&"[\"a b\"]".to_string()),
            "引号应原样到达程序: {lines:?}"
        );
        stop(&spawned);
    }

    /// 进程树里一个还活着的成员：身份加进程名
    #[derive(Debug)]
    struct Detached {
        key: ProcessKey,
        name: String,
    }

    /// 测试失败时也不把 ping 留在后台：析构时把还没结束的收掉（按身份确认，PID 被回收的不动）
    struct Cleanup(Vec<ProcessKey>);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            for key in &self.0 {
                if let Some(pid) = key.alive_pid() {
                    kill_tree(pid);
                }
            }
        }
    }

    /// 起一个 `cmd /C <命令>`（不经 spawn_and_track、不在任何 Job 里），
    /// 等包装进程的子进程（控制台宿主除外）达到 `count` 个再返回。
    /// 返回的 Child 交给调用方，由调用方在测试结束时回收
    #[allow(clippy::zombie_processes)]
    fn spawn_bare_cmd(args: &[&str], count: usize) -> (Child, Vec<Detached>) {
        let mut wrapper = Command::new("cmd")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("cmd 应能启动");
        let root = Pid::from_u32(wrapper.id());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let mut sys = sysinfo::System::new();
            sys.refresh_processes(ProcessesToUpdate::All, true);
            let members: Vec<Detached> = surviving_descendants(&sys, root)
                .into_iter()
                .map(|key| Detached {
                    key,
                    name: sys
                        .process(Pid::from_u32(key.pid.unwrap()))
                        .map(|p| p.name().to_string_lossy().into_owned())
                        .unwrap_or_default(),
                })
                .collect();
            if members.len() == count {
                return (wrapper, members);
            }
            if Instant::now() >= deadline {
                // 失败了也不能把整棵树留在后台
                kill_tree(wrapper.id());
                let _ = wrapper.wait();
                panic!("包装进程的子进程一直是 {members:?}，没到 {count} 个");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 用 `start` 把一个 ping 分离出去：cmd 随即退出，ping 继续在后台跑。
    /// 返回的 Child 是已经退出的包装进程——测试期间一直握着它，包装进程的 PID 就不会被回收，
    /// 与监控任务观察到退出时的情形一致
    fn start_detached_ping() -> (Child, Detached) {
        let (mut wrapper, members) =
            spawn_bare_cmd(&["/C", "start", "/b", "ping", "-n", "60", "127.0.0.1"], 1);
        wait_for_exit(&mut wrapper);
        (wrapper, members.into_iter().next().unwrap())
    }

    /// 等一个 `cmd /C` 包装进程正常退出
    fn wait_for_exit(child: &mut Child) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().expect("应能查询包装进程状态") {
                assert!(status.success(), "包装进程异常退出: {status}");
                return;
            }
            assert!(Instant::now() < deadline, "包装进程没有退出");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `cmd /C start xxx` 会把程序分离出去：cmd 退出，程序继续在后台跑。
    /// 管理器识别这种情况靠的是"包装进程退出后，按父子关系仍能找到它派生的子进程"——
    /// Windows 不改写子进程记录的父 PID。找不到的话，这种命令只会显示成一句普通的「正常退出」，
    /// 用户以为应用挂了，其实它好好地跑在后台
    #[test]
    fn process_started_with_start_outlives_its_wrapper_and_is_found_by_parent_pid() {
        let (mut wrapper, detached) = start_detached_ping();
        let _cleanup = Cleanup(vec![detached.key]);

        assert_eq!(detached.name.to_ascii_lowercase(), "ping.exe");
        assert!(detached.key.is_alive(), "分离出去的进程应仍在后台运行");

        // 没有 Child 句柄（包装进程已经退出）、记录里只有主进程：照样要能把它结束掉
        let children = Mutex::new(HashMap::new());
        assert!(kill_child(
            &children,
            ID,
            ProcessKey::default(),
            detached.key
        ));
        assert!(
            wait_until_gone(detached.key.pid.unwrap()),
            "分离出去的进程应被结束"
        );
        let _ = wrapper.wait();
    }

    /// 监控判定「分离运行」要隔几轮。这几秒里 Child 句柄还在、包装进程已经退出：
    /// 这时用户点关闭，不能只对着已经不在的包装进程执行一遍就报"已关闭"
    #[test]
    fn kill_reaches_the_detached_main_while_the_exited_wrapper_handle_is_held() {
        let (wrapper, detached) = start_detached_ping();
        let _cleanup = Cleanup(vec![detached.key]);

        let children = Mutex::new(HashMap::from([(ID.to_string(), wrapper)]));
        assert!(kill_child(
            &children,
            ID,
            ProcessKey::default(),
            detached.key
        ));
        assert!(
            wait_until_gone(detached.key.pid.unwrap()),
            "分离出去的进程应被结束"
        );
    }

    /// 没有 Child 句柄时要从包装进程整棵树结束，不能只结束主进程：主进程只是树里的一个节点，
    /// 它的兄弟进程（这里是 start 分离出去的另一个 ping）会被留下来，界面上却再没有入口能停掉它
    #[test]
    fn without_a_child_handle_the_whole_tree_is_killed_from_its_root() {
        // 包装进程在前台等 ping#1；ping#2 由 start 分离出去，是 ping#1 的兄弟
        let (mut wrapper, members) = spawn_bare_cmd(
            &[
                "/C",
                "start",
                "/b",
                "ping",
                "-n",
                "60",
                "127.0.0.1",
                "&",
                "ping",
                "-n",
                "60",
                "127.0.0.1",
            ],
            2,
        );
        let keys: Vec<ProcessKey> = members.iter().map(|m| m.key).collect();
        // 记录里只有包装进程和主进程两个身份（与 resolve_real_process 一致：取 PID 最大的子进程）
        let (sibling, main) = (keys[0], keys[1]);
        let root = ProcessKey::new(Some(wrapper.id()), process_start_time(wrapper.id()));
        let _cleanup = Cleanup(keys);

        assert!(root.is_alive());
        let children = Mutex::new(HashMap::new());
        assert!(kill_child(&children, ID, root, main));

        assert!(wait_until_gone(wrapper.id()), "包装进程应被结束");
        assert!(wait_until_gone(main.pid.unwrap()), "主进程应被结束");
        assert!(
            wait_until_gone(sibling.pid.unwrap()),
            "主进程的兄弟进程也要一起结束"
        );
        let _ = wrapper.wait();
    }

    /// 经 start 分离出去的进程同样在 Job Object 里：包装进程登记之后它才被创建，会继承登记。
    /// 所以本程序退出时它也会随之下线，不会永久留在后台
    #[test]
    fn process_started_with_start_is_still_covered_by_the_job() {
        // 第一个 ping 跑 1 秒左右才轮到 start：分离出去的进程创建时，登记早已完成
        let mut wrapper = Command::new("cmd")
            .args([
                "/C",
                "ping",
                "-n",
                "2",
                "127.0.0.1",
                "&",
                "start",
                "/b",
                "ping",
                "-n",
                "60",
                "127.0.0.1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("cmd 应能启动");

        let job = crate::job_object::JobObject::new();
        assert!(job.is_available());
        // 与 spawn_and_track 的顺序一致：spawn 之后立刻登记，不等子进程树稳定
        job.assign_process(&mut wrapper)
            .expect("包装进程应能登记进 Job");

        // 包装进程一退出，就说明 start 已经执行过了
        wait_for_exit(&mut wrapper);

        let detached = {
            let root = Pid::from_u32(wrapper.id());
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let mut sys = sysinfo::System::new();
                sys.refresh_processes(ProcessesToUpdate::All, true);
                if let Some(key) = surviving_descendants(&sys, root).into_iter().next() {
                    break key;
                }
                assert!(
                    Instant::now() < deadline,
                    "包装进程退出后，没按父子关系找到 start 分离出去的 ping"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let _cleanup = Cleanup(vec![detached]);
        assert!(detached.is_alive(), "分离出去的进程应仍在后台运行");

        // 等价于本程序退出（含异常退出）：最后一个 Job 句柄被关闭
        drop(job);

        assert!(
            wait_until_gone(detached.pid.unwrap()),
            "分离出去的进程应随 Job 关闭结束"
        );
        let _ = wrapper.wait();
    }
}

/// 带着真实进程与真实的 AppState 把各个命令跑一遍。
///
/// process_lifecycle_tests 测的是不依赖 Tauri 的函数；这里测的是命令在状态上的完整行为：
/// 实例字段、Child 句柄、落盘文件、应用日志之间的交接是否一致
#[cfg(all(test, target_os = "windows"))]
mod command_flow_tests {
    use super::*;
    use crate::models::test_support::{
        add_test_app, command_app, instance_of, log_lines, wait_for, TestApp,
    };
    use crate::models::PersistData;
    use std::collections::BTreeSet;
    use std::path::Path;

    /// 足够跑完整个测试的常驻进程
    const PING: &str = "ping -n 60 127.0.0.1";

    /// 一个已确认在跑的应用：id 加它的包装进程、主进程
    struct Running {
        id: String,
        wrapper: u32,
        main: u32,
    }

    /// 启动一个应用，等它的进程树确实出现在进程表里
    fn start_ping(test: &TestApp, name: &str) -> Running {
        let state = test.state();
        let id = add_test_app(&state, command_app(name, PING));
        assert!(
            start_app_process(&state, &id, "").is_none(),
            "{name} 应能启动"
        );
        let instance = instance_of(&state, &id);
        assert!(instance.running, "{name} 启动后应在运行");
        let running = Running {
            id,
            wrapper: instance.wrapper_pid.expect("应记录包装进程"),
            main: instance.pid.expect("应记录主进程"),
        };
        wait_for(&format!("{name} 的进程树出现在进程表"), || {
            is_process_alive(running.wrapper) && is_process_alive(running.main)
        });
        running
    }

    /// 整棵进程树是否已经不在
    fn gone(running: &Running) -> bool {
        !is_process_alive(running.wrapper) && !is_process_alive(running.main)
    }

    /// 落盘的 apps.json 里的那个应用
    fn saved_instance(test: &TestApp, id: &str) -> AppInstance {
        let json =
            std::fs::read_to_string(test.data_dir().join("apps.json")).expect("apps.json 应已落盘");
        let data: PersistData = serde_json::from_str(&json).expect("apps.json 应能解析");
        data.apps
            .into_iter()
            .find(|i| i.config.id == id)
            .expect("落盘的配置里应有这个应用")
    }

    /// 启动把整棵树登记好；强制关闭后进程确实没了、句柄释放、内存与落盘都是「已停止」。
    /// 手动关闭的不留警告横幅，也不该再被退出自动重启拉起
    #[tokio::test]
    async fn force_stop_tears_the_tree_down_and_resets_every_record() {
        let test = TestApp::new("force_stop_tears_the_tree_down");
        let state = test.state();
        let running = start_ping(&test, "强制关闭");
        let id = &running.id;

        let started = instance_of(&state, id);
        assert!(
            started.auto_restart_armed,
            "本程序启动的进程，意外退出才归自动重启管"
        );
        assert!(
            started.exit_reason.is_none(),
            "启动成功不该带着上一轮的横幅"
        );
        assert!(
            state.children.lock().unwrap().contains_key(id),
            "应持有 Child 句柄"
        );

        let result = stop_app(state.clone(), id.clone(), true)
            .await
            .expect("stop_app 不该返回 Err");
        assert_eq!(result.msg, "已强制关闭");
        wait_for("强制关闭后整棵进程树结束", || gone(&running));

        let stopped = instance_of(&state, id);
        assert!(!stopped.running);
        assert!(
            stopped.pid.is_none() && stopped.wrapper_pid.is_none(),
            "PID 记录应清空"
        );
        assert!(!stopped.auto_restart_armed, "手动停掉的不该被自动重启拉起");
        assert!(stopped.exit_reason.is_none(), "手动关闭不留警告横幅");
        assert!(
            !state.children.lock().unwrap().contains_key(id),
            "Child 句柄应释放，否则包装进程的 PID 一直被占着"
        );
        let saved = saved_instance(&test, id);
        assert!(
            !saved.running && saved.pid.is_none(),
            "落盘的也应是非运行状态"
        );
        assert!(
            log_lines(&state, id)
                .iter()
                .any(|line| line == "已强制关闭"),
            "应用日志应记下这次关闭"
        );
    }

    /// 控制台进程没有窗口，关闭信号发不出去：应当场回退为强制结束整棵树，
    /// 免得用户每次关闭都要再点一次「强制关闭」
    #[tokio::test]
    async fn normal_close_of_a_console_app_falls_back_to_killing_the_tree() {
        let test = TestApp::new("normal_close_falls_back");
        let state = test.state();
        let running = start_ping(&test, "普通关闭");

        let result = stop_app(state.clone(), running.id.clone(), false)
            .await
            .expect("stop_app 不该返回 Err");
        assert_eq!(result.msg, "已关闭");
        wait_for("回退强制结束后整棵进程树结束", || {
            gone(&running)
        });

        let stopped = instance_of(&state, &running.id);
        assert!(!stopped.running && !stopped.stopping);
        assert!(stopped.exit_reason.is_none());
        let log = log_lines(&state, &running.id);
        assert!(
            log.iter().any(|line| line.contains("改为强制结束进程树")),
            "应说明为什么直接强制结束: {log:?}"
        );
    }

    /// 进程在管理器之外被结束了（任务管理器、自己崩溃）之后用户才点关闭：
    /// 如实报「进程已退出」并复位状态，不能留着一个停不掉的「运行中」
    #[tokio::test]
    async fn closing_an_app_that_already_died_resets_its_state() {
        let test = TestApp::new("closing_an_app_that_already_died");
        let state = test.state();

        for force in [false, true] {
            let running = start_ping(&test, &format!("外部结束{force}"));
            // 模拟外部结束：只杀进程，不经过管理器
            assert!(kill_tree(running.wrapper));
            wait_for("外部结束后整棵进程树消失", || gone(&running));
            assert!(
                instance_of(&state, &running.id).running,
                "管理器还没巡检到，此时仍认为它在运行"
            );

            let result = stop_app(state.clone(), running.id.clone(), force)
                .await
                .expect("stop_app 不该返回 Err");
            assert_eq!(
                result.msg,
                if force {
                    "已强制关闭"
                } else {
                    "进程已退出"
                },
                "force={force}"
            );
            let stopped = instance_of(&state, &running.id);
            assert!(
                !stopped.running && stopped.pid.is_none() && stopped.wrapper_pid.is_none(),
                "force={force}"
            );
            assert!(stopped.exit_reason.is_none(), "用户要的关闭，不留警告");
            assert!(!stopped.auto_restart_armed);
        }
    }

    /// 没东西可停时要说清楚是哪种情况：启动进行到一半时进程可能已经拉起来了，
    /// 这时报「未在运行」会让人以为已经停掉
    #[tokio::test]
    async fn stop_explains_when_there_is_nothing_to_stop() {
        let test = TestApp::new("stop_explains_when_there_is_nothing_to_stop");
        let state = test.state();
        let id = add_test_app(&state, command_app("没在跑", PING));

        for force in [true, false] {
            let result = stop_app(state.clone(), id.clone(), force).await.unwrap();
            assert_eq!(result.msg, "应用未在运行中", "force={force}");
        }

        state.apps.lock().unwrap().get_mut(&id).unwrap().starting = true;
        for force in [true, false] {
            let result = stop_app(state.clone(), id.clone(), force).await.unwrap();
            assert_eq!(result.msg, "应用正在启动中，请稍候再停止", "force={force}");
        }

        let result = stop_app(state.clone(), "不存在的应用".to_string(), true)
            .await
            .unwrap();
        assert_eq!(result.msg, "应用不存在");
    }

    /// 重启 = 结束旧进程 + 拉起新的：旧的必须确实结束，新进程重新登记、重新武装自动重启，
    /// 中间不留「运行中」的旧记录；对已停止的应用，重启等同于启动
    #[tokio::test]
    async fn restart_replaces_the_process_tree() {
        let test = TestApp::new("restart_replaces_the_process_tree");
        let state = test.state();
        let first = start_ping(&test, "重启");
        let id = first.id.clone();

        let result = restart_app(state.clone(), test.handle(), id.clone())
            .await
            .expect("restart_app 不该返回 Err");
        assert_eq!(result.code, 0, "{}", result.msg);

        let instance = instance_of(&state, &id);
        assert!(instance.running);
        let second = Running {
            id: id.clone(),
            wrapper: instance.wrapper_pid.expect("应记录新的包装进程"),
            main: instance.pid.expect("应记录新的主进程"),
        };
        assert_ne!(second.wrapper, first.wrapper, "包装进程应换成新的");
        wait_for("旧进程树结束", || gone(&first));
        wait_for("新进程树在跑", || {
            is_process_alive(second.wrapper) && is_process_alive(second.main)
        });
        assert!(instance.auto_restart_armed, "新一轮运行应重新武装自动重启");
        assert!(
            instance.exit_reason.is_none(),
            "重启是预期内的停启，不该带横幅"
        );
        assert_eq!(
            log_lines(&state, &id)
                .iter()
                .filter(|line| *line == "重启：已关闭旧进程")
                .count(),
            1
        );

        // 已停止的应用：重启就是启动，不该再记一条「已关闭旧进程」
        stop_app(state.clone(), id.clone(), true).await.unwrap();
        wait_for("关闭后进程树结束", || gone(&second));
        let result = restart_app(state.clone(), test.handle(), id.clone())
            .await
            .expect("restart_app 不该返回 Err");
        assert_eq!(result.code, 0, "{}", result.msg);
        let third = instance_of(&state, &id);
        assert!(third.running);
        assert_ne!(third.wrapper_pid, Some(second.wrapper));
        assert_eq!(
            log_lines(&state, &id)
                .iter()
                .filter(|line| *line == "重启：已关闭旧进程")
                .count(),
            1,
            "没在运行的应用被重启时没有旧进程可关"
        );

        stop_app(state.clone(), id, true).await.unwrap();
    }

    /// 批量关闭：每个运行中的应用都要确实结束，结果名单如实反映
    #[tokio::test]
    async fn stop_all_closes_every_running_app() {
        let test = TestApp::new("stop_all_closes_every_running_app");
        let state = test.state();
        let a = start_ping(&test, "批量A");
        let b = start_ping(&test, "批量B");
        // 没在运行的也在名单里，但不该出现在结果里
        add_test_app(&state, command_app("批量C", PING));

        let result = stop_all_apps(state.clone())
            .await
            .expect("stop_all_apps 不该返回 Err");
        let batch = result.data.expect("应返回批量结果");
        let mut names = batch.stopped.clone();
        names.sort();
        assert_eq!(names, ["批量A", "批量B"]);
        assert!(batch.failed.is_empty());
        wait_for("批量关闭后两棵进程树都结束", || {
            gone(&a) && gone(&b)
        });
        for id in [&a.id, &b.id] {
            let instance = instance_of(&state, id);
            assert!(!instance.running);
            assert!(instance.pid.is_none() && !instance.auto_restart_armed);
        }
        assert!(
            state.children.lock().unwrap().is_empty(),
            "Child 句柄应全部释放"
        );
    }

    /// 命令起不来（工作目录不存在）：失败原因要落到卡片横幅并落盘，不能留下「运行中」或「启动中」
    #[tokio::test]
    async fn failed_start_is_reported_on_the_card_and_saved() {
        let test = TestApp::new("failed_start_is_reported_on_the_card_and_saved");
        let state = test.state();
        let mut params = command_app("起不来", PING);
        params.work_dir = Some(
            test.data_dir()
                .join("没有这个目录")
                .to_string_lossy()
                .into_owned(),
        );
        let id = add_test_app(&state, params);

        let result = start_app(state.clone(), test.handle(), id.clone())
            .await
            .expect("start_app 不该返回 Err");
        assert_eq!(result.code, -1);
        assert!(result.msg.starts_with("启动失败:"), "{}", result.msg);

        let instance = instance_of(&state, &id);
        assert!(!instance.running && !instance.starting && instance.pid.is_none());
        let reason = instance.exit_reason.expect("失败原因应落在实例上");
        assert!(reason.starts_with("启动失败:"), "{reason}");
        assert!(
            !instance.auto_restart_armed,
            "没启动成功，没有东西可自动重启"
        );
        assert!(!state.children.lock().unwrap().contains_key(&id));
        // 失败原因也要落盘：重启管理器后横幅还在
        assert_eq!(saved_instance(&test, &id).exit_reason, Some(reason));
    }

    /// 已在运行 / 正在启动时再点启动：直接拒绝，不拉第二份
    #[tokio::test]
    async fn starting_a_running_app_is_rejected() {
        let test = TestApp::new("starting_a_running_app_is_rejected");
        let state = test.state();
        let running = start_ping(&test, "重复启动");
        let id = running.id.clone();

        let result = start_app(state.clone(), test.handle(), id.clone())
            .await
            .expect("start_app 不该返回 Err");
        assert_eq!(result.msg, "应用已经在运行中");
        let instance = instance_of(&state, &id);
        assert_eq!(
            (instance.wrapper_pid, instance.pid),
            (Some(running.wrapper), Some(running.main))
        );
        assert_eq!(state.children.lock().unwrap().len(), 1, "只该有一份进程");

        // 启动进行到一半（还没写回运行状态）时又来一次
        {
            let mut apps = state.apps.lock().unwrap();
            let instance = apps.get_mut(&id).unwrap();
            instance.running = false;
            instance.starting = true;
        }
        let result = start_app(state.clone(), test.handle(), id.clone())
            .await
            .expect("start_app 不该返回 Err");
        assert_eq!(result.msg, "应用正在启动中，请稍候");
        assert_eq!(state.children.lock().unwrap().len(), 1);
    }

    /// 手动启动要恢复被上一轮耗尽的退出自动重启额度：提示里承诺过「手动启动可恢复」
    #[tokio::test]
    async fn manual_start_restores_the_exit_restart_budget() {
        let test = TestApp::new("manual_start_restores_the_exit_restart_budget");
        let state = test.state();
        let id = add_test_app(&state, command_app("额度", PING));
        // 上一轮的崩溃把额度打满了
        state
            .exit_restarts
            .lock()
            .unwrap()
            .insert(id.clone(), vec![now_ts(); 20]);
        state
            .health
            .lock()
            .unwrap()
            .insert(id.clone(), crate::models::HealthState::default());

        assert!(start_app_process(&state, &id, "").is_none());
        assert!(instance_of(&state, &id).running);
        assert!(
            state.exit_restarts.lock().unwrap().is_empty(),
            "手动启动后额度应恢复"
        );
        assert!(
            !state.health.lock().unwrap().contains_key(&id),
            "没配探测的应用，单次运行的探测状态应清掉且不凭空重建"
        );
    }

    /// 静态服务器：起来了记下端口，停了复位；端口被占时失败原因落在横幅上，而不是显示成「运行中」
    #[tokio::test]
    async fn static_server_lifecycle_reports_failures_on_the_card() {
        let test = TestApp::new("static_server_lifecycle");
        let state = test.state();
        // 先占住端口
        let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = blocker.local_addr().unwrap().port();
        let mut params = command_app("静态站", "");
        params.app_type = Some(AppType::StaticServer);
        params.static_server = Some(StaticServerConfig {
            port,
            root_dir: test.data_dir().to_string_lossy().into_owned(),
            spa_mode: false,
            index_file: "index.html".into(),
            proxy_rules: Vec::new(),
            allow_lan: false,
        });
        let id = add_test_app(&state, params);

        let result = start_app(state.clone(), test.handle(), id.clone())
            .await
            .expect("start_app 不该返回 Err");
        assert_eq!(result.code, -1, "{}", result.msg);
        let instance = instance_of(&state, &id);
        assert!(!instance.running);
        let reason = instance.exit_reason.expect("失败原因应落在实例上");
        assert!(reason.starts_with("启动失败:"), "{reason}");

        // 端口腾出来之后能起来，上一次的失败横幅随之撤掉
        drop(blocker);
        let result = start_app(state.clone(), test.handle(), id.clone())
            .await
            .expect("start_app 不该返回 Err");
        assert_eq!(result.code, 0, "{}", result.msg);
        let instance = instance_of(&state, &id);
        assert!(instance.running && instance.ready);
        assert_eq!(instance.server_port, Some(port));
        assert!(instance.exit_reason.is_none());
        // 真的在服务：目录里没有 index.html，应当是 404 而不是连不上
        let response = reqwest::get(format!("http://127.0.0.1:{port}/"))
            .await
            .expect("静态服务器应能访问");
        assert_eq!(response.status().as_u16(), 404);

        let result = stop_app(state.clone(), id.clone(), false)
            .await
            .expect("stop_app 不该返回 Err");
        assert_eq!(result.msg, "静态服务器已停止");
        let instance = instance_of(&state, &id);
        assert!(!instance.running && instance.server_port.is_none());
        assert!(state.running_servers.lock().unwrap().is_empty());
    }

    /// 「清空日志」清的也是落盘的文件：只清内存的话，下次启动回填的历史日志会让它看起来没生效
    #[test]
    fn clearing_logs_leaves_nothing_to_restore_next_time() {
        let test = TestApp::new("clearing_logs");
        let state = test.state();
        let id = add_test_app(&state, command_app("清空日志", PING));
        push_to_buffer(&state.log_buffers, &id, "info", "清空之前的一行");

        let result =
            clear_app_logs(state.clone(), id.clone()).expect("clear_app_logs 不该返回 Err");
        assert_eq!(result.code, 0, "{}", result.msg);
        assert!(log_lines(&state, &id).is_empty());

        let path = state.log_file_path(&instance_of(&state, &id).config);
        assert!(
            crate::models::read_tail_entries(&path, MAX_LOGS).is_empty(),
            "下次启动时不应再回填出清空之前的内容"
        );
    }

    /// 导出再导入的应用一律是「未运行、未在关闭」：stopping 是纯运行期状态，
    /// 跟着配置走的话，导入后它会永远停在「正在关闭」
    #[test]
    fn imported_apps_are_not_stuck_in_the_stopping_state() {
        let source = TestApp::new("imported_apps_stopping_source");
        let source_state = source.state();
        let id = add_test_app(&source_state, command_app("导入导出", PING));
        // 正处在优雅关闭途中、且是本程序亲手启动的（自动重启已武装）时导出
        {
            let mut apps = source_state.apps.lock().unwrap();
            let instance = apps.get_mut(&id).unwrap();
            instance.running = true;
            instance.stopping = true;
            instance.stop_requested_at = Some(1_000);
            instance.pid = Some(4242);
            instance.auto_restart_armed = true;
        }
        let json = export_config(source_state.clone())
            .expect("export_config 不该返回 Err")
            .data
            .expect("应返回导出内容");
        let exported: PersistData = serde_json::from_str(&json).expect("导出内容应能解析");
        assert!(!exported.apps[0].stopping, "导出时可能正处在优雅关闭途中");
        assert!(
            !exported.apps[0].running
                && exported.apps[0].pid.is_none()
                && exported.apps[0].stop_requested_at.is_none()
                && !exported.apps[0].auto_restart_armed,
            "导出的只有配置，不夹带运行期状态"
        );

        let target = TestApp::new("imported_apps_stopping_target");
        let count = import_config(target.state(), json.clone())
            .expect("import_config 不该返回 Err")
            .data
            .expect("应返回导入数量");
        assert_eq!(count, 1);

        let instance = instance_of(&target.state(), &id);
        assert_eq!(instance.config.command, PING, "配置原样带过来");
        assert!(
            !instance.stopping && !instance.running && instance.pid.is_none(),
            "导入的应用一律是「未运行、未在关闭」"
        );
        assert!(
            !instance.auto_restart_armed,
            "导入的应用还没被启动过，否则两秒后就被监控任务拉起"
        );
        // 再导一次应得到同样的内容：导入没有夹带运行期状态
        let again = export_config(target.state())
            .expect("export_config 不该返回 Err")
            .data
            .expect("应返回导出内容");
        assert_eq!(again, json, "导出 → 导入 → 导出应保持不变");
    }

    /// 按正式运行时的注册方式搭一个带窗口的测试应用，命令走真实的 IPC 分发
    struct Ipc {
        test: TestApp,
        webview: tauri::WebviewWindow<tauri::test::MockRuntime>,
    }

    impl Ipc {
        fn new(tag: &str) -> Self {
            let test = TestApp::build(tag, crate::register_commands);
            let webview =
                tauri::WebviewWindowBuilder::new(test.app(), "main", tauri::WebviewUrl::default())
                    .build()
                    .expect("应能创建模拟窗口");
            Self { test, webview }
        }

        /// 发一次调用。`Err` 是分发层拒绝：命令没注册、参数名或类型不对
        fn call(&self, cmd: &str, body: serde_json::Value) -> Result<serde_json::Value, String> {
            let request = tauri::webview::InvokeRequest {
                cmd: cmd.to_string(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: "http://tauri.localhost".parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            };
            tauri::test::get_ipc_response(&self.webview, request)
                .map_err(|rejected| rejected.to_string())
                .and_then(|body| {
                    body.deserialize::<serde_json::Value>()
                        .map_err(|e| e.to_string())
                })
        }

        /// 成功返回的命令：结果统一是 `{ code, data, msg }`
        fn ok(&self, cmd: &str, body: serde_json::Value) -> serde_json::Value {
            let result = self
                .call(cmd, body)
                .unwrap_or_else(|e| panic!("{cmd} 不应被分发层拒绝: {e}"));
            assert_eq!(result["code"], 0, "{cmd} 应成功: {result}");
            result
        }

        /// 按前端表单提交的形状添加一个应用，返回它的 id
        fn add(&self, form: serde_json::Value) -> String {
            let added = self.ok("add_app", serde_json::json!({ "params": form }));
            added["data"]["id"]
                .as_str()
                .expect("应返回新应用的配置")
                .to_string()
        }
    }

    /// lib.rs 里 `tauri::generate_handler![…]` 清单上的命令名
    fn registered_command_names() -> Vec<String> {
        let source = include_str!("lib.rs");
        let (_, list) = source
            .split_once("tauri::generate_handler![")
            .expect("lib.rs 里应有命令清单");
        let list = list.split(']').next().unwrap_or_default();
        list.split(',')
            .map(|item| item.trim().rsplit("::").next().unwrap_or("").to_string())
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// 前端源码里 `invoke('命令名', …)` 用到的全部命令名
    fn frontend_command_names() -> BTreeSet<String> {
        fn visit(dir: &Path, names: &mut BTreeSet<String>) {
            for entry in std::fs::read_dir(dir).expect("应能读取前端源码目录") {
                let path = entry.expect("目录项应可读").path();
                if path.is_dir() {
                    visit(&path, names);
                } else if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("ts" | "vue")
                ) {
                    let source = std::fs::read_to_string(&path).expect("前端源码应是文本");
                    names.extend(invoked_command_names(&source));
                }
            }
        }
        let mut names = BTreeSet::new();
        visit(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../src"),
            &mut names,
        );
        names
    }

    /// 一段前端源码里 `invoke('命令名'` / `invoke<…>('命令名'` 的命令名
    fn invoked_command_names(source: &str) -> Vec<String> {
        let mut names = Vec::new();
        let mut rest = source;
        while let Some(at) = rest.find("invoke") {
            rest = &rest[at + "invoke".len()..];
            let Some(open) = rest.find('(') else {
                continue;
            };
            // invoke 与左括号之间只能是空白或泛型参数，否则是别的标识符（import 语句、注释……）
            let between = rest[..open].trim_start();
            if !between.is_empty() && !between.starts_with('<') {
                continue;
            }
            let args = rest[open + 1..].trim_start();
            let quote = args.chars().next().unwrap_or(' ');
            if quote != '\'' && quote != '"' {
                continue;
            }
            let Some(end) = args[1..].find(quote) else {
                continue;
            };
            names.push(args[1..][..end].to_string());
        }
        names
    }

    /// 挑一个当前空闲的本地端口（监听器随即释放，测试里够用）
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// 前端是通过 IPC 分发调用命令的。这里用的就是正式运行时那份命令清单：
    /// 命令名、参数名、返回值结构都要与前端约定一致；参数名拼错时必须是明确的错误，不能悄悄成功
    #[test]
    fn commands_are_reachable_through_the_ipc_dispatcher() {
        let ipc = Ipc::new("ipc_dispatcher");
        let id = ipc.add(serde_json::json!({ "name": "IPC", "command": PING }));
        let state = ipc.test.state();

        ipc.ok("start_app", serde_json::json!({ "id": id }));
        let first = instance_of(&state, &id);
        assert!(first.running, "IPC 启动后应在运行");

        ipc.ok("restart_app", serde_json::json!({ "id": id }));
        let second = instance_of(&state, &id);
        assert!(second.running, "IPC 重启后应在运行");
        assert_ne!(second.wrapper_pid, first.wrapper_pid, "包装进程应换成新的");

        let stopped = ipc.ok("stop_app", serde_json::json!({ "id": id, "force": true }));
        assert_eq!(stopped["msg"], "已强制关闭", "{stopped}");
        wait_for("两棵进程树都结束", || {
            ![first.wrapper_pid, second.wrapper_pid, first.pid, second.pid]
                .into_iter()
                .flatten()
                .any(is_process_alive)
        });

        let listed = ipc.ok("list_apps", serde_json::json!({}));
        assert_eq!(listed["data"][0]["config"]["id"], id.as_str());
        assert_eq!(listed["data"][0]["running"], false);

        // 参数名拼错：反序列化失败，必须是明确的错误
        let rejected = ipc
            .call("stop_app", serde_json::json!({ "appId": id }))
            .expect_err("参数名不对的调用不能悄悄成功");
        assert!(rejected.contains("invalid args"), "{rejected}");
    }

    /// 前端调用的每个命令都必须在后端注册：漏掉一个，编译期发现不了，
    /// 只在用户点到那个功能时才报「命令不存在」
    #[test]
    fn every_command_the_frontend_calls_is_registered() {
        let registered = registered_command_names();
        assert!(!registered.is_empty(), "没能从 lib.rs 里读出命令清单");

        let missing: Vec<String> = frontend_command_names()
            .into_iter()
            .filter(|name| !registered.contains(name))
            .collect();
        assert!(missing.is_empty(), "前端调用了没注册的命令: {missing:?}");

        // 对照：没注册的命令确实会被分发层拒绝，而不是悄悄返回空值
        let ipc = Ipc::new("ipc_unknown_command");
        let rejected = ipc
            .call("app_m_no_such_command", serde_json::json!({}))
            .expect_err("没注册的命令不能被调用成功");
        assert!(rejected.contains("not found"), "{rejected}");
    }

    /// 调起命令行走真实 IPC 注册与参数分发；失败分支不弹窗，留给测试覆盖参数名和目录错误
    #[test]
    fn open_app_terminal_validates_ipc_calls_without_spawning() {
        let ipc = Ipc::new("ipc_open_app_terminal");

        let missing_app = ipc
            .call(
                "open_app_terminal",
                serde_json::json!({ "id": "missing-id" }),
            )
            .expect("open_app_terminal 应已注册");
        assert_eq!(missing_app["code"], -1);
        assert_eq!(missing_app["msg"], "应用不存在");

        let no_dir = ipc.add(serde_json::json!({
            "name": "无目录终端", "command": PING
        }));
        let missing_dir = ipc
            .call("open_app_terminal", serde_json::json!({ "id": no_dir }))
            .expect("参数名正确时应进入业务校验");
        assert_eq!(missing_dir["code"], -1);
        assert_eq!(missing_dir["msg"], "该应用尚未配置工作目录");

        let rejected = ipc
            .call("open_app_terminal", serde_json::json!({ "appId": no_dir }))
            .expect_err("错误参数名必须被分发层拒绝");
        assert!(rejected.contains("invalid args"), "{rejected}");
    }

    /// 「随管理器启动」一个进程生命周期只跑一次。它由前端页面挂载时触发，而主窗口可能被重建
    /// （WebView2 进程死亡后由监控任务自愈）：页面重新挂载时，用户已经手动停掉的自启动应用
    /// 不能被再拉起来
    #[tokio::test]
    async fn auto_start_runs_once_per_manager_session() {
        let ipc = Ipc::new("ipc_auto_start_once");
        let state = ipc.test.state();
        let id = ipc.add(serde_json::json!({
            "name": "自启动",
            "command": PING,
            "auto_start": true
        }));

        let first = ipc.ok("start_auto_start_apps", serde_json::json!({}));
        assert_eq!(
            first["data"]["started"],
            serde_json::json!(["自启动"]),
            "{first}"
        );
        let started = instance_of(&state, &id);
        let (wrapper, main) = (
            started.wrapper_pid.expect("应记录包装进程"),
            started.pid.expect("应记录主进程"),
        );
        stop_app(state.clone(), id.clone(), true)
            .await
            .expect("stop_app 不该返回 Err");
        wait_for("手动关闭后进程树结束", || {
            !is_process_alive(wrapper) && !is_process_alive(main)
        });

        let again = ipc.ok("start_auto_start_apps", serde_json::json!({}));
        assert_eq!(again["data"]["started"], serde_json::json!([]), "{again}");
        assert!(
            !instance_of(&state, &id).running,
            "手动停掉的不该因为页面重新挂载被再拉起来"
        );
    }

    /// 批量启动与随管理器启动：命令应用和静态服务器都按配置的顺序启动，起不来的单独报告原因；
    /// 随管理器启动只管勾选了的，全部启动跳过已经在跑的；配置的启动延迟照常生效
    #[test]
    fn batch_start_reports_started_and_failed_apps() {
        let ipc = Ipc::new("ipc_batch_start");
        let state = ipc.test.state();
        let mut broken =
            serde_json::json!({ "name": "自动坏", "command": PING, "auto_start": true });
        broken["work_dir"] =
            serde_json::json!(ipc.test.data_dir().join("没有这个目录").to_string_lossy());
        let auto =
            ipc.add(serde_json::json!({ "name": "自动甲", "command": PING, "auto_start": true }));
        let broken = ipc.add(broken);
        let manual = ipc.add(serde_json::json!({
            "name": "手动丙", "command": PING, "auto_start": false, "delay_seconds": 1
        }));
        let port = free_port();
        std::fs::write(
            ipc.test.data_dir().join("index.html"),
            "<h1>批量启动的静态站</h1>",
        )
        .unwrap();
        let site = ipc.add(serde_json::json!({
            "name": "静态站",
            "app_type": "StaticServer",
            "command": "",
            "auto_start": true,
            "static_server": {
                "port": port,
                "root_dir": ipc.test.data_dir().to_string_lossy(),
                "spa_mode": false,
                "index_file": "index.html",
                "proxy_rules": []
            }
        }));

        let auto_started = ipc.ok("start_auto_start_apps", serde_json::json!({}));
        assert_eq!(
            auto_started["data"]["started"],
            serde_json::json!(["自动甲", "静态站"]),
            "{auto_started}"
        );
        let failed = auto_started["data"]["failed"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(failed.len(), 1, "{auto_started}");
        assert_eq!(failed[0]["name"], "自动坏", "{failed:?}");
        assert!(
            failed[0]["reason"].as_str().is_some_and(|r| !r.is_empty()),
            "起不来的要带上原因: {failed:?}"
        );
        assert!(instance_of(&state, &auto).running);
        assert!(!instance_of(&state, &broken).running);
        assert!(
            !instance_of(&state, &manual).running,
            "没勾选随管理器启动的不该被带上"
        );
        let served = instance_of(&state, &site);
        assert!(served.running && served.server_port == Some(port));
        let page = tauri::async_runtime::block_on(async {
            reqwest::get(format!("http://127.0.0.1:{port}/"))
                .await
                .expect("静态服务器应能访问")
                .text()
                .await
                .unwrap()
        });
        assert!(page.contains("批量启动的静态站"), "{page}");

        let began = std::time::Instant::now();
        let all = ipc.ok("start_all_apps", serde_json::json!({}));
        assert!(
            began.elapsed() >= std::time::Duration::from_secs(1),
            "配置的 1 秒启动延迟应生效"
        );
        assert_eq!(
            all["data"]["started"],
            serde_json::json!(["手动丙"]),
            "已经在跑的跳过: {all}"
        );
        assert_eq!(
            all["data"]["failed"].as_array().map(Vec::len),
            Some(1),
            "起不来的再报一次: {all}"
        );
        assert!(instance_of(&state, &manual).running);

        let stopped = ipc.ok("stop_all_apps", serde_json::json!({}));
        let mut names: Vec<&str> = stopped["data"]["stopped"]
            .as_array()
            .expect("应返回批量关闭结果")
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["手动丙", "自动甲", "静态站"], "{stopped}");
        assert!(
            stopped["data"]["failed"].as_array().unwrap().is_empty(),
            "{stopped}"
        );
        for id in [&auto, &manual, &site] {
            assert!(!instance_of(&state, id).running, "{id} 应已关闭");
        }
    }
}

#[cfg(test)]
mod decode_tests {
    use super::*;

    /// UTF-8（含纯 ASCII）输出必须原样保留：Node / Go 等程序以及本来就输出 UTF-8 的工具都走这条路径
    #[test]
    fn utf8_output_passes_through() {
        assert_eq!(decode_process_output(b""), "");
        assert_eq!(
            decode_process_output(b"  VITE v8.4.0  ready in 312 ms\r\n"),
            "  VITE v8.4.0  ready in 312 ms\r\n"
        );
        assert_eq!(
            decode_process_output("构建完成 ✓\r\n".as_bytes()),
            "构建完成 ✓\r\n"
        );
    }

    /// 中文 Windows 上 cmd.exe 的报错是 GBK：此前按 UTF-8 解码，整行中文都变成占位符（即界面上的乱码）。
    /// 固定用 936 代码页断言，结果不受运行测试的机器系统区域设置影响
    #[cfg(target_os = "windows")]
    #[test]
    fn gbk_output_is_decoded_by_code_page() {
        // "'vite' 不是内部或外部命令" 的 GBK 编码
        const GBK: &[u8] =
            b"'vite' \xb2\xbb\xca\xc7\xc4\xda\xb2\xbf\xbb\xf2\xcd\xe2\xb2\xbf\xc3\xfc\xc1\xee";

        assert_eq!(decode_with_code_page(936, GBK), "'vite' 不是内部或外部命令");
    }
}

#[cfg(test)]
mod config_validation_tests {
    use super::*;

    /// 开了文件变更自动重启却没有任何目录可看时必须拒绝：
    /// 否则开关是开着的，后端却什么都不监控，用户以为改动会生效
    #[test]
    fn watch_restart_requires_a_directory() {
        let watch_on = |work_dir: Option<&str>, dirs: Option<&[String]>| {
            validate_app_config(
                &AppType::Command,
                "web",
                "npm run dev",
                work_dir,
                true,
                dirs,
                None,
            )
        };
        assert_eq!(
            watch_on(None, None).unwrap_err(),
            "已开启文件变更自动重启，请填写监控目录或工作目录"
        );
        // 只有空白目录等同于没填
        let blank = vec!["   ".to_string()];
        assert!(watch_on(None, Some(&blank)).is_err());
        assert!(watch_on(Some("D:/proj"), None).is_ok());
        let dirs = vec!["D:/src".to_string()];
        assert!(watch_on(None, Some(&dirs)).is_ok());
        // 没开监控时不要求目录
        assert!(validate_app_config(
            &AppType::Command,
            "web",
            "npm run dev",
            None,
            false,
            None,
            None
        )
        .is_ok());
    }

    /// 新增与编辑共用同一套基础校验：此前编辑接口不检查空名称、空命令和静态服务器配置
    #[test]
    fn blank_names_and_commands_are_rejected() {
        assert_eq!(
            validate_app_config(
                &AppType::Command,
                "  ",
                "npm run dev",
                None,
                false,
                None,
                None
            )
            .unwrap_err(),
            "名称不能为空"
        );
        assert_eq!(
            validate_app_config(&AppType::Command, "web", "   ", None, false, None, None)
                .unwrap_err(),
            "命令不能为空"
        );
        assert_eq!(
            validate_app_config(&AppType::StaticServer, "web", "", None, false, None, None)
                .unwrap_err(),
            "静态服务器配置不能为空"
        );
    }
}

#[cfg(test)]
mod watch_filter_tests {
    use super::*;
    use notify::event::{DataChange, ModifyKind};

    fn is_ignored(kind: EventKind, paths: &[&str], roots: &[&str]) -> bool {
        let mut event = Event::new(kind);
        event.paths = paths.iter().map(std::path::PathBuf::from).collect();
        let roots: Vec<String> = roots.iter().map(|r| r.to_string()).collect();
        is_ignored_watch_event(&event, &roots)
    }

    fn modify() -> EventKind {
        EventKind::Modify(ModifyKind::Data(DataChange::Any))
    }

    /// 依赖、构建产物、版本控制目录和日志 / 临时文件的变动不代表源码变了：
    /// 不忽略的话，安装依赖、切分支会把应用反复重启，应用自己写日志也会触发重启
    #[test]
    fn dependency_build_vcs_and_temp_files_are_ignored() {
        assert!(is_ignored(
            modify(),
            &["D:/proj/node_modules/vue/index.js"],
            &["D:/proj"]
        ));
        assert!(is_ignored(
            modify(),
            &["D:/proj/.git/objects/ab/1234"],
            &["D:/proj"]
        ));
        assert!(is_ignored(
            EventKind::Create(CreateKind::Folder),
            &["D:/proj/dist"],
            &["D:/proj"]
        ));
        assert!(is_ignored(
            EventKind::Remove(RemoveKind::Folder),
            &["D:/proj/target"],
            &["D:/proj"]
        ));
        assert!(is_ignored(
            modify(),
            &["D:/proj/src/debug.log"],
            &["D:/proj"]
        ));
        assert!(is_ignored(
            modify(),
            &["D:/proj/src/.main.rs.swp"],
            &["D:/proj"]
        ));
        assert!(is_ignored(
            modify(),
            &["D:/proj/src/main.rs~"],
            &["D:/proj"]
        ));
        assert!(is_ignored(
            modify(),
            &["D:/proj/src/.DS_Store"],
            &["D:/proj"]
        ));

        assert!(!is_ignored(
            modify(),
            &["D:/proj/src/main.rs"],
            &["D:/proj"]
        ));
        // 文件名只是以 build 开头
        assert!(!is_ignored(modify(), &["D:/proj/build.rs"], &["D:/proj"]));
        // 编辑器的「写临时文件再改名」：目标是真实源码文件，不能因为其中一个路径被忽略而整条丢掉
        assert!(!is_ignored(
            EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::Both)),
            &["D:/proj/src/.main.rs.tmp", "D:/proj/src/main.rs"],
            &["D:/proj"]
        ));
        // 不带路径的事件无法判断，一律不忽略
        assert!(!is_ignored(modify(), &[], &["D:/proj"]));
    }

    /// 目录规则只作用于「确实是目录」的那一段：`build`、`out` 这类名字也可能是脚本文件
    /// （`./build`），不能一并忽略
    #[test]
    fn dir_rules_do_not_apply_to_plain_files_with_the_same_name() {
        assert!(!is_ignored_watch_path(Path::new("build"), false));
        assert!(is_ignored_watch_path(Path::new("build"), true));
        assert!(!is_ignored_watch_path(Path::new("scripts/out"), false));
        assert!(is_ignored_watch_path(Path::new("scripts/out"), true));
        // 监控根目录本身（相对路径为空）
        assert!(!is_ignored_watch_path(Path::new(""), true));
    }

    /// Windows 上目录里增删条目时，目录自身也会收到一次 Modify（路径是目录而不是条目）。
    /// 这种通知必须丢弃，否则往目录里写一个被忽略的临时文件，仍会通过它触发重启
    #[test]
    fn directory_content_change_notifications_are_dropped() {
        let temp = std::env::temp_dir();
        let dir_path = temp.join(format!("appm-dir-notify-{}", std::process::id()));
        std::fs::create_dir_all(&dir_path).unwrap();
        let root = temp.to_string_lossy();
        let roots = &[root.as_ref()];
        let dir = dir_path.to_string_lossy().to_string();
        let dir: &str = &dir;

        // 目录自身的「内容有变动」通知
        assert!(is_ignored(modify(), &[dir], roots));
        // 目录里新建的条目有自己的事件：被忽略的文件不触发，源码文件照常触发
        assert!(is_ignored(modify(), &[&format!("{dir}/app.log")], roots));
        assert!(!is_ignored(modify(), &[&format!("{dir}/main.rs")], roots));
        // 目录重命名带着名字信息，不能当成内容变动丢掉
        assert!(!is_ignored(
            EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::Both)),
            &[dir, &format!("{dir}/renamed")],
            roots
        ));
        let _ = std::fs::remove_dir(&dir_path);
    }

    /// 用户单独把子目录加为监控目录时，外层根目录的忽略规则不能把它连带吃掉
    #[test]
    fn deeper_watch_root_wins_over_outer_ignore_rules() {
        let roots = &["D:/proj", "D:/proj/dist"];
        assert!(!is_ignored(modify(), &["D:/proj/dist/app.js"], roots));
        // 更深一层的被忽略目录仍然忽略
        assert!(is_ignored(
            modify(),
            &["D:/proj/dist/node_modules/x.js"],
            roots
        ));
        assert!(!is_ignored(modify(), &["D:/proj/src/app.js"], roots));
        // 不在任何监控根目录下：无从判断，不忽略
        assert!(!is_ignored(modify(), &["E:/other/dist/app.js"], roots));
    }

    /// 「等待安静」要把积压的事件全部消费掉；通道断开（watcher 被移除）时必须如实告知
    #[test]
    fn quiet_wait_drains_pending_events_and_reports_disconnect() {
        let (tx, rx) = mpsc::channel::<Result<Event, notify::Error>>();
        for _ in 0..3 {
            tx.send(Ok(Event::new(modify()))).unwrap();
        }
        assert!(wait_until_quiet(&rx, Duration::from_millis(30)));
        // 积压的事件已被消费
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

        drop(tx);
        assert!(!wait_until_quiet(&rx, Duration::from_millis(30)));
    }
}

#[cfg(test)]
mod log_reader_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Read;

    /// 按 `pipe_output_to_log` 的口径把一段输出切成了哪些行
    fn collect_lines(input: &'static [u8]) -> Vec<String> {
        let mut reader = BufReader::new(input);
        let mut after_cr = false;
        let mut lines = Vec::new();
        loop {
            let mut buf = Vec::new();
            match read_output_line(&mut reader, &mut buf, &mut after_cr) {
                Ok(0) => break,
                Ok(_) if buf.is_empty() => continue,
                Ok(_) => lines.push(decode_process_output(&buf)),
                Err(e) => panic!("读取失败: {e}"),
            }
        }
        lines
    }

    /// 行尾可以是 `\n`，也可以是只用来原地刷新的 `\r`
    #[test]
    fn lines_end_with_newline_or_bare_carriage_return() {
        assert_eq!(collect_lines(b"line1\r\nline2\n"), ["line1", "line2"]);
        assert_eq!(
            collect_lines(b"no trailing newline"),
            ["no trailing newline"]
        );
        assert_eq!(collect_lines(b"a\rb"), ["a", "b"]);
        // 进度条：每一段刷新都要成为一行
        assert_eq!(
            collect_lines(b"progress 10%\rprogress 50%\rprogress 100%\r\n"),
            ["progress 10%", "progress 50%", "progress 100%"]
        );
    }

    /// 只用 `\r` 刷新的进度必须在 `\r` 出现时立刻进日志，而不是等到下一个 `\n`：
    /// 读取器交出第一段后就不再有数据，日志里也必须已经有这一行
    #[test]
    fn carriage_return_progress_is_flushed_without_waiting_for_newline() {
        /// 先交出已有的一段，之后的读取阻塞在通道上，直到测试放行；通道关闭即流结束
        struct GatedReader {
            pending: VecDeque<Vec<u8>>,
            more: mpsc::Receiver<Vec<u8>>,
        }
        impl Read for GatedReader {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let chunk = match self.pending.pop_front() {
                    Some(chunk) => chunk,
                    None => match self.more.recv() {
                        Ok(chunk) => chunk,
                        Err(_) => return Ok(0),
                    },
                };
                let n = chunk.len().min(out.len());
                out[..n].copy_from_slice(&chunk[..n]);
                if n < chunk.len() {
                    self.pending.push_front(chunk[n..].to_vec());
                }
                Ok(n)
            }
        }

        let sink = Arc::new(Mutex::new(LogSink::new(Vec::new(), None)));
        let (tx, rx) = mpsc::channel();
        let reader = GatedReader {
            pending: VecDeque::from(vec![b"downloading 50%\r".to_vec()]),
            more: rx,
        };
        pipe_output_to_log(reader, sink.clone(), "info");

        let contents = || {
            sink.lock()
                .unwrap()
                .entries
                .iter()
                .map(|e| e.content.clone())
                .collect::<Vec<_>>()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while contents() != ["downloading 50%"] {
            assert!(
                Instant::now() < deadline,
                "只收到 \\r 时也应立刻写入日志，实际: {:?}",
                contents()
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        tx.send(b"done\n".to_vec()).unwrap();
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while contents() != ["downloading 50%", "done"] {
            assert!(
                Instant::now() < deadline,
                "后续输出到达、流结束之后应写入第二行，实际: {:?}",
                contents()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// 强制终止应用的整棵进程树，返回是否确认进程已经不在。
///
/// 只保留强制终止这一种行为：优雅关闭（先发信号、等待退出）由 stop_app 直接走
/// [`kill_gracefully`]，此前这里的非强制分支没有任何调用方
pub(crate) fn kill_child(
    children: &Mutex<HashMap<String, std::process::Child>>,
    id: &str,
    wrapper: ProcessKey,
    main: ProcessKey,
) -> bool {
    let mut children = children.lock().unwrap();
    let Some(child) = children.get_mut(id) else {
        return kill_recorded_tree(wrapper, main);
    };
    let pid = child.id();
    let wrapper_was_alive = is_process_alive(pid);
    // 递归终止整棵进程树
    let tree_killed = kill_tree(pid);
    let _ = child.kill();
    // taskkill 可能报告失败但进程已实际退出，以存活状态为准
    let wrapper_gone = tree_killed || !is_process_alive(pid);
    if wrapper_was_alive {
        return wrapper_gone;
    }
    // 包装进程在调用之前就已经退出：它名下没有树可结束，主进程却可能还在——
    // 命令把程序分离了出去，监控要隔几秒才判定，这中间用户点关闭走的就是这里。
    // 照样报"已关闭"的话，程序会毫无提示地留在后台
    wrapper_gone && kill_recorded_tree(ProcessKey::default(), main)
}

/// 没有进程句柄可依时（进程由上次会话遗留、load_apps 只恢复了身份），按记录的身份结束进程，
/// 返回记录的进程是否都已不在。
///
/// 先结束包装进程的整棵树：主进程只是树中的一个节点，`concurrently`、`npm run dev`
/// 这类命令下它还有兄弟进程，只对主进程下手会留下一半。包装进程已经不在、
/// 主进程还在（被系统接管成孤儿）时才单独对主进程下手
fn kill_recorded_tree(wrapper: ProcessKey, main: ProcessKey) -> bool {
    if let Some(pid) = wrapper.alive_pid() {
        return kill_tree(pid);
    }
    if let Some(pid) = main.alive_pid() {
        return kill_tree(pid);
    }
    // 记录过的进程都已不在，或 PID 已被回收给别的进程：视为已关闭，由调用方重置状态。
    // 从没记录过进程的，没有依据说它"已关闭"
    wrapper.is_recorded() || main.is_recorded()
}

/// [`stop_for_restart`] 的结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OldProcess {
    /// 应用本来就没在运行，没有旧进程要结束
    NotRunning,
    /// 旧进程已确认结束
    Stopped,
    /// 调用方要求"只在运行中时重启"，而它当前不是（已停止 / 正在启动 / 正在关闭）
    Skipped,
}

/// 重启命令应用的第一步：结束旧进程。
///
/// `only_if_running` 为 true 时，应用不在"运行中且状态稳定"就什么都不做（返回 `Skipped`）：
/// 健康检查与文件变更触发的重启只该重启一个确实在跑的应用，否则用户刚停掉的应用会被一次
/// 过期的判定重新拉起。为 false 时没在运行也照常往下走——手动重启一个已停止的应用等同于启动它。
///
/// 旧进程终止失败时把实例原样写回并返回错误原因。三条重启路径此前都不看 `kill_child` 的返回值，
/// 终止失败照样拉起新进程：新进程多半因端口被占起不来，旧进程则成了一棵没人管的进程树——
/// 实例已被重置成「已停止」，界面上再没有入口能停掉它
///
/// 这里不动文件监控。文件变更触发的重启就是监控线程自己执行的：在它手里把 watcher 摘掉，
/// 事件通道随之断开、线程退出，这次重启之后再改文件就没有任何反应了——「改动自动重启」
/// 每次启动后只生效一次。需要作废监控的调用方（手动重启、健康检查重启）自己摘，
/// 并在拉起新进程后重新挂一个
pub(crate) fn stop_for_restart(
    state: &State<'_, AppState>,
    id: &str,
    only_if_running: bool,
) -> Result<OldProcess, String> {
    let snapshot = {
        let mut apps = state.apps.lock().unwrap();
        let Some(instance) = apps.get_mut(id) else {
            return Err("应用不存在".to_string());
        };
        // 状态在这里一次性判定并落定：检查与重置之间不留窗口，并发的启动 / 停止插不进来
        if only_if_running && (!instance.running || instance.stopping) {
            return Ok(OldProcess::Skipped);
        }
        if instance.starting {
            return Err("应用正在启动中，请稍候".to_string());
        }
        if !instance.running {
            return Ok(OldProcess::NotRunning);
        }
        let snapshot = instance.clone();
        reset_instance_running_state(instance);
        // 重启是预期内的停启，中间这一小段「未运行」不该挂警告横幅、触发退出通知
        instance.exit_reason = None;
        snapshot
    };

    if kill_child(
        &state.children,
        id,
        snapshot.wrapper_key(),
        snapshot.main_key(),
    ) {
        state.children.lock().unwrap().remove(id);
        return Ok(OldProcess::Stopped);
    }

    // 旧进程还活着：恢复重启前的状态，它仍然可查、可停
    push_to_buffer(
        &state.log_buffers,
        id,
        "error",
        "重启中止：旧进程终止失败，应用保持运行",
    );
    let mut apps = state.apps.lock().unwrap();
    if let Some(current) = apps.get_mut(id) {
        if !current.running && !current.starting {
            *current = snapshot;
        }
    }
    Err("旧进程终止失败，应用仍在运行，可尝试强制关闭".to_string())
}

pub(crate) fn stop_file_watcher(state: &State<'_, AppState>, id: &str) {
    state.file_watchers.lock().unwrap().remove(id);
}

/// 文件变更后，等事件流安静多久再重启。
/// 保存一个文件往往产生「临时文件 → 写入 → 改名」好几个事件，git 操作、批量格式化更是一大批；
/// 等安静下来再动手，一批改动只重启一次
const WATCH_QUIET_BEFORE_RESTART: Duration = Duration::from_millis(1000);

/// 文件监控默认忽略的目录名（按路径段比较，不区分大小写）：版本控制、依赖、构建产物与工具缓存。
///
/// 这些目录里的变动不代表源码变了，而且往往一次产生成百上千个事件：
/// `npm install`、`git checkout` 期间会把应用反复重启；`cargo run` 这类边运行边往
/// `target/` 写产物的命令，更会陷入「编译 → 触发重启 → 再编译」的死循环
const WATCH_IGNORED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".idea",
    ".vscode",
    "node_modules",
    "bower_components",
    "dist",
    "build",
    "out",
    "target",
    "coverage",
    ".next",
    ".nuxt",
    ".output",
    ".svelte-kit",
    ".astro",
    ".turbo",
    ".parcel-cache",
    ".cache",
    "__pycache__",
    ".venv",
    "venv",
    ".mypy_cache",
    ".pytest_cache",
    ".tox",
    ".gradle",
];

/// 默认忽略的文件名（小写比较）：系统在目录里自动生成的杂项文件
const WATCH_IGNORED_FILES: &[&str] = &[".ds_store", "thumbs.db", "desktop.ini"];

/// 默认忽略的文件名后缀（小写比较）：日志、运行期临时文件、编辑器的交换 / 备份文件。
/// 否则应用往被监控目录里写一行日志，就会被重启一次
const WATCH_IGNORED_FILE_SUFFIXES: &[&str] = &[
    ".log",
    ".tmp",
    ".temp",
    ".pid",
    ".bak",
    "~",
    ".swp",
    ".swo",
    "___jb_tmp___",
    "___jb_old___",
];

fn is_ignored_watch_dir(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    WATCH_IGNORED_DIRS
        .iter()
        .any(|dir| name.eq_ignore_ascii_case(dir))
}

fn is_ignored_watch_file(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_lowercase();
    WATCH_IGNORED_FILES.contains(&name.as_str())
        || WATCH_IGNORED_FILE_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

/// 事件路径的最后一段是不是目录。路径已经不存在时（删除事件）按事件类型判断
fn watch_path_is_dir(path: &Path, kind: &EventKind) -> bool {
    path.is_dir()
        || matches!(
            kind,
            EventKind::Remove(RemoveKind::Folder) | EventKind::Create(CreateKind::Folder)
        )
}

/// 事件路径相对「命中的监控根目录」的部分。多个根目录都匹配时取最深的那个：
/// 用户单独把某个子目录加为监控目录时，外层根目录的忽略规则不会把它连带吃掉。
/// 不在任何根目录下时返回 `None`（调用方按「不忽略」处理）
fn relative_to_watch_root<'a>(path: &'a Path, roots: &[String]) -> Option<&'a Path> {
    roots
        .iter()
        .filter_map(|root| path.strip_prefix(root).ok())
        .min_by_key(|relative| relative.components().count())
}

/// 相对监控根目录的路径是否属于默认忽略的范围。
///
/// 目录规则只用在「确实是目录」的那一段上：`build`、`out` 这类名字也可能是脚本文件
/// （`./build`），不能一并忽略
fn is_ignored_watch_path(relative: &Path, last_is_dir: bool) -> bool {
    let mut parts: Vec<std::path::Component> = relative.components().collect();
    let Some(std::path::Component::Normal(last)) = parts.pop() else {
        return false;
    };
    if parts.iter().any(
        |part| matches!(part, std::path::Component::Normal(name) if is_ignored_watch_dir(name)),
    ) {
        return true;
    }
    if last_is_dir {
        is_ignored_watch_dir(last)
    } else {
        is_ignored_watch_file(last)
    }
}

/// 事件是不是「目录里的条目有增减」带来的目录自身变动通知。
///
/// Windows 上往目录里新建 / 删除条目时，目录本身也会收到一次 Modify（路径是目录而不是条目），
/// 条目自己另有 Create / Remove 事件。这种通知只说明「目录内容变了」，不说明哪个文件变了：
/// 不丢弃的话，往目录里写一个被忽略的临时文件，照样会触发重启。
/// 目录的重命名（带名字信息）不在此列
fn is_dir_content_change(event: &Event) -> bool {
    // 目录的重命名（带名字信息）不在此列
    if !matches!(
        event.kind,
        EventKind::Modify(
            ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Other
        )
    ) {
        return false;
    }
    !event.paths.is_empty() && event.paths.iter().all(|path| path.is_dir())
}

/// 事件是否应当直接丢弃、不进重启队列：目录自身的内容变动通知，
/// 或者涉及的所有路径都在默认忽略的范围内
fn is_ignored_watch_event(event: &Event, roots: &[String]) -> bool {
    is_dir_content_change(event)
        || (!event.paths.is_empty()
            && event.paths.iter().all(|path| {
                relative_to_watch_root(path, roots).is_some_and(|relative| {
                    is_ignored_watch_path(relative, watch_path_is_dir(path, &event.kind))
                })
            }))
}

/// 等事件流安静下来（连续 `quiet` 时长没有新事件）。
/// 返回 false 表示通道已断开：watcher 已被移除，调用方应当退出线程
fn wait_until_quiet(rx: &mpsc::Receiver<Result<Event, notify::Error>>, quiet: Duration) -> bool {
    loop {
        match rx.recv_timeout(quiet) {
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => return true,
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// 文件变更后重启命令应用：关掉旧进程再拉起。
///
/// 这条路径由文件监控线程自己执行，所以重启期间监控必须留着（见 [`stop_for_restart`]），
/// 否则这次重启就是它做的最后一件事。
///
/// 返回 false 表示应用已被删除，监控线程应当退出
fn restart_on_file_change(
    state: &State<'_, AppState>,
    id: &str,
    rx: &mpsc::Receiver<Result<Event, notify::Error>>,
) -> bool {
    {
        let apps_map = state.apps.lock().unwrap();
        if !apps_map.contains_key(id) {
            return false;
        }
    }
    // 只重启确实在跑的应用：已经停了、正在启动或正在关闭的没有可重启的对象；
    // 旧进程终止失败的原因已由 stop_for_restart 写进应用日志
    if stop_for_restart(state, id, true) != Ok(OldProcess::Stopped) {
        return true;
    }
    push_to_buffer(&state.log_buffers, id, "info", "文件变更，准备自动重启...");
    std::thread::sleep(Duration::from_millis(500));
    // 从杀进程到此刻积压的事件都发生在新进程启动之前，新进程启动时看到的已经是最新文件；
    // 清掉它们，避免同一批变更紧接着再触发一次重启
    while rx.try_recv().is_ok() {}
    match spawn_and_track_unlocked(state, id, "自动重启") {
        None => push_to_buffer(&state.log_buffers, id, "info", "文件变更自动重启成功"),
        Some(err) => push_to_buffer(
            &state.log_buffers,
            id,
            "error",
            &format!("文件变更自动重启失败: {}", err),
        ),
    }
    true
}

pub(crate) fn start_file_watcher<R: tauri::Runtime>(
    state: &State<'_, AppState>,
    app: &AppHandle<R>,
    id: &str,
) {
    let (dirs, app_id) = {
        let apps = state.apps.lock().unwrap();
        if let Some(instance) = apps.get(id) {
            // 静态服务器每次请求都读磁盘，文件变更不需要重启；真去重启反而有端口重绑失败、
            // 服务直接掉线的风险，所以文件监控只对命令应用生效
            if !instance.config.watch_restart || instance.config.app_type != AppType::Command {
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

    // 依赖 / 构建产物 / 临时文件的事件在回调里就丢掉，不进队列
    let filter_roots = dirs.clone();
    let mut watcher: RecommendedWatcher = match RecommendedWatcher::new(
        move |res| {
            if let Ok(event) = &res {
                if is_ignored_watch_event(event, &filter_roots) {
                    return;
                }
            }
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

    // 监控目录起不来的原因要进应用日志：只进 error.log（或像之前那样对不存在的目录静默跳过）的话，
    // 开关开着却什么都没监控，用户以为改动会生效
    for dir in &dirs {
        let path = std::path::Path::new(dir);
        if !path.exists() {
            push_to_buffer(
                &state.log_buffers,
                &app_id,
                "warn",
                &format!("监控目录不存在，已跳过: {}", dir),
            );
        } else if let Err(e) = watcher.watch(path, RecursiveMode::Recursive) {
            push_to_buffer(
                &state.log_buffers,
                &app_id,
                "warn",
                &format!("监控目录失败 {}: {}", dir, e),
            );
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
        loop {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(Ok(event)) => {
                    if !matches!(
                        event.kind,
                        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                    ) {
                        continue;
                    }
                    // 防抖：等到事件流安静下来再重启，一批改动只重启一次。
                    // 此前是「来了就重启、重启后 2 秒内的丢弃」：安装依赖、切分支这类
                    // 持续产生事件的场景会每隔两秒重启一次，而重启期间真正的新改动反而被丢掉
                    if !wait_until_quiet(&rx, WATCH_QUIET_BEFORE_RESTART) {
                        break;
                    }
                    if !restart_on_file_change(&state, &watch_id, &rx) {
                        break;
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
        // 线程退出后不能再去 file_watchers 里 remove：退出的几种情况（通道断开、应用已被删除）
        // 对应的 watcher 都已被 stop_file_watcher / delete_app 摘掉，或者正被新一轮启动的
        // watcher 顶替——后一种情况下这一句摘掉的是刚插入的新 watcher，新一轮运行的
        // 文件监控会就此悄悄失效。watcher 的移除统一交给 stop_file_watcher
    });
}

/// 文件监控实际有目录可看：显式配置的监控目录，或回退到工作目录
fn has_watch_target(work_dir: Option<&str>, watch_dirs: Option<&[String]>) -> bool {
    let has_dir = |s: &str| !s.trim().is_empty();
    let explicit = watch_dirs
        .map(|dirs| dirs.iter().any(|d| has_dir(d)))
        .unwrap_or(false);
    explicit || work_dir.map(has_dir).unwrap_or(false)
}

/// 校验应用的基础配置，新增与编辑共用同一套规则。
///
/// 开了文件变更自动重启却没有任何目录可看时直接拒绝：否则后端静默不监控，
/// 界面上开关是开着的，用户以为改动会生效
fn validate_app_config(
    app_type: &AppType,
    name: &str,
    command: &str,
    work_dir: Option<&str>,
    watch_restart: bool,
    watch_dirs: Option<&[String]>,
    static_server: Option<&StaticServerConfig>,
) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("名称不能为空".to_string());
    }
    match app_type {
        AppType::Command => {
            if command.trim().is_empty() {
                return Err("命令不能为空".to_string());
            }
        }
        AppType::StaticServer => {
            let Some(sc) = static_server else {
                return Err("静态服务器配置不能为空".to_string());
            };
            if sc.root_dir.trim().is_empty() {
                return Err("静态文件目录不能为空".to_string());
            }
            if sc.port == 0 {
                return Err("端口号无效".to_string());
            }
        }
    }
    // 文件监控只对命令应用生效：静态服务器每次请求都读磁盘，不靠重启让改动生效
    if matches!(app_type, AppType::Command)
        && watch_restart
        && !has_watch_target(work_dir, watch_dirs)
    {
        return Err("已开启文件变更自动重启，请填写监控目录或工作目录".to_string());
    }
    Ok(())
}

/// 应用改名后日志文件名随之变化。把旧文件（含轮转备份）改到新名字下，
/// 并用新路径重建日志接收器——否则历史日志成了没人引用的孤儿文件，
/// 界面上已有的历史也会在下次启动时读不回来
fn migrate_log_sink_on_rename(
    state: &State<'_, AppState>,
    id: &str,
    config: &AppConfig,
    old_name: &str,
) {
    let mut old_config = config.clone();
    old_config.name = old_name.to_string();
    let old_path = state.log_file_path(&old_config);
    let new_path = state.log_file_path(config);
    if old_path == new_path {
        return;
    }
    // 先释放旧文件句柄（drop 接收器），Windows 下才允许改名；内存里的条目原样带过去
    let entries = match state.log_buffers.lock().unwrap().remove(id) {
        Some(old_sink) => old_sink.lock().unwrap().entries.clone(),
        None => Vec::new(),
    };
    let backup = |path: &std::path::Path| path.with_extension("log.1");
    for (from, to) in [
        (old_path.clone(), new_path.clone()),
        (backup(&old_path), backup(&new_path)),
    ] {
        if from.exists() && !to.exists() {
            if let Err(e) = fs::rename(&from, &to) {
                log_error(
                    state,
                    &format!("日志文件改名失败 {}: {}", from.display(), e),
                );
            }
        }
    }
    state.log_buffers.lock().unwrap().insert(
        id.to_string(),
        Arc::new(Mutex::new(LogSink::new(entries, Some(new_path)))),
    );
}

#[tauri::command]
pub fn add_app(
    state: State<'_, AppState>,
    params: AddAppParams,
) -> Result<CommandResult<AppConfig>, String> {
    let mut params = params;
    let app_type = params.app_type.clone().unwrap_or(AppType::Command);
    if let Err(msg) = validate_app_config(
        &app_type,
        &params.name,
        &params.command,
        params.work_dir.as_deref(),
        params.watch_restart.unwrap_or(false),
        params.watch_dirs.as_deref(),
        params.static_server.as_ref(),
    ) {
        return Ok(CommandResult::error(msg));
    }
    // 名称会进入日志文件名，首尾空白在这里就去掉
    params.name = params.name.trim().to_string();
    if let Err(msg) = validate_probe_config(
        &params.ready_check.clone().unwrap_or_default(),
        params.ready_check_value.as_deref(),
        &params.health_check.clone().unwrap_or_default(),
        params.health_check_value.as_deref(),
    ) {
        return Ok(CommandResult::error(msg));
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
        // 刚添加的应用还没被启动过：即使开了退出重启也不归它管，否则会被监控任务凭空拉起
        auto_restart_armed: false,
        starting: false,
        stopping: false,
        stop_requested_at: None,
        log_cursor: None,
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

    if let Some(instance) = apps.get_mut(&params.id) {
        if instance.running {
            return Ok(CommandResult::error("应用正在运行，请先关闭后再编辑"));
        }
        if instance.starting {
            return Ok(CommandResult::error("应用正在启动中，请稍后再编辑"));
        }

        // 所有校验必须排在改动配置之前：此前端口号校验夹在一串赋值中间，
        // 校验失败时内存里已经是一个改了一半的配置，并会被下一次任意保存落到磁盘
        let app_type = params
            .app_type
            .clone()
            .unwrap_or_else(|| instance.config.app_type.clone());
        if let Err(msg) = validate_app_config(
            &app_type,
            &params.name,
            &params.command,
            params.work_dir.as_deref(),
            params.watch_restart.unwrap_or(false),
            params.watch_dirs.as_deref(),
            params.static_server.as_ref(),
        ) {
            return Ok(CommandResult::error(msg));
        }
        if let Err(msg) = validate_probe_config(
            &params.ready_check.clone().unwrap_or_default(),
            params.ready_check_value.as_deref(),
            &params.health_check.clone().unwrap_or_default(),
            params.health_check_value.as_deref(),
        ) {
            return Ok(CommandResult::error(msg));
        }

        let old_name = instance.config.name.clone();
        instance.config.name = params.name.trim().to_string();
        instance.config.app_type = app_type;
        instance.config.command = params.command;
        instance.config.work_dir = params.work_dir;
        instance.config.description = params.description;
        instance.config.color = params.color;
        instance.config.auto_start = params.auto_start.unwrap_or(false);
        instance.config.group = params.group;
        instance.config.env_vars = params.env_vars;
        instance.config.delay_seconds = params.delay_seconds.unwrap_or(0);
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
        if config.name != old_name {
            migrate_log_sink_on_rename(&state, &params.id, &config, &old_name);
        }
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
        // 启动进行到一半时删除，spawn 结束后会把实例原样写回，等于删了个寂寞
        if instance.starting {
            return Ok(CommandResult::error("应用正在启动中，请稍后再删除"));
        }
        let log_path = state.log_file_path(&instance.config);
        apps.remove(&id);
        drop(apps);
        state.log_buffers.lock().unwrap().remove(&id);
        // 日志文件（含轮转备份）随应用一起删除，否则日志目录里会越积越多没人引用的文件。
        // 上一步移除接收器时文件句柄随之关闭；被占用导致删不掉的只记一条错误，不影响删除本身
        for path in [log_path.with_extension("log.1"), log_path] {
            if let Err(e) = fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    log_error(
                        &state,
                        &format!("删除日志文件失败 {}: {}", path.display(), e),
                    );
                }
            }
        }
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
pub async fn start_app<R: tauri::Runtime>(
    state: State<'_, AppState>,
    app: AppHandle<R>,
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
        if instance.starting {
            return Ok(CommandResult::error("应用正在启动中，请稍候"));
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
        match start_app_process(&state, &id, "") {
            None => {
                let pid = state.apps.lock().unwrap().get(&id).and_then(|i| i.pid);
                if let Some(pid) = pid {
                    save_apps_to_disk(&state);
                    start_file_watcher(&state, &app, &id);
                    return Ok(CommandResult::success(pid.to_string()));
                }
                return Ok(CommandResult::error("启动失败: 未能获取进程 PID"));
            }
            // 失败原因透传给前端弹窗；exit_reason 已落实例供卡片横幅展示，一并落盘，
            // 重启管理器后横幅还在
            Some(err) => {
                save_apps_to_disk(&state);
                return Ok(CommandResult::error(format!("启动失败: {}", err)));
            }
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
            // 启动进行到一半时进程可能已经拉起来了，只是还在等子进程树稳定：
            // 这时说"未在运行"会让人以为已经停掉，下一秒应用却又出现在运行列表里
            if instance.starting {
                return Ok(CommandResult::error("应用正在启动中，请稍候再停止"));
            }
            return Ok(CommandResult::error("应用未在运行中"));
        }

        match instance.config.app_type {
            AppType::StaticServer => {
                push_to_buffer(&state.log_buffers, &id, "info", "正在停止静态服务器...");
                reset_instance_running_state(instance);
                instance.server_port = None;
                mark_manually_stopped(instance);
                push_to_buffer(&state.log_buffers, &id, "info", "静态服务器已停止");
            }
            AppType::Command => {
                // 关闭 / 重启的目标进程身份在锁内一次取出，之后的操作都在锁外
                let (wrapper, main) = (instance.wrapper_key(), instance.main_key());
                if force {
                    push_to_buffer(&state.log_buffers, &id, "info", "强制终止进程");
                    drop(apps);

                    let killed = kill_child(&state.children, &id, wrapper, main);
                    state.children.lock().unwrap().remove(&id);
                    stop_file_watcher(&state, &id);

                    if killed {
                        let mut apps = state.apps.lock().unwrap();
                        if let Some(instance) = apps.get_mut(&id) {
                            reset_instance_running_state(instance);
                            mark_manually_stopped(instance);
                            push_to_buffer(&state.log_buffers, &id, "info", "已强制关闭");
                        }
                        // 保存必须排在重置状态之后：此前先落盘再重置，写进 apps.json 的
                        // 仍是「运行中 + 旧 PID」，崩溃退出后下次启动只能靠存活预检兜底
                        drop(apps);
                        save_apps_to_disk(&state);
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
                drop(apps);

                // 关闭信号只发给主进程。进程树的根（包装进程）是否还在决定后面怎么收尾：
                // 根还活着说明树里仍有进程在跑（例如 concurrently 带的另一个服务），
                // 不能按"已退出"收尾——那样会留下一棵没人管的进程树，而界面上再没有入口能停掉它
                match main.alive_pid() {
                    // 主进程与进程树都已不在：按"已退出"处理
                    None if !wrapper.is_alive() => {
                        {
                            let mut apps = state.apps.lock().unwrap();
                            if let Some(instance) = apps.get_mut(&id) {
                                reset_instance_running_state(instance);
                                mark_manually_stopped(instance);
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
                    Some(pid) if kill_gracefully(pid, main.start_time) => {
                        let now = now_ts();
                        {
                            let mut apps = state.apps.lock().unwrap();
                            if let Some(instance) = apps.get_mut(&id) {
                                instance.stopping = true;
                                instance.stop_requested_at = Some(now);
                                mark_manually_stopped(instance);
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
                    // 其余情况一律回退为强制结束整棵进程树：控制台进程通常没有窗口，taskkill
                    // 不带 /F 会失败（直接回退免得用户每次关闭都要再点一次强制关闭）；
                    // 主进程已不在但进程树还在的，也只能整棵收掉
                    _ => {
                        let main_alive = main.is_alive();
                        push_to_buffer(
                            &state.log_buffers,
                            &id,
                            "warn",
                            if main_alive {
                                "进程没有可接收关闭信号的窗口，改为强制结束进程树"
                            } else {
                                "记录的主进程已不在，改为结束剩余的进程树"
                            },
                        );
                        let killed = kill_child(&state.children, &id, wrapper, main);
                        state.children.lock().unwrap().remove(&id);
                        stop_file_watcher(&state, &id);

                        if killed {
                            {
                                let mut apps = state.apps.lock().unwrap();
                                if let Some(instance) = apps.get_mut(&id) {
                                    reset_instance_running_state(instance);
                                    mark_manually_stopped(instance);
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
pub async fn restart_app<R: tauri::Runtime>(
    state: State<'_, AppState>,
    app: AppHandle<R>,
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

    if app_type == AppType::Command {
        // 旧进程没被确认终止时这里会报错，应用保持原样，不会拉起第二份
        match stop_for_restart(&state, &id, false) {
            Ok(OldProcess::Stopped) => {
                // 旧运行的文件监控随之作废，拉起成功后 start_file_watcher 重新挂一个
                stop_file_watcher(&state, &id);
                push_to_buffer(&state.log_buffers, &id, "info", "重启：已关闭旧进程");
            }
            // 没在运行：重启一个已停止的应用等同于启动它
            Ok(_) => {}
            Err(msg) => return Ok(CommandResult::error(msg)),
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        // 等待期间应用可能被手动启动或删除：这时放弃本次重启，交给插队的那个操作
        if !is_awaiting_restart(&state, &id) {
            return Ok(CommandResult::error(
                "重启已取消：应用状态在重启期间发生了变化",
            ));
        }
        return match start_app_process(&state, &id, "重启") {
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
            // 失败原因已写进 exit_reason，一并落盘，重启管理器后横幅还在
            Some(err) => {
                save_apps_to_disk(&state);
                Ok(CommandResult::error(format!("重启失败: {}", err)))
            }
        };
    }

    {
        let mut apps = state.apps.lock().unwrap();
        if let Some(instance) = apps.get_mut(&id) {
            if instance.running {
                push_to_buffer(&state.log_buffers, &id, "info", "重启：停止静态服务器");
                reset_instance_running_state(instance);
                instance.server_port = None;
                instance.exit_reason = None;
            }
        }
    }

    if let Some(handle) = state.running_servers.lock().unwrap().remove(&id) {
        handle.abort();
    }
    stop_file_watcher(&state, &id);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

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

#[tauri::command]
pub async fn start_all_apps<R: tauri::Runtime>(
    state: State<'_, AppState>,
    app: AppHandle<R>,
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
            AppType::Command => match start_app_process(&state, &id, "批量") {
                None => {
                    start_file_watcher(&state, &app, &id);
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
                    // 与单个启动一致：开了文件变更重启的应用，批量启动后同样要挂上监控
                    Ok(_) => {
                        start_file_watcher(&state, &app, &id);
                        started.push(name);
                    }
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

/// 批量关闭时的一个目标：加锁期间从实例上取出的快照
struct StopTarget {
    id: String,
    app_type: AppType,
    /// 记录的进程身份，供无 Child 句柄（跨会话恢复）时按 PID 终止前校验
    wrapper: ProcessKey,
    main: ProcessKey,
    name: String,
}

/// 批量关闭运行中的应用。终止失败的条目保留运行状态（Child 句柄也留着供再次关闭），
/// 如实列进失败的名单——此前返回值被吞掉，照样重置状态并计入"已关闭"，
/// 留下的是一棵显示为"已停止"、却再没有入口能停掉的进程树
#[tauri::command]
pub async fn stop_all_apps(
    state: State<'_, AppState>,
) -> Result<CommandResult<BatchStopResult>, String> {
    let targets: Vec<StopTarget> = {
        let apps = state.apps.lock().unwrap();
        apps.iter()
            .filter(|(_, i)| i.running)
            .map(|(id, i)| StopTarget {
                id: id.clone(),
                app_type: i.config.app_type.clone(),
                wrapper: i.wrapper_key(),
                main: i.main_key(),
                name: i.config.name.clone(),
            })
            .collect()
    };

    let mut stopped: Vec<String> = Vec::new();
    let mut failed: Vec<StartFailure> = Vec::new();
    // 确认已结束的目标
    let mut stopped_ids: Vec<String> = Vec::new();
    let mut server_ids: Vec<String> = Vec::new();
    for target in &targets {
        let killed = match target.app_type {
            // 静态服务器没有进程可结束：停掉它的任务在下面统一做，不存在"终止失败"
            AppType::StaticServer => {
                server_ids.push(target.id.clone());
                true
            }
            AppType::Command => {
                kill_child(&state.children, &target.id, target.wrapper, target.main)
            }
        };
        if killed {
            stopped_ids.push(target.id.clone());
            stopped.push(target.name.clone());
        } else {
            let reason = "进程终止失败，可能仍在运行".to_string();
            push_to_buffer(
                &state.log_buffers,
                &target.id,
                "error",
                &format!("批量关闭失败：{}", reason),
            );
            failed.push(StartFailure {
                name: target.name.clone(),
                reason,
            });
        }
    }

    {
        let mut children = state.children.lock().unwrap();
        for id in &stopped_ids {
            children.remove(id);
        }
    }

    for id in &server_ids {
        if let Some(handle) = state.running_servers.lock().unwrap().remove(id) {
            handle.abort();
        }
    }

    if !server_ids.is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    {
        let mut apps = state.apps.lock().unwrap();
        for id in &stopped_ids {
            if let Some(instance) = apps.get_mut(id) {
                // 必须整体重置：此前只清了 pid 等几个字段，wrapper_pid / ready 还留着，
                // 下一轮监控会把它们当成「进程刚退出」处理，把这里的收尾结果覆盖掉
                reset_instance_running_state(instance);
                instance.server_port = None;
                mark_manually_stopped(instance);
                push_to_buffer(&state.log_buffers, id, "info", "批量关闭");
            }
        }
    }

    for id in &stopped_ids {
        stop_file_watcher(&state, id);
    }
    save_apps_to_disk(&state);
    Ok(CommandResult::success(BatchStopResult { stopped, failed }))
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

/// 命令应用取工作目录，静态服务器取文件根目录
pub(crate) fn configured_work_dir(config: &AppConfig) -> String {
    match config.app_type {
        AppType::StaticServer => config
            .static_server
            .as_ref()
            .map(|server| server.root_dir.clone())
            .unwrap_or_default(),
        AppType::Command => config.work_dir.clone().unwrap_or_default(),
    }
}

/// 打开工作目录与调起命令行共用同一套目录校验和错误文案
pub(crate) fn validate_work_dir(dir: &str) -> Result<PathBuf, String> {
    let dir = dir.trim();
    if dir.is_empty() {
        return Err("该应用尚未配置工作目录".to_string());
    }
    let path = Path::new(dir);
    if !path.exists() {
        return Err(format!("工作目录不存在: {}", dir));
    }
    if !path.is_dir() {
        return Err(format!("工作目录不是文件夹: {}", dir));
    }
    std::path::absolute(path).map_err(|e| format!("无法解析工作目录路径 {}: {}", dir, e))
}

/// 打开应用配置的工作目录（静态服务器使用文件根目录）。
/// 路径完全来自后端配置，前端只传应用 id，避免把任意路径交给文件管理器。
#[tauri::command(async)]
pub fn open_app_work_dir(
    state: State<'_, AppState>,
    id: String,
) -> Result<CommandResult<String>, String> {
    let config = {
        let apps = state.apps.lock().unwrap();
        let Some(instance) = apps.get(&id) else {
            return Ok(CommandResult::error("应用不存在"));
        };
        instance.config.clone()
    };
    let path = match validate_work_dir(&configured_work_dir(&config)) {
        Ok(path) => path,
        Err(msg) => return Ok(CommandResult::error(msg)),
    };
    let dir = path.to_string_lossy().to_string();

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        Command::new("explorer")
            .arg(&path)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("打开工作目录失败: {}", e))?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("打开工作目录失败: {}", e))?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("打开工作目录失败: {}", e))?;
    }

    Ok(CommandResult::success(dir))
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
                            // 上次退出管理器时子进程随 Job Object 一起结束，属于预期行为：
                            // 只收尾，不挂「进程已退出」的警告横幅
                            reset_instance_running_state(&mut instance);
                        } else if instance.pid.is_none() {
                            reset_instance_running_state(&mut instance);
                            instance.exit_reason = Some("进程信息丢失".to_string());
                        }
                    }
                    AppType::StaticServer => {
                        // 静态服务器随管理器退出一起停止，同样不需要警告
                        reset_instance_running_state(&mut instance);
                    }
                }
            }
            // 只有此刻仍在运行的进程才归退出自动重启管：上次会话遗留的未运行应用不是
            // 「意外退出」，否则管理器一启动就会把它们——包括手动停掉的——全部拉起
            instance.auto_restart_armed = instance.running;
            // 旧版本落盘过带「自动重启中」字样的退出原因，而它并不会被重启，去掉以免误导
            if let Some(reason) = instance.exit_reason.as_deref() {
                if let Some(base) = reason.strip_suffix(AUTO_RESTART_HINT) {
                    instance.exit_reason = Some(base.to_string());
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
            // 导出时可能正处在优雅关闭途中：这个标记跟着配置走，导入后会看到一个
            // 已经停止、状态点却一直是"关闭中"的应用。自动重启是否武装同理，
            // 它描述的是「这一轮运行是不是本程序拉起的」，与配置无关
            inst.stopping = false;
            inst.stop_requested_at = None;
            inst.auto_restart_armed = false;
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
                    instance.stopping = false;
                    instance.stop_requested_at = None;
                    // 导入进来的应用还没被启动过，不归退出自动重启管（否则两秒后就被监控任务拉起）
                    instance.auto_restart_armed = false;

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
pub async fn start_auto_start_apps<R: tauri::Runtime>(
    state: State<'_, AppState>,
    app: AppHandle<R>,
) -> Result<CommandResult<BatchStartResult>, String> {
    // 「随管理器启动」一个进程生命周期只跑一次。它由前端页面挂载时触发，而主窗口可能被重建
    // （WebView2 进程死亡后的自愈）：页面重新挂载时，用户已经手动停掉的自启动应用
    // 不是「随管理器启动」，不能再拉起来一遍
    {
        let mut done = state.auto_start_done.lock().unwrap();
        if *done {
            return Ok(CommandResult::success(BatchStartResult {
                started: Vec::new(),
                failed: Vec::new(),
            }));
        }
        *done = true;
    }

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
            AppType::Command => match start_app_process(&state, &id, "自动") {
                None => {
                    start_file_watcher(&state, &app, &id);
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
                    Ok(_) => {
                        start_file_watcher(&state, &app, &id);
                        started.push(name);
                    }
                    Err(e) => failed.push(StartFailure { name, reason: e }),
                }
            }
        }
    }

    save_apps_to_disk(&state);
    Ok(CommandResult::success(BatchStartResult { started, failed }))
}
