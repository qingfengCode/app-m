//! 常驻监控任务。
//!
//! 退出检测、退出自动重启、指标采样、就绪探测与健康检查都在后台线程里跑，
//! 不再依赖前端轮询——窗口隐藏到托盘、WebView 被节流甚至渲染进程异常，
//! 管理能力都不受影响。

use crate::commands::{
    is_awaiting_restart, is_os_helper_process, log_error, process_identity_matches, push_to_buffer,
    reset_instance_running_state, save_apps_to_disk, spawn_and_track_unlocked, start_file_watcher,
    stop_file_watcher, stop_for_restart, OldProcess, ProcessKey, CLOSE_TIMEOUT_SECS,
};
use crate::models::{
    now_ts, AppInstance, AppState, AppType, CommandResult, HealthInfo, HealthState, MetricPoint,
    ProcessInfo, ReadyCheckKind, SystemInfo, AUTO_RESTART_HINT,
};
use futures_util::FutureExt as _;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::sync::Mutex;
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

/// 包装进程退出后，它派生的、还活着的子进程（系统辅助进程除外）。
///
/// `cmd /C start xxx` 这类命令会把程序"分离"出去：cmd 退出，程序继续在后台跑。
/// Windows 不改写子进程记录的父 PID，所以包装进程刚退出时，按父子关系仍能找到它派生的进程。
/// 调用方必须保证 `root` 的 PID 此刻不会被回收（握着它的进程句柄），否则找到的可能是别人的子进程
pub(crate) fn surviving_descendants(sys: &sysinfo::System, root: Pid) -> Vec<ProcessKey> {
    collect_tree(sys, root)
        .into_iter()
        .filter(|pid| *pid != root)
        .filter_map(|pid| sys.process(pid))
        .filter(|proc_| !is_os_helper_process(proc_.name()))
        .map(|proc_| ProcessKey::new(Some(proc_.pid().as_u32()), Some(proc_.start_time())))
        .collect()
}

/// 检测到命令把程序分离出去时，写进应用日志的处理建议
const DETACHED_HINT: &str = "启动命令把程序分离到了后台（通常是用了 start 之类的写法）：这些进程已不受管理器跟踪，无法从界面停止（退出管理器时会一并结束）。请直接填写要启动的程序；要结束它们，到「系统工具箱 → 查找进程」里按进程名查找";

/// 发现子进程还活着之后，还要再复核这么多轮都活着，才判定为「分离运行」。
/// 每轮 2 秒，合计约 4 秒：收尾中的子进程、CLI 启动时顺带拉起的短期后台任务
/// （如 npm 的更新检查）一般撑不过这么久，而真正分离出去的程序会一直活着
const DETACHED_RECHECK_ROUNDS: u32 = 2;

/// 观察到退出、但还有子进程活着、等后续轮次复核的一次退出
struct PendingExit {
    /// 退出的那个包装进程的身份。两轮之间应用若被重新启动，记录就对不上了，作废
    root: ProcessKey,
    /// 第一轮取到的退出说明。退出状态只在还握着 Child 句柄时取得到，而句柄第一轮末尾就释放了，
    /// 结论那一轮只能沿用这一份——否则崩溃会被记成一句没有退出码的「进程已退出」
    exit_msg: String,
    /// 上一轮复核后仍活着的子进程。复核只按身份，不再按父子关系查找
    survivors: Vec<ProcessKey>,
    /// 还剩几轮复核
    remaining: u32,
}

/// 一次退出的结论：仍在后台运行的子进程数，加上这次退出的说明
type ExitVerdict = (usize, String);

/// 「包装进程退出了，但它派生的进程还在跑」的判定，跨多轮监控完成。
///
/// 子进程比包装进程多活一会儿是常事（收尾中的子进程、控制台宿主），只看退出的那一刻，
/// 每次正常退出都会被报成"分离运行"。所以第一轮发现有子进程还活着时先不下结论，
/// 之后每轮按身份复核，[`DETACHED_RECHECK_ROUNDS`] 轮之后还活着的才算数
#[derive(Default)]
struct DetachedCheck {
    pending: HashMap<String, PendingExit>,
}

impl DetachedCheck {
    /// 包装进程退出后每轮调用一次，返回结论（子进程数与这次退出的说明）。
    /// `None` 表示还下不了结论，下一轮接着调用。
    ///
    /// `exit_msg` 是调用方这一轮取得到的退出说明：当轮就下结论时原样带回；需要复核时记下来，
    /// 复核结束带回的是第一轮那一份
    fn observe_exit(
        &mut self,
        id: &str,
        root: ProcessKey,
        exit_msg: String,
        survivors: impl FnOnce() -> Vec<ProcessKey>,
        is_alive: impl Fn(&ProcessKey) -> bool,
    ) -> Option<ExitVerdict> {
        if let Some(mut pending) = self.pending.remove(id) {
            if pending.root == root {
                // 已经结束的不用再等；全都结束了就不必凑满轮数
                pending.survivors.retain(|key| is_alive(key));
                if pending.survivors.is_empty() || pending.remaining <= 1 {
                    return Some((pending.survivors.len(), pending.exit_msg));
                }
                pending.remaining -= 1;
                self.pending.insert(id.to_string(), pending);
                return None;
            }
            // 是上一次退出留下的记录（中间应用被重新启动过），作废，按第一轮处理
        }
        let survivors = survivors();
        if survivors.is_empty() {
            return Some((0, exit_msg));
        }
        self.pending.insert(
            id.to_string(),
            PendingExit {
                root,
                exit_msg,
                survivors,
                remaining: DETACHED_RECHECK_ROUNDS,
            },
        );
        None
    }

    /// 包装进程还活着：它已经被重新启动，上一次退出的待复核记录作废
    fn forget(&mut self, id: &str) {
        self.pending.remove(id);
    }
}

