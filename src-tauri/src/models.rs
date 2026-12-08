use crate::job_object::JobObject;
use crate::tools::PortMapping;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::process::Child;
use std::sync::{Arc, Mutex};
use sysinfo::System;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricPoint {
    pub ts: i64,
    pub cpu: f32,
    pub mem: u64,
    /// 进程 I/O 读取速率 (bytes/s)。取自系统的 IO 计数器，含文件、网络与设备 I/O，
    /// 不是纯粹的网络流量；字段名沿用 net_in / net_out，前后端接口保持不变
    pub net_in: f32,
    /// 进程 I/O 写入速率 (bytes/s)，口径同 [`MetricPoint::net_in`]
    pub net_out: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub id: String,
    pub name: String,
    pub app_type: AppType,
    pub command: String,
    pub work_dir: Option<String>,
    pub description: Option<String>,
    pub color: Option<String>,
    pub auto_start: bool,
    pub group: Option<String>,
    pub env_vars: Option<HashMap<String, String>>,
    pub sort_order: i32,
    pub delay_seconds: u32,
    pub static_server: Option<StaticServerConfig>,
    pub url: Option<String>,
    pub watch_restart: bool,
    pub watch_dirs: Option<Vec<String>>,
    pub exit_restart: bool,
    /// 启动就绪探测方式：批量启动时等上一个真正就绪再起下一个，替代盲等 delay_seconds
    #[serde(default)]
    pub ready_check: ReadyCheckKind,
    /// Tcp 填端口号；Http 填完整 URL；Log 填日志关键字
    #[serde(default)]
    pub ready_check_value: Option<String>,
    #[serde(default = "default_ready_timeout")]
    pub ready_timeout_secs: u32,
    /// 运行期健康检查方式（None 表示不检查）
    #[serde(default)]
    pub health_check: ReadyCheckKind,
    #[serde(default)]
    pub health_check_value: Option<String>,
    #[serde(default = "default_health_interval")]
    pub health_interval_secs: u32,
    /// 连续失败多少次判定为不健康并重启
    #[serde(default = "default_health_failures")]
    pub health_failure_threshold: u32,
    /// 健康检查触发的自动重启次数上限（按小时计，0 表示不限制）
    #[serde(default = "default_max_restarts")]
    pub max_health_restarts: u32,
}

fn default_ready_timeout() -> u32 {
    30
}

fn default_health_interval() -> u32 {
    30
}

fn default_health_failures() -> u32 {
    3
}

