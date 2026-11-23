//! 常驻监控任务。
//!
//! 退出检测、退出自动重启、指标采样、就绪探测与健康检查都在后台线程里跑，
//! 不再依赖前端轮询——窗口隐藏到托盘、WebView 被节流甚至渲染进程异常，
//! 管理能力都不受影响。

use crate::commands::{
    kill_child, log_error, process_identity_matches, process_start_time, push_to_buffer,
    reset_instance_running_state, save_apps_to_disk, spawn_and_track_unlocked, start_file_watcher,
    stop_file_watcher, CLOSE_TIMEOUT_SECS,
};
use crate::models::{
    now_ts, AppInstance, AppState, AppType, CommandResult, HealthInfo, MetricPoint, ProcessInfo,
    ReadyCheckKind, SystemInfo,
};
use futures_util::FutureExt as _;
use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessesToUpdate};
use tauri::{AppHandle, Manager, State, WebviewWindowBuilder};
use tauri_plugin_notification::NotificationExt;

/// 后台监控任务的轮询周期（秒）。退出检测、自动重启、指标采样都由它驱动，
/// 不再依赖前端轮询，因此窗口隐藏或 WebView 异常时管理能力依然有效
const MONITOR_INTERVAL_SECS: u64 = 2;

/// 健康检查触发重启的最小间隔（秒），避免崩溃循环里反复重启
const HEALTH_RESTART_COOLDOWN_SECS: i64 = 30;

/// 健康检查重启次数统计窗口（秒），配合 max_health_restarts 使用
const HEALTH_RESTART_WINDOW_SECS: i64 = 3600;

/// 退出自动重启的最小间隔（秒）。命令本身起不来或启动即崩溃时，
/// 没有退避会变成无限重启风暴，把日志和进程表都刷满
const EXIT_RESTART_MIN_INTERVAL_SECS: i64 = 10;
/// 退出自动重启的每小时上限
const EXIT_RESTART_MAX_PER_HOUR: u32 = 10;
/// 退出自动重启次数统计窗口（秒）
const EXIT_RESTART_WINDOW_SECS: i64 = 3600;
/// 稳定运行超过这个时长（秒）就重置重启预算：崩溃循环不会重置，正常重启会
const RESTART_BUDGET_RESET_SECS: i64 = 60;

/// 看门狗判定 WebView2 进程死亡所需的连续轮数（3 轮 = 6 秒）
const WEBVIEW_DEAD_TICKS: u32 = 3;
/// 两次窗口重建之间的最小间隔，防止 WebView2 反复崩溃时陷入重建风暴
const WEBVIEW_RECREATE_COOLDOWN_SECS: u64 = 60;

