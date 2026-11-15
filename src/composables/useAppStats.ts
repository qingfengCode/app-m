import { computed } from 'vue'
import type { AppInstance } from '../types/app'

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

  const serverUrl = computed(() => {
    const app = getApp()
    if (app.config.app_type === 'StaticServer') {
      const port = app.server_port || app.config.static_server?.port
      return port ? `http://localhost:${port}` : null
    }
    return app.config.url || null
  })

  return { isStaticServer, cpuText, memoryText, runningDuration, serverUrl }
}