fn default_max_restarts() -> u32 {
    5
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub enum AppType {
    #[default]
    Command,
    StaticServer,
}

/// 就绪 / 健康探测方式。
/// `None` 表示不探测；`Log` 仅用于启动就绪（运行期健康检查不支持日志关键字）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub enum ReadyCheckKind {
    #[default]
    None,
    Tcp,
    Http,
    Log,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaticServerConfig {
    pub port: u16,
    pub root_dir: String,
    pub spa_mode: bool,
    pub index_file: String,
    pub proxy_rules: Vec<ProxyRule>,
    /// 是否允许同网段机器访问。默认仅监听 127.0.0.1，
    /// 避免把整个项目目录暴露给局域网
    #[serde(default)]
    pub allow_lan: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyRule {
    pub path: String,
    pub target: String,
    pub rewrite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessInfo {
    /// 应用的主进程（cmd 包装进程的最深子进程），用于展示与优雅关闭
    pub pid: u32,
    pub cpu_usage: f32,
    pub memory_bytes: u64,
    pub memory_mb: f64,
    pub status: String,
    /// 整棵子进程树里的进程数量（含主进程）。聚合后的 CPU / 内存覆盖这些进程
    #[serde(default)]
    pub process_count: u32,
}

/// 「运行信息」弹窗里进程树中的一条进程明细
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppProcessEntry {
    pub pid: u32,
    pub name: String,
    pub cpu_usage: f32,
    pub memory_mb: f64,
}

/// 应用进程树的 TCP 连接按状态汇总的一条计数
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionStat {
    pub state: String,
    pub count: u32,
}

/// 应用实时运行信息（get_app_runtime_info 的返回体）：
/// 进程树明细、监听端口与 TCP 连接统计
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppRuntimeInfo {
    pub processes: Vec<AppProcessEntry>,
    pub ports: Vec<PortMapping>,
    pub connections: Vec<ConnectionStat>,
}

/// 批量启动中一个失败条目：哪个应用、为什么失败
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartFailure {
    pub name: String,
    pub reason: String,
}

/// 批量启动（全部启动 / 随管理器启动）的结果汇总
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchStartResult {
    pub started: Vec<String>,
    pub failed: Vec<StartFailure>,
}

/// 批量关闭的结果汇总。终止失败的条目保留运行状态，不算进已关闭
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchStopResult {
    pub stopped: Vec<String>,
    pub failed: Vec<StartFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppInstance {
    pub config: AppConfig,
    pub pid: Option<u32>,
    /// 启动时记录的进程创建时间（Unix 秒）。Windows 会回收 PID，
    /// 只有 `(pid, start_time)` 一起比对才能确认还是同一个进程
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<u64>,
    /// 实际 spawn 出来的包装进程（cmd/shell）PID，是进程树的根，
    /// 存活判定与资源聚合都以它为准
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapper_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapper_start_time: Option<u64>,
    /// 配置了就绪探测时：探测通过前为 false，界面上显示"启动中"
    #[serde(default)]
    pub ready: bool,
    pub running: bool,
    pub process_info: Option<ProcessInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_reason: Option<String>,
    /// 退出自动重启是否生效。只有本程序亲手启动（或重新接管）的进程意外退出才会被拉起；
    /// 手动停止之后、刚添加 / 导入、上次会话遗留的未运行应用都是 false——
    /// 它们不是「意外退出」，否则会在管理器启动时被凭空自动拉起。
    /// 只存在于内存中，不随配置落盘
    #[serde(skip)]
    pub auto_restart_armed: bool,
    /// 正在启动（spawn 及等待子进程树稳定，约 0.3~1.5 秒）。
    /// 期间实例仍留在列表里，用来拒绝重复启动以及并发的编辑 / 删除
    #[serde(skip)]
    pub starting: bool,
    /// 已发送停止信号、等待进程退出；后台刷新检测到进程退出后清除
    #[serde(default)]
    pub stopping: bool,
    /// 发送停止信号的时刻（Unix 秒），用于关闭超时检测
    #[serde(skip)]
    pub stop_requested_at: Option<i64>,
    /// 本次启动时日志缓冲的游标（见 [`LogSink::entries_since`]）。
    /// 日志方式的就绪探测只认它之后的输出：缓冲区里还留着上一轮的日志，
    /// 关键字在其中出现过的话，新进程还没来得及输出就会被判定为就绪。
    /// 只存在于内存中，不随配置落盘
    #[serde(skip)]
    pub log_cursor: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub timestamp: i64,
    pub level: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemInfo {
    pub cpu_usage: f32,
    pub total_memory_gb: f64,
    pub used_memory_gb: f64,
    pub memory_usage_percent: f64,
}

/// 暴露给前端的健康检查快照。运行期状态不持久化，只用于界面展示。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HealthInfo {
    pub healthy: bool,
    pub consecutive_failures: u32,
    /// 最近一次检查时间（Unix 秒），0 表示尚未检查
    pub last_check_at: i64,
    /// 最近 1 小时内由健康检查触发的重启次数
    pub restarts_last_hour: u32,
    pub last_restart_at: Option<i64>,
}

/// 内存中保留的日志条数上限
pub const MAX_LOGS: usize = 2000;
/// 单个应用日志文件达到该大小后轮转一次（保留一个 .1 备份）
const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// 追加写入错误日志。
///
/// release 版是无控制台的 GUI 程序（`windows_subsystem = "windows"`），
/// 诊断信息必须落盘才能排查，禁止用 eprintln!。
pub fn append_error_log(dir: &std::path::Path, msg: &str) {
    let path = dir.join("error.log");
    let line = format!(
        "[{}] {}
",
        now_ts(),
        msg
    );
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = std::io::Write::write_all(&mut f, line.as_bytes());
    }
}

pub fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// 应用日志的内存缓冲 + 文件落盘。
///
/// 内存里保留最近 `MAX_LOGS` 条供界面实时查看；同时追加写入日志文件（超限轮转），
/// 这样程序重启后日志不会像以前那样全部丢失，也方便用编辑器检索历史。
pub struct LogSink {
    pub entries: Vec<LogEntry>,
    /// 累计写入的条数，只增不减。缓冲区超过上限会丢掉最旧的条目，下标会跟着漂移，
    /// 它不会——用作日志游标，见 [`LogSink::entries_since`]
    pub pushed: u64,
    pub file: Option<std::fs::File>,
    pub file_path: Option<std::path::PathBuf>,
    pub file_size: u64,
}

impl LogSink {
    pub fn new(entries: Vec<LogEntry>, file_path: Option<std::path::PathBuf>) -> Self {
        let (file, file_size) = match file_path.as_ref() {
            Some(p) => {
                let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                (open_append(p), size)
            }
            None => (None, 0),
        };
        Self {
            // 回填的历史条目算作已写入的前 N 条，之后的序号接着往后排
            pushed: entries.len() as u64,
            entries,
            file,
            file_path,
            file_size,
        }
    }

    /// 下一条写入的序号。在进程启动的瞬间取一次，之后只认序号不小于它的条目
    pub fn cursor(&self) -> u64 {
        self.pushed
    }

    /// 序号不小于 `cursor` 的条目（序号即该条是累计写入的第几条，从 0 起）。
    /// 游标早于缓冲区现存的最早一条时返回全部
    pub fn entries_since(&self, cursor: u64) -> &[LogEntry] {
        let first = self.pushed.saturating_sub(self.entries.len() as u64);
        let skip = cursor.saturating_sub(first).min(self.entries.len() as u64);
        &self.entries[skip as usize..]
    }

    pub fn push(&mut self, level: &str, content: &str) {
        self.pushed += 1;
        self.entries.push(LogEntry {
            timestamp: now_ts(),
            level: level.to_string(),
            content: content.to_string(),
        });
        if self.entries.len() > MAX_LOGS {
            self.entries.drain(0..self.entries.len() - MAX_LOGS);
        }
        self.write_line(level, content);
    }

    fn write_line(&mut self, level: &str, content: &str) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        // 时间戳放在行首，便于从文件回读
        let line = format!("[{}] [{}] {}\n", now_ts(), level, content);
        if std::io::Write::write_all(file, line.as_bytes()).is_ok() {
            self.file_size += line.len() as u64;
        }
        if self.file_size > MAX_LOG_FILE_BYTES {
            self.rotate();
        }
    }

    fn rotate(&mut self) {
        let Some(path) = self.file_path.clone() else {
            return;
        };
        // Windows 下必须先释放句柄才能改名
        self.file = None;
        let backup = path.with_extension("log.1");
        let _ = std::fs::remove_file(&backup);
        let _ = std::fs::rename(&path, &backup);
        self.file = open_append(&path);
        self.file_size = 0;
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        // 同时清空文件：否则重启时回填历史日志会让"清空"看起来没生效
        let Some(path) = self.file_path.clone() else {
            return;
        };
        // 平时持有的句柄是 append 模式打开的，只有 FILE_APPEND_DATA 权限：在它上面 set_len(0)
        // 会被系统拒绝（拒绝访问），文件原样不动。必须先关掉句柄，再用 truncate 重新打开
        self.file = None;
        let truncated = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .is_ok();
        // 截断失败（例如被别的程序占着）时退回追加模式，后续日志至少还能落盘
        self.file = open_append(&path);
        self.file_size = if truncated {
            0
        } else {
            self.file
                .as_ref()
                .and_then(|f| f.metadata().ok())
                .map(|m| m.len())
                .unwrap_or(0)
        };
    }
}

fn open_append(path: &std::path::Path) -> Option<std::fs::File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// 从日志文件尾部回读最近 `max` 条，用于程序重启后恢复历史日志。
/// 只读取末尾一段，避免大日志文件在启动时被整份读入。
pub fn read_tail_entries(path: &std::path::Path, max: usize) -> Vec<LogEntry> {
    use std::io::{Read, Seek, SeekFrom};

    /// 回读窗口：足够覆盖内存里保留的条数
    const TAIL_BYTES: u64 = 256 * 1024;

    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(TAIL_BYTES);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    // 起点可能落在多字节字符中间，用 lossy 转换；截断的首行会因格式不符被跳过
    let content = String::from_utf8_lossy(&bytes);
    let mut entries: Vec<LogEntry> = content.lines().filter_map(parse_log_line).collect();
    if entries.len() > max {
        entries.drain(0..entries.len() - max);
    }
    entries
}

fn parse_log_line(line: &str) -> Option<LogEntry> {
    let rest = line.strip_prefix('[')?;
    let (ts, rest) = rest.split_once("] [")?;
    let (level, content) = rest.split_once("] ")?;
    Some(LogEntry {
        timestamp: ts.parse().ok()?,
        level: level.to_string(),
        content: content.to_string(),
    })
}

/// 运行期健康检查状态（不持久化）
#[derive(Debug, Clone, Default)]
pub struct HealthState {
    /// 就绪探测超时是否已提示过（只提示一次）
    pub ready_timeout_reported: bool,
    pub consecutive_failures: u32,
    pub last_check_at: i64,
    pub healthy: bool,
    /// 健康检查触发过的重启时刻（Unix 秒），用于退避与每小时上限。
    /// 重启应用时必须保留，否则次数永远累计不到上限
    pub restart_times: Vec<i64>,
    /// 「重启次数已达上限」是否已提示过（每次进入该状态只提示一次）
    pub limit_reported: bool,
}

/// 退出原因后缀：标记该应用正在被退出自动重启拉起。
/// 重启被暂停时要把它去掉，否则卡片横幅会一直显示「自动重启中」
pub const AUTO_RESTART_HINT: &str = " (自动重启中...)";

pub struct AppState {
    pub apps: Mutex<HashMap<String, AppInstance>>,
    pub system: Mutex<System>,
    pub app_data_dir: Mutex<String>,
    pub logs_dir: std::path::PathBuf,
    pub next_sort_order: Mutex<i32>,
    pub running_servers: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    pub children: Mutex<HashMap<String, Child>>,
    pub log_buffers: Mutex<HashMap<String, Arc<Mutex<LogSink>>>>,
    pub monitoring_enabled: Mutex<bool>,
    /// 「随管理器启动」是否已经跑过。它由前端页面挂载时触发，而主窗口可能被重建
    /// （WebView2 进程死亡后的自愈、页面重载），页面重新挂载会再触发一次
    pub auto_start_done: Mutex<bool>,
    pub metrics: Mutex<HashMap<String, Vec<MetricPoint>>>,
    /// 每个应用上一次采集的 (时间戳, 读字节数, 写字节数)，用于计算网络速率
    pub net_io_prev: Mutex<HashMap<String, (i64, u64, u64)>>,
    pub file_watchers: Mutex<HashMap<String, notify::RecommendedWatcher>>,
    /// 由后台任务维护的系统全局 CPU / 内存，前端只读取，避免同步命令阻塞主线程
    pub system_info: Mutex<SystemInfo>,
    pub health: Mutex<HashMap<String, HealthState>>,
    /// 退出自动重启的时间戳记录（Unix 秒），用于退避与每小时上限
    pub exit_restarts: Mutex<HashMap<String, Vec<i64>>>,
    pub job_object: JobObject,
}

impl AppState {
    pub fn new(data_dir: String) -> Self {
        let job_object = JobObject::new();
        let logs_dir = std::path::Path::new(&data_dir).join("logs");
        std::fs::create_dir_all(&logs_dir).ok();
        if !job_object.is_available() {
            append_error_log(
                std::path::Path::new(&data_dir),
                "创建 Job Object 失败：本程序异常退出时，由它启动的子进程可能残留在后台",
            );
        }
        Self {
            apps: Mutex::new(HashMap::new()),
            system: Mutex::new(System::new()),
            app_data_dir: Mutex::new(data_dir),
            logs_dir,
            next_sort_order: Mutex::new(0),
            running_servers: Mutex::new(HashMap::new()),
            children: Mutex::new(HashMap::new()),
            log_buffers: Mutex::new(HashMap::new()),
            monitoring_enabled: Mutex::new(true),
            auto_start_done: Mutex::new(false),
            metrics: Mutex::new(HashMap::new()),
            net_io_prev: Mutex::new(HashMap::new()),
            file_watchers: Mutex::new(HashMap::new()),
            system_info: Mutex::new(SystemInfo::default()),
            health: Mutex::new(HashMap::new()),
            exit_restarts: Mutex::new(HashMap::new()),
            job_object,
        }
    }

    /// 应用日志文件路径：用名称（已做文件名字符化）加 ID 前缀保证唯一，
    /// 便于在日志目录里直接认出是哪个应用
    pub fn log_file_path(&self, config: &AppConfig) -> std::path::PathBuf {
        let safe_name: String = config
            .name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .take(40)
            .collect();
        let short_id: String = config.id.chars().take(8).collect();
        self.logs_dir
            .join(format!("{}-{}.log", safe_name, short_id))
    }

    pub fn alloc_sort_order(&self) -> i32 {
        let mut next = self.next_sort_order.lock().unwrap();
        let val = *next;
        *next += 1;
        val
    }

    pub fn init_sort_order(&self, max_order: i32) {
        let mut next = self.next_sort_order.lock().unwrap();
        *next = max_order + 1;
    }

    pub fn cleanup(&self) {
        let ids: Vec<String> = {
            let apps = self.apps.lock().unwrap();
            apps.iter()
                .filter(|(_, i)| i.running)
                .map(|(id, _)| id.clone())
                .collect()
        };

        for id in &ids {
            if let Some(child) = self.children.lock().unwrap().get_mut(id) {
                let pid = child.id();
                let _ = child.kill();
                crate::commands::kill_tree(pid);
            }
        }
        self.children.lock().unwrap().clear();

        let server_handles: Vec<tokio::task::AbortHandle> = {
            let mut servers = self.running_servers.lock().unwrap();
            servers.drain().map(|(_, v)| v).collect()
        };
        for handle in server_handles {
            handle.abort();
        }
        self.file_watchers.lock().unwrap().clear();
    }

    /// 数据目录（错误日志等内部文件所在处）
    pub fn data_dir(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(self.app_data_dir.lock().unwrap().clone())
    }

    /// 清掉运行期探测状态与退出自动重启的额度。用户发起的启动 / 重启与删除应用时调用：
    /// 提示里承诺过「手动启动可恢复」，上一轮崩溃把额度耗尽后，手动拉起的进程再挂必须还能被自动重启
    pub fn reset_health(&self, id: &str) {
        self.health.lock().unwrap().remove(id);
        self.exit_restarts.lock().unwrap().remove(id);
    }
}

#[derive(Debug, Deserialize)]
pub struct AddAppParams {
    pub name: String,
    pub app_type: Option<AppType>,
    pub command: String,
    pub work_dir: Option<String>,
    pub description: Option<String>,
    pub color: Option<String>,
    pub auto_start: Option<bool>,
    pub group: Option<String>,
    pub env_vars: Option<HashMap<String, String>>,
    pub delay_seconds: Option<u32>,
    pub static_server: Option<StaticServerConfig>,
    pub url: Option<String>,
    pub watch_restart: Option<bool>,
    pub watch_dirs: Option<Vec<String>>,
    pub exit_restart: Option<bool>,
    pub ready_check: Option<ReadyCheckKind>,
    pub ready_check_value: Option<String>,
    pub ready_timeout_secs: Option<u32>,
    pub health_check: Option<ReadyCheckKind>,
    pub health_check_value: Option<String>,
    pub health_interval_secs: Option<u32>,
    pub health_failure_threshold: Option<u32>,
    pub max_health_restarts: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateAppParams {
    pub id: String,
    pub name: String,
    pub app_type: Option<AppType>,
    pub command: String,
    pub work_dir: Option<String>,
    pub description: Option<String>,
    pub color: Option<String>,
    pub auto_start: Option<bool>,
    pub group: Option<String>,
    pub env_vars: Option<HashMap<String, String>>,
    pub delay_seconds: Option<u32>,
    pub static_server: Option<StaticServerConfig>,
    pub url: Option<String>,
    pub watch_restart: Option<bool>,
    pub watch_dirs: Option<Vec<String>>,
    pub exit_restart: Option<bool>,
    pub ready_check: Option<ReadyCheckKind>,
    pub ready_check_value: Option<String>,
    pub ready_timeout_secs: Option<u32>,
    pub health_check: Option<ReadyCheckKind>,
    pub health_check_value: Option<String>,
    pub health_interval_secs: Option<u32>,
    pub health_failure_threshold: Option<u32>,
    pub max_health_restarts: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateSortOrderParams {
    pub orders: Vec<(String, i32)>,
}

#[derive(Debug, Serialize)]
pub struct CommandResult<T: Serialize> {
    pub code: i32,
    pub data: Option<T>,
    pub msg: String,
}

impl<T: Serialize> CommandResult<T> {
    pub fn success(data: T) -> Self {
        Self {
            code: 0,
            data: Some(data),
            msg: "success".to_string(),
        }
    }

    pub fn error(msg: impl Into<String>) -> CommandResult<T> {
        CommandResult::<T> {
            code: -1,
            data: None,
            msg: msg.into(),
        }
    }
}

pub fn create_app_config(params: AddAppParams, sort_order: i32) -> AppConfig {
    AppConfig {
        id: Uuid::new_v4().to_string(),
        name: params.name,
        app_type: params.app_type.unwrap_or(AppType::Command),
        command: params.command,
        work_dir: params.work_dir,
        description: params.description,
        color: params.color,
        auto_start: params.auto_start.unwrap_or(false),
        group: params.group,
        env_vars: params.env_vars,
        sort_order,
        delay_seconds: params.delay_seconds.unwrap_or(0),
        static_server: params.static_server,
        url: params.url,
        watch_restart: params.watch_restart.unwrap_or(false),
        watch_dirs: params.watch_dirs,
        exit_restart: params.exit_restart.unwrap_or(false),
        ready_check: params.ready_check.unwrap_or_default(),
        ready_check_value: params.ready_check_value,
        ready_timeout_secs: params
            .ready_timeout_secs
            .unwrap_or_else(default_ready_timeout),
        health_check: params.health_check.unwrap_or_default(),
        health_check_value: params.health_check_value,
        health_interval_secs: params
            .health_interval_secs
            .unwrap_or_else(default_health_interval),
        health_failure_threshold: params
            .health_failure_threshold
            .unwrap_or_else(default_health_failures),
        max_health_restarts: params
            .max_health_restarts
            .unwrap_or_else(default_max_restarts),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PersistData {
    pub apps: Vec<AppInstance>,
}

/// 端到端测试共用的隔离环境。
///
/// 用 Tauri 的模拟运行时搭一个真实的 App，配上指向临时目录的 AppState：监控循环与各个命令
/// 都能带着真实进程跑一遍，又不创建窗口、不发系统通知、不碰用户真实的配置目录
#[cfg(all(test, target_os = "windows"))]
pub(crate) mod test_support {
    use super::*;
    use std::time::{Duration, Instant};
    use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
    use tauri::{Manager, State};

    // 把 tauri-build 生成的应用清单（声明依赖 Common Controls v6）链接进测试程序。
    //
    // tauri-build 只把这份资源链接给可执行目标。链接了 Tauri 的测试程序同样会导入只在
    // Common Controls v6 里才有的入口点（如 TaskDialogIndirect），没有清单就以
    // STATUS_ENTRYPOINT_NOT_FOUND 启动失败。cargo 没有"只给库自带的单元测试程序加链接参数"
    // 的指令，只能在测试构建里用链接声明带上它（build.rs 负责把输出目录加进库搜索路径）。
    //
    // 那份资源是 rc.exe 编出的 `.res`（只是起了个 `.lib` 的名字），里面没有符号，而 rustc
    // 只保留"被用到"的 extern 块上的链接声明。所以声明一个本模块自己定义的符号来顶替：
    // 链接器在同一个程序里就找得到它，资源则随这个库一起被带进来
    #[cfg(target_env = "msvc")]
    #[link(name = "resource", kind = "static")]
    extern "C" {
        fn app_m_test_manifest_anchor();
    }

    mod anchor {
        #[cfg(target_env = "msvc")]
        #[no_mangle]
        extern "C" fn app_m_test_manifest_anchor() {}
    }

    pub fn link_app_manifest() {
        #[cfg(target_env = "msvc")]
        // SAFETY: 调用的是上面定义的空函数
        unsafe {
            app_m_test_manifest_anchor();
        }
    }

    pub struct TestApp {
        /// 用 Option 包一层：清理临时目录之前必须先销毁 App（日志文件句柄、Job 都挂在它上面）
        app: Option<tauri::App<MockRuntime>>,
        data_dir: std::path::PathBuf,
        /// 临时目录是否由这个实例负责清理（接管现成目录的不清理）
        owns_data_dir: bool,
    }

    impl TestApp {
        /// `tag` 用来区分各测试的临时目录，传测试名即可
        pub fn new(tag: &str) -> Self {
            Self::build(tag, |builder| builder)
        }

        /// 新建一个临时的数据目录。`configure` 在构建前再配置一次 Builder，
        /// 比如挂上与正式运行时相同的命令分发
        pub fn build(
            tag: &str,
            configure: impl FnOnce(tauri::Builder<MockRuntime>) -> tauri::Builder<MockRuntime>,
        ) -> Self {
            let data_dir =
                std::env::temp_dir().join(format!("app-m-test-{}-{tag}", std::process::id()));
            // 上一次测试进程异常退出时可能留下同名目录
            let _ = std::fs::remove_dir_all(&data_dir);
            std::fs::create_dir_all(&data_dir).expect("应能创建临时数据目录");
            let mut app = Self::with_data_dir(data_dir, configure);
            app.owns_data_dir = true;
            app
        }

        /// 接管一个现成的数据目录（比如上一个会话留下的），测试结束时不动它。
        /// `configure` 在构建前再配置一次 Builder，比如挂上与正式运行时相同的命令分发
        pub fn with_data_dir(
            data_dir: std::path::PathBuf,
            configure: impl FnOnce(tauri::Builder<MockRuntime>) -> tauri::Builder<MockRuntime>,
        ) -> Self {
            link_app_manifest();
            let builder = configure(
                mock_builder().manage(AppState::new(data_dir.to_string_lossy().into_owned())),
            );
            let app = builder
                .build(mock_context(noop_assets()))
                .expect("应能搭出测试用的 App");
            Self {
                app: Some(app),
                data_dir,
                owns_data_dir: false,
            }
        }

        pub fn app(&self) -> &tauri::App<MockRuntime> {
            self.app.as_ref().expect("App 已销毁")
        }

        pub fn handle(&self) -> tauri::AppHandle<MockRuntime> {
            self.app().handle().clone()
        }

        pub fn state(&self) -> State<'_, AppState> {
            self.app().state::<AppState>()
        }

        /// 临时数据目录：apps.json、应用日志都落在这里
        pub fn data_dir(&self) -> &std::path::Path {
            &self.data_dir
        }
    }

    impl Drop for TestApp {
        fn drop(&mut self) {
            // 先销毁 App：AppState 随之释放，Job 句柄关闭，它启动的进程全部结束
            drop(self.app.take());
            std::thread::sleep(Duration::from_millis(100));
            if self.owns_data_dir {
                let _ = std::fs::remove_dir_all(&self.data_dir);
            }
        }
    }

    /// 一个命令应用的最小配置，各测试按需改字段
    pub fn command_app(name: &str, command: &str) -> AddAppParams {
        AddAppParams {
            name: name.to_string(),
            app_type: Some(AppType::Command),
            command: command.to_string(),
            work_dir: None,
            description: None,
            color: None,
            auto_start: None,
            group: None,
            env_vars: None,
            delay_seconds: None,
            static_server: None,
            url: None,
            watch_restart: None,
            watch_dirs: None,
            exit_restart: None,
            ready_check: None,
            ready_check_value: None,
            ready_timeout_secs: None,
            health_check: None,
            health_check_value: None,
            health_interval_secs: None,
            health_failure_threshold: None,
            max_health_restarts: None,
        }
    }

    /// 添加应用，返回它的 id
    pub fn add_test_app(state: &State<'_, AppState>, params: AddAppParams) -> String {
        let name = params.name.clone();
        match crate::commands::add_app(state.clone(), params) {
            Ok(result) => match result.data {
                Some(config) => config.id,
                None => panic!("添加应用 {name} 失败: {}", result.msg),
            },
            Err(e) => panic!("添加应用 {name} 失败: {e}"),
        }
    }

    /// 实例当前状态的快照
    pub fn instance_of(state: &State<'_, AppState>, id: &str) -> AppInstance {
        state
            .apps
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .expect("应用应存在")
    }

    /// 应用日志的全部内容（逐行）
    pub fn log_lines(state: &State<'_, AppState>, id: &str) -> Vec<String> {
        let sink = state.log_buffers.lock().unwrap().get(id).cloned();
        let Some(sink) = sink else {
            return Vec::new();
        };
        let lines = sink
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|e| e.content.clone())
            .collect();
        lines
    }

    /// 等到条件成立；超时就把上下文写进 panic 信息。
    /// 进程的启动、退出、被 taskkill 之后从进程表消失都要时间，断言前统一用它等
    pub fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "等待超时：{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod log_sink_tests {
    use super::{read_tail_entries, LogEntry, LogSink, MAX_LOGS};

    fn temp_path(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("app-m-test-{}-{}.log", tag, std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    /// 日志写入文件后必须能原样回读，这是"重启后仍能看到历史日志"的基础
    #[test]
    fn entries_survive_round_trip() {
        let path = temp_path("roundtrip");
        let mut sink = LogSink::new(Vec::new(), Some(path.clone()));
        sink.push("info", "服务器已启动");
        sink.push("error", "端口被占用");
        drop(sink);

        let restored = read_tail_entries(&path, MAX_LOGS);
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0].level, "info");
        assert_eq!(restored[0].content, "服务器已启动");
        assert_eq!(restored[1].level, "error");
        assert_eq!(restored[1].content, "端口被占用");
        assert!(restored[0].timestamp > 0);
        let _ = std::fs::remove_file(&path);
    }

    /// 内存缓冲仍然维持上限，文件不受影响
    #[test]
    fn memory_buffer_is_capped_but_file_is_not() {
        let path = temp_path("cap");
        let mut sink = LogSink::new(Vec::new(), Some(path.clone()));
        for i in 0..(MAX_LOGS + 50) {
            sink.push("info", &format!("第 {} 行", i));
        }
        assert_eq!(sink.entries.len(), MAX_LOGS);
        // 内存里丢掉最旧的，但文件里全部保留
        assert_eq!(sink.entries[0].content, format!("第 {} 行", 50));
        drop(sink);
        let restored = read_tail_entries(&path, MAX_LOGS + 100);
        assert_eq!(restored.len(), MAX_LOGS + 50);
        let _ = std::fs::remove_file(&path);
    }

    /// 损坏或非本格式的行应被跳过，而不是让整次回读失败
    #[test]
    fn malformed_lines_are_skipped() {
        let path = temp_path("malformed");
        std::fs::write(
            &path,
            "这是一行手工追加的内容\n[123] [info] 合法行\n[abc] [info] 时间戳非法\n",
        )
        .unwrap();
        let restored = read_tail_entries(&path, MAX_LOGS);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].content, "合法行");
        let _ = std::fs::remove_file(&path);
    }

    /// 清空要连文件一起清：只清内存的话，下次启动回填的历史日志会让"清空"看起来没生效；
    /// 清空之后也要能接着写
    #[test]
    fn clear_empties_the_file_and_keeps_it_writable() {
        let path = temp_path("clear");
        let mut sink = LogSink::new(Vec::new(), Some(path.clone()));
        sink.push("info", "清空之前");
        sink.push("error", "清空之前的错误");

        sink.clear();

        assert!(sink.entries.is_empty());
        assert_eq!(sink.file_size, 0);
        assert_eq!(
            std::fs::metadata(&path).expect("日志文件应仍存在").len(),
            0,
            "日志文件也应被清空"
        );
        sink.push("info", "清空之后");
        drop(sink);

        let restored = read_tail_entries(&path, MAX_LOGS);
        assert_eq!(restored.len(), 1, "重启后回填的只剩清空之后写的");
        assert_eq!(restored[0].content, "清空之后");
        let _ = std::fs::remove_file(&path);
    }

    /// 游标只前进不回退：缓冲区丢掉最旧的条目之后，游标之前的条目也不会重新出现在窗口里
    #[test]
    fn entries_since_keeps_older_entries_out_of_the_window() {
        let mut sink = LogSink::new(Vec::new(), None);
        for i in 0..(MAX_LOGS + 50) {
            sink.push("info", &format!("第 {} 行", i));
        }
        assert_eq!(sink.entries[0].content, format!("第 {} 行", 50));
        // 游标落在早已被丢弃的条目上：返回全部现存条目
        assert_eq!(sink.entries_since(0).len(), MAX_LOGS);

        sink.push("info", "上一轮的最后一行");
        let cursor = sink.cursor();
        sink.push("info", "上一轮的关键字");
        // 新一轮启动时取的游标
        let after_restart = sink.cursor();
        sink.push("info", "新一轮的第一行");

        // 上一轮的关键字还在缓冲区里，但重启之后取的窗口看不见它
        let window = sink.entries_since(after_restart);
        assert_eq!(window.len(), 1);
        assert_eq!(window[0].content, "新一轮的第一行");
        // 从更早的游标起看，上一轮的输出才在窗口里
        let window = sink.entries_since(cursor);
        assert_eq!(window.len(), 2);
        assert_eq!(window[0].content, "上一轮的关键字");
    }

    /// 回填的历史条目也占序号：游标从「已写入的条数」接着排，历史条目不会被算进之后的窗口
    #[test]
    fn restored_entries_are_numbered_before_new_ones() {
        let entries = vec![
            LogEntry {
                timestamp: 1,
                level: "info".to_string(),
                content: "上一轮遗留".to_string(),
            };
            3
        ];
        let mut sink = LogSink::new(entries, None);
        let cursor = sink.cursor();
        assert_eq!(cursor, 3);
        assert_eq!(sink.entries_since(cursor).len(), 0);
        sink.push("info", "本次启动");
        assert_eq!(sink.entries_since(cursor).len(), 1);
    }
}