#[cfg(target_os = "windows")]
fn read_process_io(pid: u32) -> (u64, u64) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetProcessIoCounters, OpenProcess, IO_COUNTERS, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return (0, 0);
        }
        let mut counters = IO_COUNTERS::default();
        let ok = GetProcessIoCounters(handle, &mut counters);
        CloseHandle(handle);
        if ok != 0 {
            (counters.ReadTransferCount, counters.WriteTransferCount)
        } else {
            (0, 0)
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn read_process_io(_pid: u32) -> (u64, u64) {
    (0, 0)
}

/// 收集以 root 为根（含 root 自身）的整棵进程树。
///
/// `cmd /C <命令>` 会派生出 cmd.exe → 真实进程 → 其子进程的包装结构，
/// 资源聚合与存活判定都必须看整棵树，只看单进程会严重低估（`npm run dev`
/// 这类一个命令拉起多个 node 的场景尤其明显）。
pub(crate) fn collect_tree(sys: &sysinfo::System, root: Pid) -> Vec<Pid> {
    let mut tree = vec![root];
    let mut frontier = vec![root];
    // 防御异常的父子结构（例如 PID 复用导致的成环），限制遍历规模
    let mut visited = 0usize;
    while let Some(current) = frontier.pop() {
        for (pid, proc_) in sys.processes() {
            if proc_.parent() == Some(current) && !tree.contains(pid) {
                tree.push(*pid);
                frontier.push(*pid);
            }
        }
        visited += 1;
        if visited > 4096 {
            break;
        }
    }
    tree
}

/// 一次进程树采样：CPU / 内存 / IO 都是树内所有进程的合计值
struct TreeSample {
    /// 用于展示与优雅关闭的主进程
    main_pid: u32,
    /// 树内进程数量
    count: u32,
    cpu: f32,
    mem: u64,
    io_in: u64,
    io_out: u64,
}

fn sample_tree(
    sys: &sysinfo::System,
    root: Pid,
    current_main: Option<u32>,
    collect_io: bool,
) -> TreeSample {
    let pids = collect_tree(sys, root);
    let mut cpu = 0.0f32;
    let mut mem = 0u64;
    let mut io_in = 0u64;
    let mut io_out = 0u64;
    for pid in &pids {
        if let Some(proc_) = sys.process(*pid) {
            cpu += proc_.cpu_usage();
            mem += proc_.memory();
        }
        // 没开启监控就不必为每个进程做一次 OpenProcess
        if collect_io {
            let (r, w) = read_process_io(pid.as_u32());
            io_in += r;
            io_out += w;
        }
    }
    // 主进程优先沿用当前记录（它是优雅关闭的目标）；若它已不在树里
    // （例如 npm 重启了内部进程），退化为取树中 PID 最大的进程
    let main_pid = match current_main {
        Some(main) if pids.contains(&Pid::from_u32(main)) => main,
        _ => pids
            .iter()
            .map(|p| p.as_u32())
            .max()
            .unwrap_or_else(|| root.as_u32()),
    };
    TreeSample {
        main_pid,
        count: pids.len() as u32,
        cpu,
        mem,
        io_in,
        io_out,
    }
}

/// 就绪 / 健康探测。返回成功时的描述或失败原因，供日志与通知使用。
/// `ReadyCheckKind::Log` 需要读日志缓冲，由调用方单独处理。
async fn probe(kind: &ReadyCheckKind, value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("探测目标为空".to_string());
    }
    match kind {
        ReadyCheckKind::None => Ok("未配置探测".to_string()),
        ReadyCheckKind::Tcp => {
            // 允许只填端口，或填 host:port
            let target = if value.contains(':') {
                value.to_string()
            } else {
                format!("127.0.0.1:{}", value)
            };
            match tokio::time::timeout(
                Duration::from_secs(2),
                tokio::net::TcpStream::connect(&target),
            )
            .await
            {
                Ok(Ok(_)) => Ok(format!("TCP {} 可连接", target)),
                Ok(Err(e)) => Err(format!("TCP {} 连接失败: {}", target, e)),
                Err(_) => Err(format!("TCP {} 连接超时", target)),
            }
        }
        ReadyCheckKind::Http => {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .map_err(|e| format!("创建 HTTP 客户端失败: {}", e))?;
            match client.get(value).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_server_error() {
                        Err(format!("HTTP {} 返回 {}", value, status))
                    } else {
                        Ok(format!("HTTP {} -> {}", value, status))
                    }
                }
                Err(e) => Err(format!("HTTP {} 请求失败: {}", value, e)),
            }
        }
        ReadyCheckKind::Log => Ok("日志关键字（由内存缓冲判定）".to_string()),
    }
}

