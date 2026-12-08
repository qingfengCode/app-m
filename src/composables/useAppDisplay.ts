import { computed } from 'vue'
import { ElMessage } from 'element-plus'
import { openUrl } from '@tauri-apps/plugin-opener'
import type { AppInstance, HealthInfo } from '../types/app'
import { useAppStats } from './useAppStats'

export type DropPosition = 'before' | 'after'

/**
 * 卡片视图与列表视图共用的展示逻辑与交互：类型文案、状态点、健康提示、
 * 拖拽落点、在浏览器中打开。两个组件此前各写了一份完全相同的实现，
 * 和 useAppStats 一样收口到这里，避免再出现细微分歧。
 *
 * 停止 / 强制关闭只是把事件原样转发给父组件，两行代码留在组件里更直观，没有收进来。
 */
export function useAppDisplay(
  getApp: () => AppInstance,
  getHealth: () => HealthInfo | null | undefined,
  onDragEnter: (id: string, position: DropPosition) => void
) {
  const { isStaticServer, cpuText, memoryText, runningDuration, serverUrl, readyState } =
    useAppStats(getApp)

  const appTypeText = computed(() => (isStaticServer.value ? '静态' : '命令'))

  /** 静态服务器打开文件根目录，命令应用打开工作目录；没配置（或只有空白）时为空串，菜单项随之隐藏 */
  const workDir = computed(() => {
    const app = getApp()
    const dir = isStaticServer.value ? app.config.static_server?.root_dir : app.config.work_dir
    return (dir || '').trim()
  })
  const workDirLabel = computed(() => (isStaticServer.value ? '打开文件目录' : '打开工作目录'))

  const statusDot = computed(() => {
    if (getApp().stopping) return 'closing'
    if (!getApp().running) return 'stopped'
    if (readyState.value === 'timeout') return 'notready'
    if (readyState.value === 'pending') return 'starting'
    return 'running'
  })

  const nameTitle = computed(() => {
    const app = getApp()
    return app.config.description
      ? `${app.config.name} · ${app.config.description}`
      : app.config.name
  })

  // 探测状态只对命令应用有意义：静态服务器不经过监控任务的探测，
  // 存量数据 / 「复制为新增」时切换类型可能带着探测配置，不能给它们挂一个永远"等待首次检查"的图标
  const showHealth = computed(
    () =>
      getApp().config.app_type === 'Command' &&
      getApp().running &&
      getApp().config.health_check !== 'None'
  )

  const healthState = computed(() => {
    const health = getHealth()
    if (!health || health.last_check_at === 0) return 'pending'
    return health.healthy ? 'healthy' : 'unhealthy'
  })

  function formatClock(ts: number) {
    return new Date(ts * 1000).toLocaleTimeString('zh-CN', { hour12: false })
  }

  const healthTitle = computed(() => {
    const health = getHealth()
    if (!health || health.last_check_at === 0) return '等待首次健康检查'
    const parts = [health.healthy ? '健康' : `连续失败 ${health.consecutive_failures} 次`]
    parts.push(`最近检查 ${formatClock(health.last_check_at)}`)
    if (health.restarts_last_hour > 0) {
      parts.push(`近 1 小时重启 ${health.restarts_last_hour} 次`)
    }
    return parts.join(' · ')
  })

  /** 拖拽排序：按鼠标落在行的上半 / 下半决定插到前面还是后面 */
  function handleDragOver(event: DragEvent) {
    const el = event.currentTarget as HTMLElement
    const rect = el.getBoundingClientRect()
    const position: DropPosition = event.clientY < rect.top + rect.height / 2 ? 'before' : 'after'
    onDragEnter(getApp().config.id, position)
  }

  async function openInBrowser() {
    const url = serverUrl.value
    if (!url) return
    try {
      await openUrl(url)
    } catch {
      ElMessage.error('打开浏览器失败')
    }
  }

  return {
    isStaticServer,
    cpuText,
    memoryText,
    runningDuration,
    serverUrl,
    readyState,
    appTypeText,
    workDir,
    workDirLabel,
    statusDot,
    nameTitle,
    showHealth,
    healthState,
    healthTitle,
    handleDragOver,
    openInBrowser
  }
}
