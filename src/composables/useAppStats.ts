import { computed } from 'vue'
import type { AppInstance } from '../types/app'

/** 就绪状态：none 未配置探测；pending 等待探测；ready 已就绪；timeout 超过等待时间仍未通过 */
export type ReadyState = 'none' | 'pending' | 'ready' | 'timeout'

/** 运行时长格式化（纯函数，便于单测与复用） */
export function formatDuration(startedAt: number | null | undefined, nowSecs = Math.floor(Date.now() / 1000)): string {
  if (!startedAt) return '-'
  const diff = nowSecs - startedAt
  if (diff < 0) return '-'
  const hours = Math.floor(diff / 3600)
  const minutes = Math.floor((diff % 3600) / 60)
  const seconds = diff % 60
  if (hours > 0) return `${hours}h${minutes}m`
  if (minutes > 0) return `${minutes}m${seconds}s`
  return `${seconds}s`
}

/** 指标统一保留一位小数，避免轮询时位数和宽度跳动 */
export function formatCpuPercent(value: number): string {
  return `${value.toFixed(1)}%`
}

/** 进程内存按量级切换单位，避免长小数堆在卡片里 */
export function formatMemoryMb(value: number): string {
  if (value >= 1024) return `${(value / 1024).toFixed(1)} GB`
  return `${Math.round(value)} MB`
}

/**
 * 卡片视图与列表视图共用的展示字段。
 * 这两处此前各写了一份完全相同的实现，已经出现过细微分歧，统一到这里。
 */
export function useAppStats(getApp: () => AppInstance) {
  const isStaticServer = computed(() => getApp().config.app_type === 'StaticServer')

  const cpuText = computed(() => {
    const info = getApp().process_info
    return info ? formatCpuPercent(info.cpu_usage) : '-'
  })

  const memoryText = computed(() => {
    const info = getApp().process_info
    return info ? formatMemoryMb(info.memory_mb) : '-'
  })

  const runningDuration = computed(() => formatDuration(getApp().started_at))

  // 与后端 ready_wait_timed_out 同口径：超过配置等待时间仍未通过就切换为「未就绪」，
  // 否则探测配置写错的应用会永远显示「启动中」，与进程实际在跑的状态矛盾
  const readyState = computed<ReadyState>(() => {
    const app = getApp()
    if (app.config.ready_check === 'None') return 'none'
    if (app.ready) return 'ready'
    if (
      app.started_at &&
      Math.floor(Date.now() / 1000) - app.started_at > app.config.ready_timeout_secs
    ) {
      return 'timeout'
    }
    return 'pending'
  })

  const serverUrl = computed(() => {
    const app = getApp()
    if (app.config.app_type === 'StaticServer') {
      const port = app.server_port || app.config.static_server?.port
      return port ? `http://localhost:${port}` : null
    }
    return app.config.url || null
  })

  return { isStaticServer, cpuText, memoryText, runningDuration, serverUrl, readyState }
}