/// 等待应用就绪（批量启动的顺序编排用）。
/// 返回是否在超时时间内就绪；超时不视为失败，只记一条告警，避免卡死整批启动。
pub(crate) async fn wait_ready(
    state: &State<'_, AppState>,
    id: &str,
    kind: &ReadyCheckKind,
    value: &str,
    timeout_secs: u32,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1) as u64);
    loop {
        let (running, ready) = {
            let apps = state.apps.lock().unwrap();
            match apps.get(id) {
                Some(instance) => (instance.running, instance.ready),
                None => (false, false),
            }
        };
        if !running {
            return false;
        }
        if ready {
            return true;
        }
        // 后台任务也在探测，这里直接探测一次以缩短等待
        let ok = if *kind == ReadyCheckKind::Log {
            log_contains(state, id, value)
        } else {
            probe(kind, value).await.is_ok()
        };
        if ok {
            {
                let mut apps = state.apps.lock().unwrap();
                if let Some(instance) = apps.get_mut(id) {
                    instance.ready = true;
                }
            }
            push_to_buffer(
                &state.log_buffers,
                id,
                "info",
                &format!("就绪探测通过（{}）", value),
            );
            return true;
        }
        if Instant::now() >= deadline {
            push_to_buffer(
                &state.log_buffers,
                id,
                "warn",
                &format!(
                    "就绪探测超时（{} 秒内未通过：{}），继续启动后续应用",
                    timeout_secs, value
                ),
            );
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// 在应用最近的内存日志里查找关键字（就绪探测的 Log 方式）
fn log_contains(state: &State<'_, AppState>, id: &str, keyword: &str) -> bool {
    let keyword = keyword.trim().to_lowercase();
    if keyword.is_empty() {
        return true;
    }
    let buffers = state.log_buffers.lock().unwrap();
    let Some(sink) = buffers.get(id) else {
        return false;
    };
    let sink = sink.lock().unwrap();
    // 只看最近 200 条，避免历史关键字造成误判
    let start = sink.entries.len().saturating_sub(200);
    sink.entries[start..]
        .iter()
        .any(|e| e.content.to_lowercase().contains(&keyword))
}

/// 发送系统通知。窗口不可见时（托盘常驻）尤其重要——界面内的提示此时看不到
fn notify(app: &AppHandle, title: &str, body: &str) {
    // 通知失败（例如系统禁用通知）不应影响监控循环
    let _ = app.notification().builder().title(title).body(body).show();
}

/// 只读快照：状态由后台任务维护，这里只返回当前列表。
/// 因此窗口隐藏、WebView 被节流甚至渲染进程异常时，管理能力都不受影响
#[tauri::command(async)]
pub fn refresh_all(state: State<'_, AppState>) -> Result<CommandResult<Vec<AppInstance>>, String> {
    Ok(CommandResult::success(snapshot_apps(&state)))
}

/// 当前健康检查快照。健康状态只存在内存里，前端每次刷新与列表一起取。
#[tauri::command(async)]
pub fn get_health_states(
    state: State<'_, AppState>,
) -> Result<CommandResult<HashMap<String, HealthInfo>>, String> {
    let now = now_ts();
    let health = state.health.lock().unwrap();
    let mut result = HashMap::with_capacity(health.len());
    for (id, entry) in health.iter() {
        let restart_times: Vec<i64> = entry
            .restart_times
            .iter()
            .copied()
            .filter(|t| now - *t < HEALTH_RESTART_WINDOW_SECS)
            .collect();
        result.insert(
            id.clone(),
            HealthInfo {
                healthy: entry.healthy,
                consecutive_failures: entry.consecutive_failures,
                last_check_at: entry.last_check_at,
                restarts_last_hour: restart_times.len() as u32,
                last_restart_at: restart_times.iter().max().copied(),
            },
        );
    }
    Ok(CommandResult::success(result))
}

fn snapshot_apps(state: &State<'_, AppState>) -> Vec<AppInstance> {
    let apps = state.apps.lock().unwrap();
    let mut list: Vec<AppInstance> = apps.values().cloned().collect();
    list.sort_by_key(|a| a.config.sort_order);
    list
}

/// 健康检查是否可以开始。
///
/// 必须允许"就绪探测已超时"的情况进入检查：否则一个探测配置有误的应用
/// 会永远停留在未就绪状态，健康检查也就永远不生效（用户以为有保护其实没有）。
fn health_check_eligible(
    ready: bool,
    started_at: Option<i64>,
    ready_timeout_secs: u32,
    now: i64,
) -> bool {
    ready
        || started_at
            .map(|t| now - t >= ready_timeout_secs as i64)
            .unwrap_or(true)
}

/// 就绪探测是否已经超过配置的等待时间
fn ready_wait_timed_out(started_at: Option<i64>, timeout_secs: u32, now: i64) -> bool {
    started_at
        .map(|t| now - t > timeout_secs as i64)
        .unwrap_or(false)
}

/// 退出自动重启的退避与限流。允许时记录本次重启时间并返回 true。
///
/// 没有这道闸门，命令写错（工作目录不存在、可执行文件缺失）或启动即崩溃的
/// 应用会以约 4 秒一轮的节奏无限重启，把日志和进程表刷满。
fn take_restart_budget(times: &mut Vec<i64>, now: i64) -> bool {
    times.retain(|t| now - *t < EXIT_RESTART_WINDOW_SECS);
    let too_soon = times
        .last()
        .map(|t| now - *t < EXIT_RESTART_MIN_INTERVAL_SECS)
        .unwrap_or(false);
    let over_limit = times.len() as u32 >= EXIT_RESTART_MAX_PER_HOUR;
    if too_soon || over_limit {
        return false;
    }
    times.push(now);
    true
}

/// 当前进程下是否还有存活的 msedgewebview2 子进程。
///
/// WebView2 的浏览器进程可能因自身 fatal 错误退出（本机在 RDP + 老 NVIDIA
/// 驱动环境下已跨 154/155/156 三个运行时版本反复出现）。它一死，Tauri
/// 不会收到任何通知，窗口就永久黑屏——只能靠主动探测发现。
fn webview_children_alive() -> bool {
    let me = std::process::id();
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(ProcessesToUpdate::All, false);
    sys.processes()
        .values()
        .any(|p| p.parent() == Some(Pid::from_u32(me)) && is_webview_process(p.name()))
}

/// 判断进程名是否为 WebView2 浏览器进程（大小写不敏感）
fn is_webview_process(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy()
        .eq_ignore_ascii_case("msedgewebview2.exe")
}

/// 销毁并按配置重建主窗口。
///
/// 用 `destroy` 而不是 `close`：主窗口拦截了 CloseRequested（转为隐藏到托盘），
/// `close` 不会真正销毁。窗口销毁和重建都派发到主线程执行。
fn recreate_main_window(app: &AppHandle) -> Result<(), String> {
    // 阶段 1：主线程上销毁旧窗口
    let runner = app.clone();
    let inner = app.clone();
    runner
        .run_on_main_thread(move || {
            if let Some(w) = inner.get_webview_window("main") {
                let _ = w.destroy();
            }
        })
        .map_err(|e| format!("调度主线程失败: {}", e))?;

    // 等 HWND 与窗口记录释放后再用同一 label 重建
    std::thread::sleep(Duration::from_millis(300));

    // 阶段 2：主线程上按配置重建
    let runner = app.clone();
    let inner = app.clone();
    let (tx, rx) = mpsc::channel();
    runner
        .run_on_main_thread(move || {
            let result = inner
                .config()
                .app
                .windows
                .iter()
                .find(|w| w.label == "main")
                .ok_or_else(|| "窗口配置中找不到 main".to_string())
                .and_then(|wc| {
                    let builder = WebviewWindowBuilder::from_config(&inner, wc)
                        .map_err(|e| format!("创建窗口构建器失败: {}", e))?;
                    builder
                        .build()
                        .map(|_| ())
                        .map_err(|e| format!("创建窗口失败: {}", e))
                });
            let _ = tx.send(result);
        })
        .map_err(|e| format!("调度主线程失败: {}", e))?;

    rx.recv_timeout(Duration::from_secs(10))
        .map_err(|e| format!("等待重建结果超时: {}", e))??;
    Ok(())
}
/// 启动常驻监控任务：退出检测、退出自动重启、指标采样、就绪探测、
/// 健康检查与不健康自动重启全部由它驱动（原先依赖前端每 3 秒调用 refresh_all）
pub fn start_monitor(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(MONITOR_INTERVAL_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 看门狗状态：必须先见过 webview 进程（排除启动竞态），
        // 连续多轮消失才判定死亡；重建之间有冷却，避免崩溃风暴
        let mut seen_webview = false;
        let mut dead_ticks: u32 = 0;
        let mut last_recreate: Option<Instant> = None;

        loop {
            ticker.tick().await;
            let state = app.state::<AppState>();
            // 单轮刷新异常（例如某个锁被 poison）不能终止常驻任务，
            // 否则退出检测与自动重启会永久失效
            let result = std::panic::AssertUnwindSafe(refresh_state(&app, &state))
                .catch_unwind()
                .await;
            if result.is_err() {
                log_error(&state, "后台监控任务本轮刷新异常，已跳过并继续运行");
            }

            // ---- WebView2 看门狗：死亡自愈 ----
            if webview_children_alive() {
                seen_webview = true;
                dead_ticks = 0;
            } else if seen_webview && app.get_webview_window("main").is_some() {
                dead_ticks += 1;
                let cooled = last_recreate
                    .map(|t| t.elapsed() >= Duration::from_secs(WEBVIEW_RECREATE_COOLDOWN_SECS))
                    .unwrap_or(true);
                if dead_ticks >= WEBVIEW_DEAD_TICKS && cooled {
                    dead_ticks = 0;
                    last_recreate = Some(Instant::now());
                    log_error(
                        &state,
                        "检测到 WebView2 进程死亡（界面黑屏），正在重建主窗口...",
                    );
                    match recreate_main_window(&app) {
                        Ok(()) => {
                            // 等新 webview 进程出现后重新确认，避免误判
                            seen_webview = false;
                            log_error(&state, "主窗口已重建，界面已恢复");
                            notify(
                                &app,
                                "应用已自动恢复",
                                "检测到界面进程异常退出，主窗口已重建",
                            );
                        }
                        Err(e) => {
                            log_error(&state, &format!("重建主窗口失败: {}", e));
                        }
                    }
                }
            }
        }
    });
}

/// 后台任务的一轮刷新
async fn refresh_state(app: &AppHandle, state: &State<'_, AppState>) {
    // ---- 1. 系统全局信息 ----
    {
        let mut sys = state.system.lock().unwrap();
        sys.refresh_cpu_all();
        sys.refresh_memory();
        let total = sys.total_memory();
        let used = sys.used_memory();
        let mut info = state.system_info.lock().unwrap();
        *info = SystemInfo {
            cpu_usage: (sys.global_cpu_usage() * 100.0).round() / 100.0,
            total_memory_gb: (total as f64 / 1024.0 / 1024.0 / 1024.0 * 100.0).round() / 100.0,
            used_memory_gb: (used as f64 / 1024.0 / 1024.0 / 1024.0 * 100.0).round() / 100.0,
            memory_usage_percent: if total > 0 {
                (used as f64 / total as f64 * 100.0 * 100.0).round() / 100.0
            } else {
                0.0
            },
        };
    }

    // 需要在锁外做网络探测的对象
    let mut ready_probes: Vec<(String, ReadyCheckKind, String, u32)> = Vec::new();
    let mut health_probes: Vec<(String, String, ReadyCheckKind, String, u32, u32)> = Vec::new();
    // 需要通知的事件（锁外发送）
    let mut exit_events: Vec<(String, String)> = Vec::new();
    // 退出时需要清理健康状态的 id（避免在持 apps 锁时再取 health 锁）
    let mut exited_ids: Vec<String> = Vec::new();

    let (restart_ids, has_changes) = {
        let mut sys = state.system.lock().unwrap();
        // 必须刷新全部进程：需要靠父子关系还原进程树
        sys.refresh_processes(ProcessesToUpdate::All, true);

        let mut apps = state.apps.lock().unwrap();
        let mut children = state.children.lock().unwrap();
        let mut exited_apps: Vec<String> = Vec::new();
        let monitoring = *state.monitoring_enabled.lock().unwrap();
        let now = now_ts();

        let app_ids: Vec<String> = apps.keys().cloned().collect();

        for id in &app_ids {
            let Some(instance) = apps.get_mut(id) else {
                continue;
            };
            // 静态服务器没有子进程，沿用原有的跳过分支
            let Some(root_pid) = instance.wrapper_pid.or(instance.pid) else {
                continue;
            };
            let root = Pid::from_u32(root_pid);
            let root_start = if instance.wrapper_pid.is_some() {
                instance.wrapper_start_time
            } else {
                instance.start_time
            };
            // 存活判定以包装进程（进程树的根）为准：它才是"这个命令还在跑"的标志。
            // 同时校验创建时间，防止 PID 被系统回收后误判
            let alive = sys
                .process(root)
                .map(|p| process_identity_matches(p, root_start))
                .unwrap_or(false);

            if alive {
                let current_main = instance.pid;
                let sample = sample_tree(&sys, root, current_main, monitoring);

                // 主进程变了（如 npm 内部重启了子进程）：刷新记录，
                // 让优雅关闭目标与身份校验跟着更新
                if current_main != Some(sample.main_pid) {
                    instance.pid = Some(sample.main_pid);
                    instance.start_time = process_start_time(sample.main_pid);
                } else if let Some(p) = sys.process(Pid::from_u32(sample.main_pid)) {
                    // 记录里的创建时间可能已过期（PID 回收后恰好落到树内进程），
                    // 用当前快照校正，避免关闭时身份校验失败而拒绝操作
                    if instance.start_time != Some(p.start_time()) {
                        instance.start_time = Some(p.start_time());
                    }
                }

                let cpu = sample.cpu;
                let mem = sample.mem;
                let status = if cpu > 0.0 { "running" } else { "sleeping" };
                instance.process_info = Some(ProcessInfo {
                    pid: sample.main_pid,
                    cpu_usage: (cpu * 100.0).round() / 100.0,
                    memory_bytes: mem,
                    memory_mb: (mem as f64 / 1024.0 / 1024.0 * 100.0).round() / 100.0,
                    status: status.to_string(),
                    process_count: sample.count,
                });
                instance.running = true;

                // 关闭中：检测超时，超时未退出则恢复可操作状态并提示
                if instance.stopping {
                    let timeout = instance
                        .stop_requested_at
                        .map(|t| now - t > CLOSE_TIMEOUT_SECS)
                        .unwrap_or(true);
                    if timeout {
                        instance.stopping = false;
                        instance.stop_requested_at = None;
                        push_to_buffer(
                            &state.log_buffers,
                            id,
                            "warn",
                            "已发送关闭信号但进程仍未退出，可尝试强制关闭",
                        );
                    }
                }

                // 稳定运行一段时间后重置重启预算（崩溃循环达不到这个条件）
                if instance
                    .started_at
                    .map(|t| now - t > RESTART_BUDGET_RESET_SECS)
                    .unwrap_or(false)
                {
                    state.exit_restarts.lock().unwrap().remove(id);
                }

                if monitoring {
                    let (net_in, net_out) = {
                        let mut prev = state.net_io_prev.lock().unwrap();
                        let rates = match prev.get(id) {
                            Some(&(prev_ts, prev_in, prev_out)) => {
                                let elapsed = (now - prev_ts).max(1) as f32;
                                (
                                    (sample.io_in.saturating_sub(prev_in)) as f32 / elapsed,
                                    (sample.io_out.saturating_sub(prev_out)) as f32 / elapsed,
                                )
                            }
                            None => (0.0, 0.0),
                        };
                        prev.insert(id.clone(), (now, sample.io_in, sample.io_out));
                        rates
                    };

                    let mut metrics = state.metrics.lock().unwrap();
                    let history = metrics.entry(id.clone()).or_default();
                    history.push(MetricPoint {
                        ts: now,
                        cpu: (cpu * 100.0).round() / 100.0,
                        mem,
                        net_in: (net_in * 100.0).round() / 100.0,
                        net_out: (net_out * 100.0).round() / 100.0,
                    });
                    let one_hour_ago = now - 3600;
                    while history.first().map(|p| p.ts) < Some(one_hour_ago) {
                        history.remove(0);
                    }
                }

                // 就绪探测：仍在启动中且配置了探测方式
                if !instance.ready && instance.config.ready_check != ReadyCheckKind::None {
                    if let Some(value) = instance.config.ready_check_value.clone() {
                        ready_probes.push((
                            id.clone(),
                            instance.config.ready_check.clone(),
                            value,
                            instance.config.ready_timeout_secs,
                        ));
                    }
                }

                // 健康检查：配置了检查方式、到达检查间隔。
                // 就绪探测通过、或等待就绪已超时（说明启动阶段结束）后才开始检查——
                // 否则就绪探测失败会永久禁用健康检查
                let ready_settled = health_check_eligible(
                    instance.ready,
                    instance.started_at,
                    instance.config.ready_timeout_secs,
                    now,
                );
                if instance.config.health_check != ReadyCheckKind::None && ready_settled {
                    let interval = instance.config.health_interval_secs.max(5) as i64;
                    let due = {
                        let health = state.health.lock().unwrap();
                        health
                            .get(id)
                            .map(|h| now - h.last_check_at >= interval)
                            .unwrap_or(true)
                    };
                    if due {
                        if let Some(value) = instance.config.health_check_value.clone() {
                            health_probes.push((
                                id.clone(),
                                instance.config.name.clone(),
                                instance.config.health_check.clone(),
                                value,
                                instance.config.health_failure_threshold.max(1),
                                instance.config.max_health_restarts,
                            ));
                        }
                    }
                }
            } else {
                let mut exit_msg = "进程已退出".to_string();
                let should_auto_restart = instance.config.exit_restart
                    && matches!(instance.config.app_type, AppType::Command)
                    && !instance.stopping;

                if let Some(child) = children.get_mut(id) {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            if status.success() {
                                exit_msg = "进程正常退出 (退出码: 0)".to_string();
                            } else if let Some(code) = status.code() {
                                exit_msg = format!("进程异常退出 (退出码: {})", code);
                            } else {
                                exit_msg = "进程被信号终止".to_string();
                            }
                        }
                        Ok(None) => {
                            exit_msg = "进程已退出 (系统无法获取状态)".to_string();
                        }
                        Err(e) => {
                            exit_msg = format!("进程已退出 (获取状态失败: {})", e);
                        }
                    }
                }

                if instance.stopping {
                    exit_msg = "已关闭".to_string();
                }

                if instance.running {
                    if instance.stopping {
                        push_to_buffer(&state.log_buffers, id, "info", "进程已退出，关闭完成");
                    } else {
                        push_to_buffer(&state.log_buffers, id, "warn", &exit_msg);
                        exited_apps.push(instance.config.name.clone());
                        exit_events.push((instance.config.name.clone(), exit_msg.clone()));
                    }
                }
                reset_instance_running_state(instance);
                exited_ids.push(id.clone());
                instance.exit_reason = if should_auto_restart {
                    Some(format!("{} (自动重启中...)", exit_msg))
                } else {
                    Some(exit_msg)
                };
            }
        }

        let mut restart_ids: Vec<String> = Vec::new();
        // 直接复用上方已持有的 apps 锁，避免对同一 Mutex 重复加锁导致自死锁
        for id in &app_ids {
            if let Some(inst) = apps.get(id) {
                if !inst.running
                    && inst.config.exit_restart
                    && inst.pid.is_none()
                    && !inst.manual_stop
                    && matches!(inst.config.app_type, AppType::Command)
                {
                    restart_ids.push(id.clone());
                }
            }
        }

        children.retain(|_id, child| matches!(child.try_wait(), Ok(None)));

        let has_changes = !exited_apps.is_empty() || !restart_ids.is_empty();
        (restart_ids, has_changes)
    };
    // 锁已全部释放

    if !exited_ids.is_empty() {
        let mut health = state.health.lock().unwrap();
        for id in &exited_ids {
            health.remove(id);
        }
    }

    if has_changes {
        save_apps_to_disk(state);
    }

    // ---- 2. 锁外执行网络探测 ----
    for (id, kind, value, timeout_secs) in &ready_probes {
        let ok = if *kind == ReadyCheckKind::Log {
            log_contains(state, id, value)
        } else {
            probe(kind, value).await.is_ok()
        };
        if ok {
            let applied = {
                let mut apps = state.apps.lock().unwrap();
                match apps.get_mut(id) {
                    Some(instance) if instance.running && !instance.ready => {
                        instance.ready = true;
                        true
                    }
                    _ => false,
                }
            };
            if applied {
                push_to_buffer(
                    &state.log_buffers,
                    id,
                    "info",
                    &format!("就绪探测通过（{}）", value),
                );
                save_apps_to_disk(state);
            }
        } else {
            // 超过等待时间就放弃，只提示一次，不阻塞其它应用启动
            let timed_out = {
                let apps = state.apps.lock().unwrap();
                ready_wait_timed_out(
                    apps.get(id).and_then(|i| i.started_at),
                    *timeout_secs,
                    now_ts(),
                )
            };
            if timed_out {
                let first_time = {
                    let mut health = state.health.lock().unwrap();
                    let entry = health.entry(id.clone()).or_default();
                    if entry.ready_timeout_reported {
                        false
                    } else {
                        entry.ready_timeout_reported = true;
                        true
                    }
                };
                if first_time {
                    push_to_buffer(
                        &state.log_buffers,
                        id,
                        "warn",
                        &format!("就绪探测超时（{} 秒内未通过：{}）", timeout_secs, value),
                    );
                }
            }
        }
    }

    let mut health_restarts: Vec<(String, String, u32)> = Vec::new();
    for (id, name, kind, value, threshold, max_restarts) in &health_probes {
        let result = if *kind == ReadyCheckKind::Log {
            Err("健康检查不支持日志关键字".to_string())
        } else {
            probe(kind, value).await
        };
        let now = now_ts();
        let mut restart_now = false;
        let mut became_ready = false;
        {
            let mut health = state.health.lock().unwrap();
            let entry = health.entry(id.clone()).or_default();
            entry.last_check_at = now;
            match result {
                Ok(_detail) => {
                    if entry.consecutive_failures > 0 {
                        entry.consecutive_failures = 0;
                        entry.healthy = true;
                        became_ready = true;
                    }
                    entry.healthy = true;
                }
                Err(reason) => {
                    entry.healthy = false;
                    entry.consecutive_failures += 1;
                    let failures = entry.consecutive_failures;
                    if failures == 1 {
                        push_to_buffer(
                            &state.log_buffers,
                            id,
                            "warn",
                            &format!("健康检查失败：{}", reason),
                        );
                    }
                    if failures >= *threshold {
                        // 冷却期内不重复重启
                        let last_restart = entry.restart_times.last().copied();
                        let cooled = last_restart
                            .map(|t| now - t >= HEALTH_RESTART_COOLDOWN_SECS)
                            .unwrap_or(true);
                        if cooled {
                            entry.consecutive_failures = 0;
                            entry
                                .restart_times
                                .retain(|t| now - *t < HEALTH_RESTART_WINDOW_SECS);
                            entry.restart_times.push(now);
                            restart_now = true;
                        }
                    }
                }
            }
            if restart_now {
                health_restarts.push((id.clone(), format!("{}：{}", name, value), *max_restarts));
            }
        }
        if became_ready {
            push_to_buffer(&state.log_buffers, id, "info", "健康检查恢复正常");
            let mut apps = state.apps.lock().unwrap();
            if let Some(instance) = apps.get_mut(id) {
                if !instance.ready {
                    instance.ready = true;
                }
            }
        }
    }

    // ---- 3. 自动重启 ----
    if !restart_ids.is_empty() {
        tokio::time::sleep(Duration::from_secs(2)).await;
        for rid in &restart_ids {
            let should_restart = state
                .apps
                .lock()
                .unwrap()
                .get(rid)
                .map(|i| !i.running)
                .unwrap_or(false);
            if !should_restart {
                continue;
            }
            // 退避与每小时上限：避免命令起不来时无限重启
            let allowed = {
                let now = now_ts();
                let mut trackers = state.exit_restarts.lock().unwrap();
                take_restart_budget(trackers.entry(rid.clone()).or_default(), now)
            };
            if !allowed {
                let name = state
                    .apps
                    .lock()
                    .unwrap()
                    .get(rid)
                    .map(|i| i.config.name.clone())
                    .unwrap_or_else(|| rid.clone());
                push_to_buffer(
                    &state.log_buffers,
                    rid,
                    "error",
                    "退出自动重启过于频繁，已暂停自动重启（请检查应用本身；手动启动可恢复）",
                );
                notify(
                    app,
                    "应用反复退出，已暂停自动重启",
                    &format!("{}：一小时内重启次数过多，请检查应用日志", name),
                );
                continue;
            }
            push_to_buffer(
                &state.log_buffers,
                rid,
                "info",
                "退出自动重启：重新启动进程...",
            );
            if spawn_and_track_unlocked(state, rid, "自动重启").is_none() {
                push_to_buffer(&state.log_buffers, rid, "info", "退出自动重启成功");
            } else {
                push_to_buffer(&state.log_buffers, rid, "error", "退出自动重启失败");
            }
        }
        save_apps_to_disk(state);
    }

    for (id, reason, limit) in &health_restarts {
        // 每小时重启次数上限：避免应用持续不健康时无限重启
        let restarts = {
            let health = state.health.lock().unwrap();
            health
                .get(id)
                .map(|h| h.restart_times.len() as u32)
                .unwrap_or(0)
        };
        if *limit != 0 && restarts > *limit {
            push_to_buffer(
                &state.log_buffers,
                id,
                "error",
                "健康检查触发的重启已达每小时上限，停止自动重启（请检查应用本身）",
            );
            notify(
                app,
                "应用不健康，已停止自动重启",
                &format!("{}\n已达每小时重启上限", reason),
            );
            continue;
        }
        push_to_buffer(
            &state.log_buffers,
            id,
            "warn",
            &format!("健康检查判定不健康，自动重启：{}", reason),
        );
        notify(app, "应用不健康，已自动重启", reason);
        if let Err(e) = restart_app_internal(app, state, id).await {
            push_to_buffer(
                &state.log_buffers,
                id,
                "error",
                &format!("健康检查重启失败: {}", e),
            );
        }
        save_apps_to_disk(state);
    }

    // ---- 4. 系统通知 ----
    // 窗口可见时界面内已有提示，只在托盘/后台时弹系统通知，避免重复打扰
    // 最小化的窗口在 Win32 下仍算 visible，但用户其实看不到界面，
    // 而前端此时 document.hidden 为真也不会提示——两边都不发就成了空档
    let window_visible = app
        .get_webview_window("main")
        .map(|w| w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false))
        .unwrap_or(false);
    if !window_visible && !exit_events.is_empty() {
        let body = exit_events
            .iter()
            .map(|(name, detail)| format!("{}（{}）", name, detail))
            .collect::<Vec<_>>()
            .join("\n");
        notify(app, "应用已退出", &body);
    }
}