/// 一次进程树采样：CPU / 内存 / IO 都是树内所有进程的合计值
struct TreeSample {
    /// 用于展示与优雅关闭的主进程
    main_pid: u32,
    /// 树内进程数量
    count: u32,
    /// 树内全部进程（含根自身），监控循环用它们给 Job Object 补登记
    pids: Vec<Pid>,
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
        pids,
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
            let (now_ready, first_time) = {
                let mut apps = state.apps.lock().unwrap();
                match apps.get_mut(id) {
                    Some(instance) if instance.running => {
                        // 后台任务也在探测，可能刚先一步把就绪状态写上了：日志不重复记
                        let first_time = !instance.ready;
                        instance.ready = true;
                        (true, first_time)
                    }
                    _ => (false, false),
                }
            };
            if first_time {
                push_to_buffer(
                    &state.log_buffers,
                    id,
                    "info",
                    &format!("就绪探测通过（{}）", value),
                );
            }
            if now_ready {
                return true;
            }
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

/// 在应用**本次启动之后**的日志里查找关键字（就绪探测的 Log 方式）。
///
/// 日志缓冲里留着上一轮的输出（程序启动时还会从日志文件回填历史），只看"最近 N 条"挡不住它：
/// 关键字在上一轮出现过，新进程还没来得及输出就会被判定为就绪，
/// 批量启动"等它真正就绪再起下一个"的编排也就形同虚设
fn log_contains(state: &State<'_, AppState>, id: &str, keyword: &str) -> bool {
    let keyword = keyword.trim().to_lowercase();
    if keyword.is_empty() {
        return true;
    }
    let cursor = {
        let apps = state.apps.lock().unwrap();
        apps.get(id).and_then(|i| i.log_cursor)
    };
    let buffers = state.log_buffers.lock().unwrap();
    let Some(sink) = buffers.get(id) else {
        return false;
    };
    let sink = sink.lock().unwrap();
    let window = match cursor {
        Some(cursor) => sink.entries_since(cursor),
        // 没有游标（异常数据）时退化为只看最近 200 条
        None => {
            let start = sink.entries.len().saturating_sub(200);
            &sink.entries[start..]
        }
    };
    window
        .iter()
        .any(|e| e.content.to_lowercase().contains(&keyword))
}

/// 开始新一轮运行：清掉上一轮留下的探测状态。
///
/// 上一轮以"手动停止 / 强制关闭 / 手动重启"收尾时不会经过监控任务的退出检测，HealthState 会原样留下：
/// `ready_timeout_reported` 让新一轮的就绪超时不再提示、失败计数接着上一轮累加、
/// `last_check_at` 让首次检查被推迟一个间隔。只清"单次运行"的字段，`restart_times` 要跨重启累计——
/// 健康检查的每小时上限靠它，整条删掉的话上限永远达不到
pub(crate) fn begin_run_health(health: &Mutex<HashMap<String, HealthState>>, id: &str) {
    let mut health = health.lock().unwrap();
    if let Some(entry) = health.get_mut(id) {
        let restart_times = std::mem::take(&mut entry.restart_times);
        *entry = HealthState {
            restart_times,
            ..Default::default()
        };
    }
}

/// 发送系统通知。窗口不可见时（托盘常驻）尤其重要——界面内的提示此时看不到
fn notify<R: tauri::Runtime>(app: &AppHandle<R>, title: &str, body: &str) {
    // 通知插件没注册时直接跳过：正式运行时总会注册；端到端测试用的模拟运行时不注册，
    // 那里既不该因此 panic，也不该真的弹出通知
    if app
        .try_state::<tauri_plugin_notification::Notification<R>>()
        .is_none()
    {
        return;
    }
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

/// 重启预算是否因每小时上限而耗尽。
///
/// 与 [`take_restart_budget`] 返回 false 的另一种原因（10 秒冷却期内）区分开：
/// 冷却是正常节奏，静默跳过即可；耗尽才是「已暂停」，需要提示用户。
fn restart_budget_exhausted(times: &[i64], now: i64) -> bool {
    times
        .iter()
        .filter(|t| now - *t < EXIT_RESTART_WINDOW_SECS)
        .count()
        >= EXIT_RESTART_MAX_PER_HOUR as usize
}

/// 去掉退出原因末尾的「自动重启中」标记；没有可用原因时退回通用文案
fn without_auto_restart_hint(reason: Option<&str>) -> &str {
    reason
        .and_then(|r| r.strip_suffix(AUTO_RESTART_HINT))
        .unwrap_or("进程已退出")
}

/// 退出自动重启此刻是否管这个应用：只拉起本程序亲手启动过、且不是手动停掉的应用
/// （auto_restart_armed）；正在启动中的也要排除，否则会和手动启动撞车。
///
/// 收集候选与等完重启间隔之后各判定一次：间隔里应用可能被用户停掉（自动重启随之解除）、
/// 被手动启动，或者关掉了「退出自动重启」——间隔开始时的结论不能直接沿用
fn exit_restart_applies(instance: &AppInstance) -> bool {
    !instance.running
        && !instance.starting
        && instance.pid.is_none()
        && instance.auto_restart_armed
        && instance.config.exit_restart
        && matches!(instance.config.app_type, AppType::Command)
}

/// 当前进程下是否还有存活的 msedgewebview2 子进程。
///
/// WebView2 的浏览器进程可能因自身 fatal 错误退出（本机在 RDP + 老 NVIDIA
/// 驱动环境下已跨 154/155/156 三个运行时版本反复出现）。它一死，Tauri
/// 不会收到任何通知，窗口就永久黑屏——只能靠主动探测发现。
///
/// 传入的是本轮监控刚刷新过的进程表：全量刷新一遍进程在 Windows 上要几十毫秒，
/// 没必要为了看门狗每 2 秒再单独扫一次
fn webview_children_alive(sys: &sysinfo::System) -> bool {
    let me = std::process::id();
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
        // 已提示过「自动重启暂停」的应用（每轮按候选列表收敛，离开暂停状态后自动清掉）
        let mut restart_pause_reported = HashSet::new();
        // 等下一轮复核的「包装进程退出了、子进程还在跑」
        let mut detached = DetachedCheck::default();

        loop {
            ticker.tick().await;
            let state = app.state::<AppState>();
            // 单轮刷新异常（例如某个锁被 poison）不能终止常驻任务，
            // 否则退出检测与自动重启会永久失效
            let result = std::panic::AssertUnwindSafe(refresh_state(
                &app,
                &state,
                &mut restart_pause_reported,
                &mut detached,
            ))
            .catch_unwind()
            .await;
            let webview_alive = match result {
                Ok(alive) => alive,
                Err(_) => {
                    log_error(&state, "后台监控任务本轮刷新异常，已跳过并继续运行");
                    // 本轮没拿到进程快照：按存活处理，不累计死亡轮数，避免误判后重建窗口
                    true
                }
            };

            // ---- WebView2 看门狗：死亡自愈 ----
            if webview_alive {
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
async fn refresh_state<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    restart_pause_reported: &mut HashSet<String>,
    detached: &mut DetachedCheck,
) -> bool {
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

    let (restart_ids, has_changes, webview_alive) = {
        let mut sys = state.system.lock().unwrap();
        // 必须刷新全部进程：需要靠父子关系还原进程树
        sys.refresh_processes(ProcessesToUpdate::All, true);
        // 顺手用这份快照给 WebView2 看门狗做判定
        let webview_alive = webview_children_alive(&sys);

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
                detached.forget(id);
                let current_main = instance.pid;
                let sample = sample_tree(&sys, root, current_main, monitoring);

                // 进程只有在其父进程已加入 Job Object 之后创建才会自动继承。启动阶段补登记过一次，
                // 但树是活的：之后新冒出来的进程若恰好赶不上，在这里收进来——
                // 不然本程序异常退出时它们会留在后台
                let tree: Vec<u32> = sample.pids.iter().map(|p| p.as_u32()).collect();
                state.job_object.adopt_tree(&tree);

                // 主进程变了（如 npm 内部重启了子进程）：刷新记录，
                // 让优雅关闭目标与身份校验跟着更新
                if current_main != Some(sample.main_pid) {
                    instance.pid = Some(sample.main_pid);
                    // 创建时间直接取本轮快照：单独再查一次的话，进程若恰好在两次查询之间
                    // 退出会记成 None，之后关闭时的身份校验就永远对不上
                    instance.start_time = sys
                        .process(Pid::from_u32(sample.main_pid))
                        .map(|p| p.start_time());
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
                let mut should_auto_restart = instance.config.exit_restart
                    && matches!(instance.config.app_type, AppType::Command)
                    && !instance.stopping
                    // 手动停掉的、或根本不是本程序启动的，不算「意外退出」
                    && instance.auto_restart_armed;

                // 退出状态只在还握着 Child 句柄时取得到，而句柄在本轮末尾就会释放：
                // 先取出来，再去判断是不是分离运行（那个判定要隔几轮才下结论）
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

                // 命令把程序分离出去了（包装进程退出、程序还在后台跑）：要隔几轮复核才有结论，
                // 在那之前不动状态，所以这几秒里界面仍显示「运行中」。应用本来就不在运行中时没什么可复核的
                let mut survivors = 0;
                if instance.running {
                    match detached.observe_exit(
                        id,
                        instance.wrapper_key(),
                        exit_msg,
                        || {
                            // 只有本程序亲手启动、还握着 Child 句柄时才按父子关系找：
                            // 句柄没释放，包装进程的 PID 就不会被回收，找到的子进程一定属于这次运行。
                            // 上次会话遗留的应用没有句柄，那个 PID 此刻可能已经是别的进程的
                            if children.contains_key(id) {
                                surviving_descendants(&sys, root)
                            } else {
                                Vec::new()
                            }
                        },
                        |key| key.is_alive(),
                    ) {
                        None => continue,
                        // 复核之后的那一轮已经没有句柄、取不到退出状态了：带回来的是第一轮记下的说明
                        Some((count, concluded)) => {
                            survivors = count;
                            exit_msg = concluded;
                        }
                    }
                }

                if survivors > 0 {
                    exit_msg.push_str(&format!("，但它启动的 {} 个进程仍在后台运行", survivors));
                    // 分离出去的进程不受跟踪、也从界面上停不掉：再自动重启只会又分离出一份，越叠越多
                    should_auto_restart = false;
                    instance.auto_restart_armed = false;
                    push_to_buffer(&state.log_buffers, id, "warn", DETACHED_HINT);
                }

                if instance.running {
                    if instance.stopping {
                        push_to_buffer(&state.log_buffers, id, "info", "进程已退出，关闭完成");
                    } else {
                        push_to_buffer(&state.log_buffers, id, "warn", &exit_msg);
                        exited_apps.push(instance.config.name.clone());
                        exit_events.push((instance.config.name.clone(), exit_msg.clone()));
                    }
                    // 优雅关闭是用户自己要的，不留警告；其余退出原因落到卡片横幅上。
                    // 只有本轮真的发生了「运行中 → 已退出」才写：应用本来就没在运行时
                    // 走到这里只是收尾，不能把已有的退出原因盖成「进程已退出」。
                    // 关闭之后还有进程留在后台的除外：用户要的是停掉，而它没停
                    instance.exit_reason = if instance.stopping && survivors == 0 {
                        None
                    } else if should_auto_restart {
                        Some(format!("{}{}", exit_msg, AUTO_RESTART_HINT))
                    } else {
                        Some(exit_msg)
                    };
                }
                reset_instance_running_state(instance);
                exited_ids.push(id.clone());
            }
        }

        let mut restart_ids: Vec<String> = Vec::new();
        // 直接复用上方已持有的 apps 锁，避免对同一 Mutex 重复加锁导致自死锁
        for id in &app_ids {
            if apps.get(id).is_some_and(exit_restart_applies) {
                restart_ids.push(id.clone());
            }
        }

        children.retain(|_id, child| matches!(child.try_wait(), Ok(None)));

        // 重启候选是按状态判定的，暂停期间每一轮都在，不能作为「有变化」的依据：
        // 否则应用停在那里什么都不做，apps.json 也会每 2 秒被重写两次
        let has_changes = !exited_apps.is_empty();
        (restart_ids, has_changes, webview_alive)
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

    let mut health_restarts: Vec<(String, String)> = Vec::new();
    for (id, name, kind, value, threshold, max_restarts) in &health_probes {
        let result = if *kind == ReadyCheckKind::Log {
            Err("健康检查不支持日志关键字".to_string())
        } else {
            probe(kind, value).await
        };
        let now = now_ts();
        let mut restart_now = false;
        let mut limit_reached = false;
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
                    entry.limit_reported = false;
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
                        entry
                            .restart_times
                            .retain(|t| now - *t < HEALTH_RESTART_WINDOW_SECS);
                        // 冷却期内不重复重启
                        let cooled = entry
                            .restart_times
                            .last()
                            .map(|t| now - t >= HEALTH_RESTART_COOLDOWN_SECS)
                            .unwrap_or(true);
                        if cooled {
                            entry.consecutive_failures = 0;
                            if *max_restarts != 0
                                && entry.restart_times.len() >= *max_restarts as usize
                            {
                                // 上限必须在这里、记账之前拦：先把这次重启记上、留到后面再判断的话，
                                // 持续不健康的应用会每一轮都走一遍「记一次 → 被拦住 → 弹通知」
                                if !entry.limit_reported {
                                    entry.limit_reported = true;
                                    limit_reached = true;
                                }
                            } else {
                                entry.restart_times.push(now);
                                entry.limit_reported = false;
                                restart_now = true;
                            }
                        }
                    }
                }
            }
            if restart_now {
                health_restarts.push((id.clone(), format!("{}：{}", name, value)));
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
        if limit_reached {
            push_to_buffer(
                &state.log_buffers,
                id,
                "error",
                "健康检查触发的重启已达每小时上限，停止自动重启（请检查应用本身）",
            );
            notify(
                app,
                "应用不健康，已停止自动重启",
                &format!("{}：{}\n已达每小时重启上限", name, value),
            );
        }
    }

    // ---- 3. 自动重启 ----
    // 无论本轮有没有候选都收敛一次：应用离开暂停状态（被手动启动、删除）后就不是候选了，
    // 这时必须把它从「已提示」里清掉，下一次再撞上限才能重新提示
    restart_pause_reported.retain(|id| restart_ids.contains(id));
    if !restart_ids.is_empty() {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut state_changed = false;
        for rid in &restart_ids {
            // 间隔里状态可能已经变了，按同一条件重新判定，不能只看「没在运行」
            let should_restart = state
                .apps
                .lock()
                .unwrap()
                .get(rid)
                .is_some_and(exit_restart_applies);
            if !should_restart {
                continue;
            }
            // 退避与每小时上限：避免命令起不来时无限重启
            let (allowed, exhausted) = {
                let now = now_ts();
                let mut trackers = state.exit_restarts.lock().unwrap();
                let times = trackers.entry(rid.clone()).or_default();
                let allowed = take_restart_budget(times, now);
                (allowed, !allowed && restart_budget_exhausted(times, now))
            };
            if !allowed {
                // 只是 10 秒冷却期内（上一次重启刚发生）：正常节奏，静默等下一轮
                if !exhausted {
                    continue;
                }
                if restart_pause_reported.insert(rid.clone()) {
                    state_changed = true;
                    let name = state
                        .apps
                        .lock()
                        .unwrap()
                        .get(rid)
                        .map(|i| i.config.name.clone())
                        .unwrap_or_else(|| rid.clone());
                    {
                        let mut apps = state.apps.lock().unwrap();
                        if let Some(inst) = apps.get_mut(rid) {
                            // 横幅上的「自动重启中...」已经不成立，换成暂停原因
                            inst.exit_reason = Some(format!(
                                "{}（已暂停自动重启：一小时内重启次数过多）",
                                without_auto_restart_hint(inst.exit_reason.as_deref())
                            ));
                        }
                    }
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
                }
                continue;
            }
            push_to_buffer(
                &state.log_buffers,
                rid,
                "info",
                "退出自动重启：重新启动进程...",
            );
            // 这里有意在异步任务里同步等待：启动过程要轮询等子进程树稳定（约 0.3~1.5 秒），期间
            // 整个监控循环停摆。这是算过账的取舍——Tauri 的异步运行时是多线程的，卡住的只是
            // 这一个工作线程，前端命令照常响应；代价仅是同一轮里其它应用的退出检测、探测
            // 顺延一两秒，而且只在真的发生重启时才有。挪进 spawn_blocking 需要把 State
            // 变成 'static，要改 AppState 的持有方式，不值得
            if spawn_and_track_unlocked(state, rid, "自动重启").is_none() {
                push_to_buffer(&state.log_buffers, rid, "info", "退出自动重启成功");
            } else {
                push_to_buffer(&state.log_buffers, rid, "error", "退出自动重启失败");
            }
            state_changed = true;
        }
        if state_changed {
            save_apps_to_disk(state);
        }
    }

    // ---- 健康检查触发的重启（每小时上限已在上面判定并记账，走到这里的都是允许的）----
    for (id, reason) in &health_restarts {
        // 先重启再提示：探测与这里之间应用可能已被手动停止，没重启成就不该报"已自动重启"
        match restart_app_internal(app, state, id).await {
            Ok(true) => {
                push_to_buffer(
                    &state.log_buffers,
                    id,
                    "warn",
                    &format!("健康检查判定不健康，自动重启：{}", reason),
                );
                notify(app, "应用不健康，已自动重启", reason);
            }
            // 应用在探测之后被手动停止 / 删除，或状态正处在变化中：这一次不重启，也不提示
            Ok(false) => continue,
            Err(e) => push_to_buffer(
                &state.log_buffers,
                id,
                "error",
                &format!("健康检查判定不健康（{}），自动重启失败：{}", reason, e),
            ),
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

    // 返回给看门狗：本轮刷新时 WebView2 进程是否还在
    webview_alive
}

/// 供健康检查内部使用的重启：等价于 restart_app 的"关闭旧进程 + 重新启动"两步。
///
/// 返回是否真的重启了。探测与重启之间隔着其它应用的探测（每条最长 3 秒），这期间应用
/// 可能已被用户停掉、删除，或正在启动 / 关闭中——只重启一个确实在跑且状态稳定的应用，
/// 否则用户刚停掉的东西会被一次过期的判定重新拉起
async fn restart_app_internal<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    id: &str,
) -> Result<bool, String> {
    if stop_for_restart(state, id, true)? != OldProcess::Stopped {
        return Ok(false);
    }
    // 旧运行的文件监控随之作废，拉起新进程后重新挂一个
    stop_file_watcher(state, id);
    tokio::time::sleep(Duration::from_millis(500)).await;
    if !is_awaiting_restart(state, id) {
        return Ok(false);
    }
    if spawn_and_track_unlocked(state, id, "健康检查重启").is_none() {
        start_file_watcher(state, app, id);
        Ok(true)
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

    /// 冷却期内的拒绝不算「耗尽」：两者必须区分开，
    /// 否则正常退避的每一轮都会被当成「已暂停」，每 2 秒弹一次系统通知
    #[test]
    fn restart_budget_tells_cooldown_from_exhaustion() {
        let mut times = Vec::new();
        assert!(take_restart_budget(&mut times, 1_000));
        // 10 秒冷却期内：被拒绝，但没有耗尽
        assert!(!take_restart_budget(&mut times, 1_005));
        assert!(!restart_budget_exhausted(&times, 1_005));

        let times: Vec<i64> = (0..EXIT_RESTART_MAX_PER_HOUR)
            .map(|i| 1_000 + i as i64 * 11)
            .collect();
        assert!(restart_budget_exhausted(&times, 2_000));
        // 窗口外的记录不计入
        assert!(!restart_budget_exhausted(
            &times,
            1_000 + EXIT_RESTART_WINDOW_SECS + 100
        ));
    }

    /// 重启被暂停后，卡片横幅不能继续显示「自动重启中」
    #[test]
    fn auto_restart_hint_is_stripped_for_paused_banner() {
        assert_eq!(
            without_auto_restart_hint(Some("进程异常退出 (退出码: 1) (自动重启中...)")),
            "进程异常退出 (退出码: 1)"
        );
        assert_eq!(without_auto_restart_hint(Some("进程已退出")), "进程已退出");
        assert_eq!(without_auto_restart_hint(None), "进程已退出");
    }

    /// 手动停止 / 重启不会经过退出检测，上一轮的探测状态会被原样留到下一轮：
    /// 新一轮开始时必须清掉单次运行的字段，只保留跨重启累计的 restart_times
    #[test]
    fn begin_run_health_clears_per_run_state_but_keeps_restart_budget() {
        use crate::models::HealthState;

        let health = Mutex::new(HashMap::from([(
            "app".to_string(),
            HealthState {
                ready_timeout_reported: true,
                consecutive_failures: 2,
                last_check_at: 1_000,
                healthy: false,
                restart_times: vec![900, 950],
                limit_reported: true,
            },
        )]));

        begin_run_health(&health, "app");
        {
            let health = health.lock().unwrap();
            let entry = &health["app"];
            assert!(
                !entry.ready_timeout_reported,
                "新一轮的就绪超时必须还能提示"
            );
            assert_eq!(entry.consecutive_failures, 0, "失败计数不能接着上一轮累加");
            assert_eq!(entry.last_check_at, 0, "首次检查不该被推迟一个间隔");
            assert!(!entry.limit_reported);
            assert_eq!(
                entry.restart_times,
                vec![900, 950],
                "每小时上限靠 restart_times 跨重启累计"
            );
        }

        // 没有记录的应用不凭空创建
        begin_run_health(&health, "other");
        assert!(!health.lock().unwrap().contains_key("other"));
    }

    fn key(pid: u32) -> ProcessKey {
        ProcessKey::new(Some(pid), Some(1_000))
    }

    /// 一直调到得出结论，返回「第一轮之后又调了几轮」与结论（子进程数、退出说明）。
    /// 复核时传进去的退出说明是取不到状态时的兜底文案，结论里不该出现它
    fn conclude(
        check: &mut DetachedCheck,
        id: &str,
        root: ProcessKey,
        is_alive: impl Fn(&ProcessKey) -> bool,
    ) -> (usize, Option<ExitVerdict>) {
        for rounds in 1..=10 {
            let result = check.observe_exit(
                id,
                root,
                "进程已退出".to_string(),
                || unreachable!("复核不再按父子关系查找"),
                &is_alive,
            );
            if result.is_some() {
                return (rounds, result);
            }
        }
        panic!("复核了 10 轮还没有结论");
    }

    fn exited_normally() -> String {
        "进程正常退出 (退出码: 0)".to_string()
    }

    /// 没有子进程活着：退出当轮就能下结论，带回的就是这一轮的退出说明，不留待复核记录
    #[test]
    fn exit_without_survivors_is_concluded_on_the_spot() {
        let mut check = DetachedCheck::default();
        let verdict = check.observe_exit("a", key(1), exited_normally(), Vec::new, |_| {
            unreachable!("没有子进程可复核")
        });
        assert_eq!(verdict, Some((0, exited_normally())));
        assert!(check.pending.is_empty());
    }

    /// 有子进程活着时当轮不下结论；之后只按上一轮记下的身份复核，
    /// 不再按父子关系找（那时 Child 句柄已释放，包装进程的 PID 可能已被回收），
    /// 且要连续复核满 DETACHED_RECHECK_ROUNDS 轮都活着才算数。
    /// 结论带回的是第一轮的退出说明：那时还握着句柄、取得到退出状态
    #[test]
    fn survivors_must_stay_alive_through_every_recheck() {
        let mut check = DetachedCheck::default();
        let first = check.observe_exit(
            "a",
            key(1),
            exited_normally(),
            || vec![key(2), key(3), key(4)],
            |_| unreachable!("第一轮不复核"),
        );
        assert_eq!(first, None, "第一轮应该等后面复核");

        let (rounds, verdict) = conclude(&mut check, "a", key(1), |key| key.pid != Some(3));
        assert_eq!(
            verdict,
            Some((2, exited_normally())),
            "第一轮还在、后来结束了的不算"
        );
        assert_eq!(
            rounds, DETACHED_RECHECK_ROUNDS as usize,
            "每一步复核都要隔一个监控周期"
        );
        assert!(check.pending.is_empty(), "结论下过后记录要清掉");
    }

    /// 短命的子进程（收尾中的、CLI 顺带拉起的后台任务）在确认窗口内就结束了：
    /// 不算分离运行，也不必凑满轮数；崩溃的退出码不能因此丢掉
    #[test]
    fn survivors_that_end_within_the_window_are_not_counted() {
        let mut check = DetachedCheck::default();
        let crashed = "进程异常退出 (退出码: 1)".to_string();
        let first = check.observe_exit(
            "a",
            key(1),
            crashed.clone(),
            || vec![key(2)],
            |_| unreachable!("第一轮不复核"),
        );
        assert_eq!(first, None);

        assert_eq!(
            conclude(&mut check, "a", key(1), |_| false),
            (1, Some((0, crashed)))
        );
    }

    /// 复核期间应用被重新启动又退出了：上一次的待复核记录必须作废，
    /// 不能拿上一次运行的子进程、退出说明给这一次充数
    #[test]
    fn pending_record_of_a_previous_run_is_discarded() {
        let mut check = DetachedCheck::default();
        assert_eq!(
            check.observe_exit(
                "a",
                key(1),
                "上一次的退出说明".to_string(),
                || vec![key(2)],
                |_| { true }
            ),
            None
        );

        let again = check.observe_exit(
            "a",
            key(9),
            "这一次的退出说明".to_string(),
            || vec![key(5)],
            |_| true,
        );
        assert_eq!(again, None, "是另一次运行，应按第一轮处理");
        assert_eq!(
            conclude(&mut check, "a", key(9), |key| key.pid == Some(5)),
            (
                DETACHED_RECHECK_ROUNDS as usize,
                Some((1, "这一次的退出说明".to_string()))
            )
        );
    }

    /// 包装进程又活着（应用被重新启动）：上一次退出留下的待复核记录作废
    #[test]
    fn forgetting_clears_the_pending_record() {
        let mut check = DetachedCheck::default();
        assert_eq!(
            check.observe_exit("a", key(1), exited_normally(), || vec![key(2)], |_| true),
            None
        );
        check.forget("a");
        assert_eq!(
            check.observe_exit("a", key(1), exited_normally(), Vec::new, |_| true),
            Some((0, exited_normally()))
        );
    }
}

/// 带着真实进程跑后台监控的完整一轮：退出检测、自动重启、就绪探测、健康检查、
/// 分离运行的判定，以及它们与应用状态的交接
#[cfg(all(test, target_os = "windows"))]
mod refresh_flow_tests {
    use super::*;
    use crate::commands::{
        is_process_alive, kill_tree, load_apps, mark_manually_stopped,
        reset_instance_running_state, save_apps_to_disk, start_app_process, stop_app,
    };
    use crate::models::test_support::{
        add_test_app, command_app, instance_of, log_lines, wait_for, TestApp,
    };
    use crate::models::{AddAppParams, AUTO_RESTART_HINT};

    /// 足够跑完整个测试的常驻进程
    const PING: &str = "ping -n 60 127.0.0.1";

    /// 搭好监控状态的测试环境，`tick` 等价于监控任务的一轮刷新
    struct Monitored {
        test: TestApp,
        reported: HashSet<String>,
        detached: DetachedCheck,
    }

    impl Monitored {
        fn new(tag: &str) -> Self {
            Self::over(TestApp::new(tag))
        }

        /// 接管一个现成的数据目录（见 [`TestApp::with_data_dir`]）
        fn over(test: TestApp) -> Self {
            Self {
                test,
                reported: HashSet::new(),
                detached: DetachedCheck::default(),
            }
        }

        async fn tick(&mut self) {
            refresh_state(
                &self.test.handle(),
                &self.test.state(),
                &mut self.reported,
                &mut self.detached,
            )
            .await;
        }

        /// 添加并启动一个应用，返回它的 id
        fn start(&self, params: AddAppParams) -> String {
            let state = self.test.state();
            let id = add_test_app(&state, params);
            assert!(start_app_process(&state, &id, "").is_none(), "应能启动");
            id
        }

        fn instance(&self, id: &str) -> AppInstance {
            instance_of(&self.test.state(), id)
        }

        fn log(&self, id: &str) -> Vec<String> {
            log_lines(&self.test.state(), id)
        }
    }

    /// 一棵进程树：包装进程与主进程
    #[derive(Clone, Copy)]
    struct Tree {
        wrapper: u32,
        main: u32,
    }

    impl Tree {
        fn of(instance: &AppInstance) -> Self {
            Tree {
                wrapper: instance.wrapper_pid.expect("应记录包装进程"),
                main: instance.pid.expect("应记录主进程"),
            }
        }

        fn alive(&self) -> bool {
            is_process_alive(self.wrapper) && is_process_alive(self.main)
        }

        fn gone(&self) -> bool {
            !is_process_alive(self.wrapper) && !is_process_alive(self.main)
        }
    }

    /// 模拟崩溃：主进程从外面被结束，包装进程随之退出
    fn crash(instance: &AppInstance) -> Tree {
        let tree = Tree::of(instance);
        kill_tree(tree.main);
        wait_for("包装进程随主进程退出", || {
            !is_process_alive(tree.wrapper)
        });
        tree
    }

    /// 在跑的应用巡检时只采样，不动它的状态
    #[tokio::test]
    async fn a_running_app_stays_running_and_gets_sampled() {
        let mut m = Monitored::new("a_running_app_stays_running");
        let id = m.start(command_app("巡检", PING));

        m.tick().await;
        m.tick().await;

        let instance = m.instance(&id);
        assert!(instance.running);
        let info = instance.process_info.expect("应采集到进程信息");
        assert!(
            info.process_count >= 2,
            "包装进程加主进程至少两个，实际 {}",
            info.process_count
        );
        assert!(instance.exit_reason.is_none());
        let state = m.test.state();
        assert!(
            state.metrics.lock().unwrap().contains_key(&id),
            "应记录指标点"
        );
        assert!(
            !state.health.lock().unwrap().contains_key(&id),
            "没配探测不该建健康状态"
        );
        assert!(state.children.lock().unwrap().contains_key(&id));
    }

    /// 进程自己崩了：下一轮巡检记下退出码、释放句柄，之后的巡检不再改写这条原因
    #[tokio::test]
    async fn a_crash_is_recorded_with_its_exit_code() {
        let mut m = Monitored::new("a_crash_is_recorded");
        let id = m.start(command_app("崩溃", PING));
        m.tick().await;
        let tree = Tree::of(&m.instance(&id));

        crash(&m.instance(&id));
        m.tick().await;

        let instance = m.instance(&id);
        assert!(!instance.running);
        assert!(instance.pid.is_none() && instance.wrapper_pid.is_none());
        let reason = instance.exit_reason.expect("应记下退出原因");
        assert!(reason.starts_with("进程异常退出 (退出码: "), "{reason}");
        assert!(
            !reason.contains(AUTO_RESTART_HINT),
            "没开退出自动重启: {reason}"
        );
        assert!(
            m.log(&id).iter().any(|line| line == &reason),
            "退出原因应进应用日志"
        );
        assert!(
            m.test.state().children.lock().unwrap().get(&id).is_none(),
            "已退出进程的句柄应释放"
        );
        assert!(tree.gone());

        m.tick().await;
        assert_eq!(
            m.instance(&id).exit_reason.as_deref(),
            Some(reason.as_str())
        );
    }

    /// 开了退出自动重启：崩溃后挂出「自动重启中」的原因，随后拉起新进程并撤掉横幅；
    /// 旧进程树必须已经结束，新进程重新登记、重新武装
    #[tokio::test]
    async fn exit_auto_restart_brings_the_app_back() {
        let mut m = Monitored::new("exit_auto_restart_brings_the_app_back");
        let mut params = command_app("自动重启", PING);
        params.exit_restart = Some(true);
        let id = m.start(params);
        m.tick().await;
        let old = Tree::of(&m.instance(&id));

        crash(&m.instance(&id));
        // 这一轮里先检测到退出，再隔 2 秒自动重启
        m.tick().await;

        let instance = m.instance(&id);
        assert!(instance.running, "应已被自动重启拉起");
        let new = Tree::of(&instance);
        assert_ne!(new.wrapper, old.wrapper, "包装进程应换成新的");
        assert!(
            instance.exit_reason.is_none(),
            "拉起成功后「自动重启中」的横幅应撤掉"
        );
        assert!(instance.auto_restart_armed);
        wait_for("旧进程树结束", || old.gone());
        wait_for("新进程树在跑", || new.alive());
        let log = m.log(&id);
        assert!(log.iter().any(|line| line == "退出自动重启成功"), "{log:?}");
        assert!(
            log.iter().any(|line| line == "进程异常退出 (退出码: 1)"),
            "崩溃的退出码应原样进应用日志: {log:?}"
        );
        assert_eq!(
            m.test
                .state()
                .exit_restarts
                .lock()
                .unwrap()
                .get(&id)
                .map(Vec::len),
            Some(1),
            "这次重启占一个额度"
        );
    }

    /// 手动停掉的应用不会被巡检报成「进程退出」：那是用户自己要的
    #[tokio::test]
    async fn a_manually_stopped_app_is_not_reported_as_exited() {
        let mut m = Monitored::new("a_manually_stopped_app_is_not_reported");
        let id = m.start(command_app("手动停止", PING));
        m.tick().await;

        stop_app(m.test.state(), id.clone(), true).await.unwrap();
        let log_after_stop = m.log(&id).len();
        m.tick().await;
        m.tick().await;

        let instance = m.instance(&id);
        assert!(!instance.running && instance.exit_reason.is_none());
        let later = m.log(&id);
        assert_eq!(
            later.len(),
            log_after_stop,
            "巡检不该再往日志里写退出事件: {later:?}"
        );
    }

    /// 关闭信号发出后进程自己退出：收尾由监控完成，不留横幅
    #[tokio::test]
    async fn a_graceful_close_is_finalized_by_the_monitor() {
        let mut m = Monitored::new("a_graceful_close_is_finalized");
        let id = m.start(command_app("优雅关闭", PING));
        m.tick().await;
        let tree = Tree::of(&m.instance(&id));
        // 关闭信号已发出的那一刻（控制台进程收不到信号，这里直接置位）
        {
            let state = m.test.state();
            let mut apps = state.apps.lock().unwrap();
            let instance = apps.get_mut(&id).unwrap();
            instance.stopping = true;
            instance.stop_requested_at = Some(now_ts());
            instance.auto_restart_armed = false;
        }

        crash(&m.instance(&id));
        m.tick().await;

        let instance = m.instance(&id);
        assert!(!instance.running);
        assert!(
            !instance.stopping && instance.stop_requested_at.is_none(),
            "关闭中的标记应收掉"
        );
        assert!(instance.exit_reason.is_none());
        assert!(
            m.log(&id).iter().any(|line| line == "进程已退出，关闭完成"),
            "{:?}",
            m.log(&id)
        );
        assert!(tree.gone());
    }

    /// `cmd /C start xxx`：包装进程立即退出，程序留在后台。复核期不下结论；
    /// 判定后写明原因与处理建议，并且不触发退出自动重启——否则每重启一次就多分离出一份
    #[tokio::test]
    async fn a_detached_command_is_reported_and_never_auto_restarted() {
        let mut m = Monitored::new("a_detached_command");
        let mut params = command_app("分离运行", "start /b ping -n 60 127.0.0.1");
        params.exit_restart = Some(true);
        let id = m.start(params);

        let instance = m.instance(&id);
        let wrapper = instance.wrapper_pid.expect("应记录包装进程");
        let survivor = instance.pid.expect("start 出来的程序被记成主进程");
        wait_for("包装进程随 start 立即退出", || {
            !is_process_alive(wrapper)
        });
        assert!(is_process_alive(survivor), "分离出去的程序还在后台跑");

        // 复核期：每轮都不下结论，状态原样
        for _ in 0..DETACHED_RECHECK_ROUNDS {
            m.tick().await;
            let pending = m.instance(&id);
            assert!(pending.running, "复核期还没下结论，不该改成已停止");
            assert!(pending.exit_reason.is_none(), "复核期不该写退出原因");
        }

        m.tick().await;

        let concluded = m.instance(&id);
        assert!(!concluded.running);
        assert!(concluded.pid.is_none() && concluded.wrapper_pid.is_none());
        let reason = concluded.exit_reason.expect("应写明退出原因");
        assert_eq!(
            reason, "进程正常退出 (退出码: 0)，但它启动的 1 个进程仍在后台运行",
            "退出码照常保留，并说明还有进程留在后台"
        );
        assert!(
            !reason.contains(AUTO_RESTART_HINT),
            "分离运行不自动重启: {reason}"
        );
        assert!(!concluded.auto_restart_armed);
        let log = m.log(&id);
        assert!(log.iter().any(|line| line == DETACHED_HINT), "{log:?}");
        assert!(
            m.test.state().children.lock().unwrap().is_empty(),
            "没有新的进程被拉起"
        );
        assert!(is_process_alive(survivor), "分离出去的程序还在后台跑");

        // 之后的巡检也不会把它重新拉起
        m.tick().await;
        m.tick().await;
        assert!(!m.instance(&id).running);
        assert!(m.test.state().children.lock().unwrap().is_empty());

        // 分离出去的进程不在任何句柄名下，测试自己收尾
        kill_tree(survivor);
        wait_for("分离出去的进程结束", || {
            !is_process_alive(survivor)
        });
    }

    /// 巡检把一次退出判成意外退出后，要等 2 秒才自动重启。这 2 秒里应用被用户停掉的话，关闭必须赢：
    /// 强制关闭是「先结束进程、后落定状态」，万一巡检恰好先看到进程退出，关闭命令的收尾
    /// （重置状态、解除自动重启）就落在重启间隔里——等完 2 秒不能再把它拉起来。
    ///
    /// 撞上这一下的概率很低（进程退出到结束命令返回只有几毫秒），所以这里直接把先后顺序摆出来验证
    #[test]
    fn a_stop_landing_in_the_restart_delay_wins() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let m = Monitored::new("stop_in_restart_delay");
        let mut params = command_app("重启间隔里被停止", PING);
        params.exit_restart = Some(true);
        let id = m.start(params);
        let old = Tree::of(&m.instance(&id));
        crash(&m.instance(&id));
        let state = m.test.state();
        let handle = m.test.handle();
        let mut reported = HashSet::new();
        let mut detached = DetachedCheck::default();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                wait_for("巡检记下这次退出", || {
                    !instance_of(&state, &id).running
                });
                // 强制关闭的收尾：stop_app 在结束进程之后落定状态的那一段
                let mut apps = state.apps.lock().unwrap();
                let instance = apps.get_mut(&id).unwrap();
                reset_instance_running_state(instance);
                mark_manually_stopped(instance);
            });
            rt.block_on(refresh_state(&handle, &state, &mut reported, &mut detached));
        });

