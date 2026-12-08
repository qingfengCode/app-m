export type AppType = 'Command' | 'StaticServer'

/** 就绪 / 健康探测方式。None 不探测；Log 仅用于启动就绪（关键字匹配） */
export type ReadyCheckKind = 'None' | 'Tcp' | 'Http' | 'Log'

export interface ProxyRule {
  path: string
  target: string
  rewrite: boolean
}

export interface StaticServerConfig {
  port: number
  root_dir: string
  spa_mode: boolean
  index_file: string
  proxy_rules: ProxyRule[]
  /** 是否允许同网段访问；默认仅监听 127.0.0.1 */
  allow_lan: boolean
}

export interface AppConfig {
  id: string
  name: string
  app_type: AppType
  command: string
  work_dir: string | null
  description: string | null
  color: string | null
  auto_start: boolean
  group: string | null
  env_vars: Record<string, string> | null
  sort_order: number
  delay_seconds: number
  static_server: StaticServerConfig | null
  url: string | null
  watch_restart: boolean
  watch_dirs: string[] | null
  exit_restart: boolean
  /** 启动就绪探测：批量启动时等上一个真正就绪再起下一个 */
  ready_check: ReadyCheckKind
  ready_check_value: string | null
  ready_timeout_secs: number
  /** 运行期健康检查：连续失败达到阈值后自动重启 */
  health_check: ReadyCheckKind
  health_check_value: string | null
  health_interval_secs: number
  health_failure_threshold: number
  /** 健康检查触发的自动重启上限（每小时，0 表示不限制） */
  max_health_restarts: number
}

export interface ProcessInfo {
  pid: number
  cpu_usage: number
  memory_bytes: number
  memory_mb: number
  status: string
  /** 整棵进程树的进程数量（CPU / 内存为该树内进程的合计值） */
  process_count: number
}

export interface LogEntry {
  timestamp: number
  level: string
  content: string
}

export interface AppInstance {
  config: AppConfig
  pid: number | null
  running: boolean
  /** 配置了就绪探测时：探测通过前为 false，界面显示"启动中" */
  ready: boolean
  process_info: ProcessInfo | null
  started_at: number | null
  server_port: number | null
  exit_reason: string | null
  /** 已发送停止信号、等待进程退出 */
  stopping: boolean
}

export interface CommandResult<T> {
  code: number
  data: T | null
  msg: string
}

/** 批量操作（启动 / 关闭）中一个失败条目：哪个应用、为什么失败 */
export interface StartFailure {
  name: string
  reason: string
}

/** 批量启动（全部启动 / 随管理器启动）的结果汇总 */
export interface BatchStartResult {
  started: string[]
  failed: StartFailure[]
}

/** 批量关闭的结果汇总：终止失败的应用保留运行状态，不算进已关闭 */
export interface BatchStopResult {
  stopped: string[]
  failed: StartFailure[]
}

export interface AddAppParams {
  name: string
  app_type?: AppType | null
  command: string
  work_dir?: string | null
  description?: string | null
  color?: string | null
  auto_start?: boolean | null
  group?: string | null
  env_vars?: Record<string, string> | null
  delay_seconds?: number | null
  static_server?: StaticServerConfig | null
  url?: string | null
  watch_restart?: boolean | null
  watch_dirs?: string[] | null
  exit_restart?: boolean | null
  ready_check?: ReadyCheckKind | null
  ready_check_value?: string | null
  ready_timeout_secs?: number | null
  health_check?: ReadyCheckKind | null
  health_check_value?: string | null
  health_interval_secs?: number | null
  health_failure_threshold?: number | null
  max_health_restarts?: number | null
}

export interface UpdateAppParams {
  id: string
  name: string
  app_type?: AppType | null
  command: string
  work_dir?: string | null
  description?: string | null
  color?: string | null
  auto_start?: boolean | null
  group?: string | null
  env_vars?: Record<string, string> | null
  delay_seconds?: number | null
  static_server?: StaticServerConfig | null
  url?: string | null
  watch_restart?: boolean | null
  watch_dirs?: string[] | null
  exit_restart?: boolean | null
  ready_check?: ReadyCheckKind | null
  ready_check_value?: string | null
  ready_timeout_secs?: number | null
  health_check?: ReadyCheckKind | null
  health_check_value?: string | null
  health_interval_secs?: number | null
  health_failure_threshold?: number | null
  max_health_restarts?: number | null
}

export interface SystemInfo {
  cpu_usage: number
  total_memory_gb: number
  used_memory_gb: number
  memory_usage_percent: number
}

/** 后台健康检查快照，仅运行期存在 */
export interface HealthInfo {
  healthy: boolean
  consecutive_failures: number
  /** Unix 秒；0 表示尚未执行第一次检查 */
  last_check_at: number
  restarts_last_hour: number
  last_restart_at: number | null
}

export interface ProcessItem {
  pid: number
  name: string
  cpu_usage: number
  memory_bytes: number
  memory_mb: number
}

export interface PortMapping {
  protocol: string
  local_addr: string
  port: number
  pid: number
  process_name: string
  state: string
}

/** 「运行信息」弹窗里进程树中的一条进程明细 */
export interface AppProcessEntry {
  pid: number
  name: string
  cpu_usage: number
  memory_mb: number
}

/** 应用进程树的 TCP 连接按状态汇总的一条计数 */
export interface ConnectionStat {
  state: string
  count: number
}

/** 应用实时运行信息（get_app_runtime_info 返回体） */
export interface AppRuntimeInfo {
  processes: AppProcessEntry[]
  ports: PortMapping[]
  connections: ConnectionStat[]
}

export interface MetricPoint {
  ts: number
  cpu: number
  mem: number
  net_in: number
  net_out: number
}

export interface HostsEntry {
  ip: string
  host: string
  enabled: boolean
  original_line: string
  line_number: number
}