/// 供健康检查内部使用的重启：等价于 restart_app 的"关闭旧进程 + 重新启动"两步
async fn restart_app_internal(
    app: &AppHandle,
    state: &State<'_, AppState>,
    id: &str,
) -> Result<(), String> {
    let mut prev_process = (None, None);
    {
        let mut apps = state.apps.lock().unwrap();
        let Some(instance) = apps.get_mut(id) else {
            return Err("应用不存在".to_string());
        };
        if instance.running {
            prev_process = (instance.pid, instance.start_time);
            reset_instance_running_state(instance);
            instance.exit_reason = Some("健康检查不健康，自动重启".to_string());
        }
    }
    state.health.lock().unwrap().remove(id);
    kill_child(&state.children, id, true, prev_process.0, prev_process.1);
    state.children.lock().unwrap().remove(id);
    stop_file_watcher(state, id);
    tokio::time::sleep(Duration::from_millis(500)).await;
    if spawn_and_track_unlocked(state, id, "健康检查重启").is_none() {
        start_file_watcher(state, app, id);
        Ok(())
    } else {
        Err("重启失败".to_string())
    }
}

#[cfg(test)]
mod decision_tests {
    use super::*;

    #[test]
    fn webview_process_name_match_is_case_insensitive() {
        use std::ffi::OsStr;
        assert!(is_webview_process(OsStr::new("msedgewebview2.exe")));
        assert!(is_webview_process(OsStr::new("MSEdgeWebView2.EXE")));
        assert!(!is_webview_process(OsStr::new("msedgewebview2")));
        assert!(!is_webview_process(OsStr::new("chrome.exe")));
        assert!(!is_webview_process(OsStr::new("app-m.exe")));
    }