        let instance = m.instance(&id);
        assert!(!instance.running, "用户已经停掉的应用不能被自动重启拉起");
        assert!(!instance.auto_restart_armed);
        let log = m.log(&id);
        assert!(
            !log.iter().any(|line| line.starts_with("退出自动重启")),
            "{log:?}"
        );
        assert!(old.gone());
        assert!(
            m.test.state().children.lock().unwrap().is_empty(),
            "不该有新进程被登记"
        );
    }

    /// 比包装进程多活一会儿的短命子进程（CLI 顺带拉起的后台任务）不算分离运行：
    /// 复核时它已经结束，这次退出按普通的正常退出处理
    #[tokio::test]
    async fn short_lived_children_do_not_count_as_detached() {
        let mut m = Monitored::new("short_lived_children");
        // 包装进程立即退出；它 start 出来的 ping 只再跑 2 秒左右
        let id = m.start(command_app("短命子进程", "start /b ping -n 3 127.0.0.1"));
        let survivor = m.instance(&id).pid.expect("start 出来的 ping");

        // 第一轮时它多半还活着：进入复核；碰巧已经结束则直接下结论，两种都不该误判
        m.tick().await;
        wait_for("短命子进程自己结束", || {
            !is_process_alive(survivor)
        });
        for _ in 0..DETACHED_RECHECK_ROUNDS {
            m.tick().await;
        }

        let instance = m.instance(&id);
        assert!(!instance.running);
        assert_eq!(
            instance.exit_reason.as_deref(),
            Some("进程正常退出 (退出码: 0)")
        );
        let log = m.log(&id);
        assert!(!log.iter().any(|line| line == DETACHED_HINT), "{log:?}");
    }

    /// 日志方式的就绪探测只认本次启动之后的输出：上一轮留在缓冲区里的关键字不算
    #[tokio::test]
    async fn log_ready_probe_only_trusts_the_current_run() {
        let mut m = Monitored::new("log_ready_probe");
        let stale = {
            let state = m.test.state();
            let mut params = command_app("旧输出", PING);
            params.ready_check = Some(ReadyCheckKind::Log);
            params.ready_check_value = Some("SERVER_READY".into());
            let id = add_test_app(&state, params);
            // 上一轮运行留在缓冲区里的输出，恰好带着关键字
            push_to_buffer(&state.log_buffers, &id, "info", "上一轮: SERVER_READY");
            assert!(start_app_process(&state, &id, "").is_none());
            id
        };
        let mut params = command_app("本次输出", "echo SERVER_READY && ping -n 60 127.0.0.1");
        params.ready_check = Some(ReadyCheckKind::Log);
        params.ready_check_value = Some("SERVER_READY".into());
        let fresh = m.start(params);
        // 子进程的输出由独立线程读取，等它进入缓冲区
        wait_for("本次启动的输出进入日志", || {
            m.log(&fresh)
                .iter()
                .any(|line| line.contains("SERVER_READY"))
        });

        m.tick().await;
        m.tick().await;

        assert!(!m.instance(&stale).ready, "上一轮的关键字不算就绪");
        assert!(m.instance(&fresh).ready, "本次启动后的关键字才算就绪");
        assert!(
            m.log(&fresh)
                .iter()
                .any(|line| line.contains("就绪探测通过")),
            "{:?}",
            m.log(&fresh)
        );
        assert!(
            !m.log(&stale)
                .iter()
                .any(|line| line.contains("就绪探测通过")),
            "{:?}",
            m.log(&stale)
        );
    }

    /// 健康检查连续失败达到阈值：自动重启一次，旧进程确实结束、新进程在跑；
    /// 重启后有冷却期，紧接着的失败不会马上再重启一次
    #[tokio::test]
    async fn a_failing_health_check_restarts_the_app_once() {
        let mut m = Monitored::new("a_failing_health_check");
        // 就绪探测指向一个确实在监听的端口，好让启动阶段尽快结束；健康检查指向没人监听的端口
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ready_port = listener.local_addr().unwrap().port();
        let dead_port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = probe.local_addr().unwrap().port();
            // 绑定一放开就没人监听了
            port
        };
        let mut params = command_app("不健康", PING);
        params.ready_check = Some(ReadyCheckKind::Tcp);
        params.ready_check_value = Some(ready_port.to_string());
        params.health_check = Some(ReadyCheckKind::Tcp);
        params.health_check_value = Some(dead_port.to_string());
        params.health_failure_threshold = Some(1);
        params.max_health_restarts = Some(3);
        let id = m.start(params);
        let old = Tree::of(&m.instance(&id));

        m.tick().await;
        assert!(m.instance(&id).ready, "端口在监听，应判定就绪");

        // 健康检查失败 → 自动重启
        m.tick().await;

        let instance = m.instance(&id);
        assert!(instance.running, "应已被重启");
        let new = Tree::of(&instance);
        assert_ne!(new.wrapper, old.wrapper, "包装进程应换成新的");
        wait_for("旧进程树结束", || old.gone());
        wait_for("新进程树在跑", || new.alive());
        let log = m.log(&id);
        assert!(
            log.iter()
                .any(|line| line.contains("健康检查判定不健康，自动重启")),
            "{log:?}"
        );
        let restarts = |m: &Monitored| {
            m.test
                .state()
                .health
                .lock()
                .unwrap()
                .get(&id)
                .map(|h| h.restart_times.len())
        };
        assert_eq!(restarts(&m), Some(1), "记一次重启");

        // 新一轮运行的头几次检查同样失败，但冷却期内不再重启
        m.tick().await;
        m.tick().await;
        assert_eq!(restarts(&m), Some(1), "冷却期内不该再重启");
        assert_eq!(m.instance(&id).wrapper_pid, Some(new.wrapper));
    }

    /// 改了监控目录里的文件：在跑的应用被换成新进程；手动停掉之后文件监控随之摘掉
    #[tokio::test]
    async fn a_file_change_restarts_a_running_app() {
        let m = Monitored::new("a_file_change_restarts");
        let watch_dir = m.test.data_dir().join("watched");
        std::fs::create_dir(&watch_dir).unwrap();
        let mut params = command_app("文件变更", PING);
        params.watch_restart = Some(true);
        params.watch_dirs = Some(vec![watch_dir.to_string_lossy().into_owned()]);
        let id = add_test_app(&m.test.state(), params);
        let result = crate::commands::start_app(m.test.state(), m.test.handle(), id.clone())
            .await
            .expect("start_app 不该返回 Err");
        assert_eq!(result.code, 0, "{}", result.msg);
        let first = Tree::of(&m.instance(&id));
        assert!(
            m.test
                .state()
                .file_watchers
                .lock()
                .unwrap()
                .contains_key(&id),
            "应挂上文件监控"
        );

        std::fs::write(watch_dir.join("main.txt"), "changed").unwrap();
        wait_for("文件变更后旧进程树结束", || first.gone());
        wait_for("文件变更后新进程被拉起", || {
            let instance = m.instance(&id);
            instance.running && instance.wrapper_pid.is_some_and(|pid| pid != first.wrapper)
        });
        let second = Tree::of(&m.instance(&id));
        assert!(m.instance(&id).auto_restart_armed);
        wait_for("新进程树在跑", || second.alive());
        assert!(
            m.log(&id).iter().any(|line| line == "文件变更自动重启成功"),
            "{:?}",
            m.log(&id)
        );

        // 手动停掉：文件监控一并摘掉，再改文件也不会把它拉起来
        stop_app(m.test.state(), id.clone(), true).await.unwrap();
        wait_for("关闭后进程树结束", || second.gone());
        assert!(
            !m.test
                .state()
                .file_watchers
                .lock()
                .unwrap()
                .contains_key(&id),
            "关闭后应摘掉文件监控"
        );
        std::fs::write(watch_dir.join("main.txt"), "changed again").unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!m.instance(&id).running, "手动停掉的应用不该被文件变更拉起");
    }

    /// 等到应用换成一棵新的进程树（包装进程不再是 `previous`）且确实在跑，返回新进程树
    fn restarted_after(m: &Monitored, id: &str, previous: u32, what: &str) -> Tree {
        wait_for(what, || {
            let instance = m.instance(id);
            instance.running
                && instance
                    .wrapper_pid
                    .is_some_and(|pid| pid != previous && is_process_alive(pid))
        });
        let tree = Tree::of(&m.instance(id));
        wait_for("新进程树在跑", || tree.alive());
        tree
    }

    /// 文件变更触发的重启不能把文件监控一并摘掉：摘了的话「改动自动重启」每次启动后只生效一次，
    /// 之后开关开着、改文件却再也没有反应
    #[tokio::test]
    async fn every_file_change_restarts_the_app_not_only_the_first_one() {
        let m = Monitored::new("file_change_restarts_repeatedly");
        let watch_dir = m.test.data_dir().join("watched");
        std::fs::create_dir(&watch_dir).unwrap();
        let mut params = command_app("连续重启", PING);
        params.watch_restart = Some(true);
        params.watch_dirs = Some(vec![watch_dir.to_string_lossy().into_owned()]);
        let id = add_test_app(&m.test.state(), params);
        let result = crate::commands::start_app(m.test.state(), m.test.handle(), id.clone())
            .await
            .expect("start_app 不该返回 Err");
        assert_eq!(result.code, 0, "{}", result.msg);
        let first = Tree::of(&m.instance(&id));

        std::fs::write(watch_dir.join("first.txt"), "changed").unwrap();
        let second = restarted_after(&m, &id, first.wrapper, "第一次文件变更后换上新进程");
        wait_for("第一次重启的旧进程树结束", || first.gone());

        std::fs::write(watch_dir.join("second.txt"), "changed again").unwrap();
        let third = restarted_after(&m, &id, second.wrapper, "第二次文件变更后再次换上新进程");
        assert_eq!(
            m.log(&id)
                .iter()
                .filter(|line| *line == "文件变更自动重启成功")
                .count(),
            2,
            "{:?}",
            m.log(&id)
        );

        stop_app(m.test.state(), id.clone(), true).await.unwrap();
        wait_for("关闭后进程树结束", || third.gone());
    }

    /// 应用自己退出之后文件监控还在：这时的文件变更没有可重启的对象，不能把它拉起
    #[tokio::test]
    async fn a_file_change_does_not_revive_an_app_that_exited() {
        let mut m = Monitored::new("a_file_change_does_not_revive");
        let watch_dir = m.test.data_dir().join("watched");
        std::fs::create_dir(&watch_dir).unwrap();
        let mut params = command_app("已退出", PING);
        params.watch_restart = Some(true);
        params.watch_dirs = Some(vec![watch_dir.to_string_lossy().into_owned()]);
        let id = add_test_app(&m.test.state(), params);
        let result = crate::commands::start_app(m.test.state(), m.test.handle(), id.clone())
            .await
            .expect("start_app 不该返回 Err");
        assert_eq!(result.code, 0, "{}", result.msg);

        crash(&m.instance(&id));
        m.tick().await;
        assert!(!m.instance(&id).running);
        assert!(
            m.test
                .state()
                .file_watchers
                .lock()
                .unwrap()
                .contains_key(&id),
            "进程退出不会摘掉文件监控"
        );

        std::fs::write(watch_dir.join("main.txt"), "changed").unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let instance = m.instance(&id);
        assert!(!instance.running, "已经停了的应用没有可重启的对象");
        assert!(
            !m.log(&id).iter().any(|line| line.contains("文件变更")),
            "{:?}",
            m.log(&id)
        );
    }

    /// 管理器重启后恢复上次的会话：进程还在的重新接管（没有进程句柄也照样能停），
    /// 上次随管理器一起结束的静默收尾——那不是「意外退出」，不挂横幅、不自动重启
    #[tokio::test]
    async fn a_restored_session_takes_over_live_apps_and_closes_dead_ones_quietly() {
        // 上一个会话：一个应用在跑，另一个记着在跑但进程早没了
        let previous = TestApp::new("a_restored_session");
        let previous_state = previous.state();
        let live = add_test_app(&previous_state, command_app("还在跑", PING));
        assert!(start_app_process(&previous_state, &live, "").is_none());
        let live_tree = Tree::of(&instance_of(&previous_state, &live));
        let dead = add_test_app(&previous_state, command_app("已不在", PING));
        {
            let mut apps = previous_state.apps.lock().unwrap();
            let instance = apps.get_mut(&dead).unwrap();
            instance.running = true;
            instance.pid = Some(999_999);
            instance.start_time = Some(1);
            instance.wrapper_pid = Some(999_999);
            instance.wrapper_start_time = Some(1);
            instance.auto_restart_armed = true;
            instance.exit_reason = Some(format!("进程异常退出 (退出码: 1){AUTO_RESTART_HINT}"));
        }
        save_apps_to_disk(&previous_state);

        // 新会话：同样的数据目录，空白的内存状态（没有进程句柄、没有监控状态）
        let mut m = Monitored::over(TestApp::with_data_dir(
            previous.data_dir().to_path_buf(),
            |builder| builder,
        ));
        let result = load_apps(m.test.state()).expect("load_apps 不该返回 Err");
        assert_eq!(result.code, 0, "{}", result.msg);

        let instance = m.instance(&live);
        assert!(instance.running, "进程还在，应重新接管");
        assert!(
            instance.auto_restart_armed,
            "接管的进程之后意外退出，同样归自动重启管"
        );
        let instance = m.instance(&dead);
        assert!(!instance.running && instance.pid.is_none());
        assert!(
            !instance.auto_restart_armed,
            "上次会话遗留的未运行应用不能被凭空拉起"
        );
        assert_eq!(
            instance.exit_reason.as_deref(),
            Some("进程异常退出 (退出码: 1)"),
            "去掉「自动重启中」的字样，原因保留"
        );

        // 巡检：接管的进程照常采样，已不在的不会被拉起
        m.tick().await;
        assert!(
            m.instance(&live).process_info.is_some(),
            "没有进程句柄也应能采样"
        );
        m.tick().await;
        assert!(!m.instance(&dead).running);
        assert!(live_tree.alive());

        // 没有进程句柄也要能停掉：按记录的身份结束整棵树
        let result = stop_app(m.test.state(), live.clone(), true)
            .await
            .expect("stop_app 不该返回 Err");
        assert_eq!(result.msg, "已强制关闭");
        wait_for("接管的进程树被结束", || live_tree.gone());
        let instance = m.instance(&live);
        assert!(!instance.running && !instance.auto_restart_armed);
    }
}