    #[test]
    fn health_check_starts_after_ready_or_timeout() {
        let now = 10_000;
        // 已就绪：立即检查
        assert!(health_check_eligible(true, Some(now - 1), 30, now));
        // 未就绪但还在等待窗口内：先不检查
        assert!(!health_check_eligible(false, Some(now - 5), 30, now));
        // 未就绪且已超时：启动阶段视为结束，必须开始检查
        assert!(health_check_eligible(false, Some(now - 31), 30, now));
        // 没有启动时间（异常数据）：不阻塞检查
        assert!(health_check_eligible(false, None, 30, now));
    }

    #[test]
    fn ready_wait_timeout_detection() {
        assert!(!ready_wait_timed_out(Some(1_000), 30, 1_020));
        assert!(ready_wait_timed_out(Some(1_000), 30, 1_031));
        assert!(!ready_wait_timed_out(None, 30, 9_999));
    }

    #[test]
    fn exit_restart_has_backoff_and_hourly_cap() {
        let mut times = Vec::new();
        // 首次允许
        assert!(take_restart_budget(&mut times, 1_000));
        // 冷却期内不允许（默认 10 秒）
        assert!(!take_restart_budget(&mut times, 1_005));
        // 超过冷却期允许
        assert!(take_restart_budget(&mut times, 1_011));

        // 打满每小时上限后不再允许
        let mut times = Vec::new();
        let mut allowed = 0;
        for i in 0..30 {
            if take_restart_budget(&mut times, 1_000 + i as i64 * 11) {
                allowed += 1;
            }
        }
        assert_eq!(allowed, EXIT_RESTART_MAX_PER_HOUR);

        // 窗口外的记录被清理后重新放行
        assert!(take_restart_budget(
            &mut times,
            1_000 + EXIT_RESTART_WINDOW_SECS + 100
        ));
    }
}
