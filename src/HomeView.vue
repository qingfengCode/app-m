<script setup lang="ts">
import { ref, computed, watch, onMounted, onUnmounted } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { ElMessage, ElMessageBox, ElNotification } from 'element-plus'
import { Refresh, Plus, VideoPlay, SwitchButton, Search, Download, Upload, Sunny, Moon, Monitor, Grid, List, SetUp, Cpu, Odometer, Box, Operation } from '@element-plus/icons-vue'
import AppCard from './components/AppCard.vue'
import AppListItem from './components/AppListItem.vue'
import AppFormDialog from './components/AppFormDialog.vue'
import ToolKit from './components/ToolKit.vue'
import type { AppInstance, AppType, BatchStartResult, BatchStopResult, CommandResult, HealthInfo, StartFailure, SystemInfo } from './types/app'

const appVersion = __APP_VERSION__

const apps = ref<AppInstance[]>([])
const initializing = ref(true)
const manualLoading = ref(false)
const dialogVisible = ref(false)
const editingApp = ref<AppInstance | null>(null)
const copySource = ref<AppInstance | null>(null)
const toolKitVisible = ref(false)
const searchText = ref('')
const statusFilter = ref<'all' | 'running' | 'stopped'>('all')
const groupFilter = ref('all')
const typeFilter = ref<'all' | AppType>('all')
const groups = ref<string[]>([])
const systemInfo = ref<SystemInfo | null>(null)
const healthStates = ref<Record<string, HealthInfo>>({})
type PendingAction = 'start' | 'stop' | 'restart'
const pendingActions = ref<Record<string, PendingAction>>({})
const batchLoading = ref<'start' | 'stop' | null>(null)
const isDark = ref(document.documentElement.classList.contains('dark'))
const lastRefreshTime = ref('')
const viewMode = ref<'grid' | 'list'>('list')
const searchRef = ref<{ focus: () => void } | null>(null)
let refreshTimer: ReturnType<typeof setTimeout> | null = null
let disposed = false

// ---- 自定义窗口控制（去掉系统标题栏后由页面 header 接管）----
const appWindow = getCurrentWindow()
const isMaximized = ref(false)
let unlistenResize: (() => void) | null = null

function minimizeWindow() {
  appWindow.minimize().catch(console.error)
}

function toggleMaximize() {
  appWindow.toggleMaximize().catch(console.error)
}

function closeWindow() {
  appWindow.close().catch(console.error)
}

function toggleView() {
  viewMode.value = viewMode.value === 'list' ? 'grid' : 'list'
  localStorage.setItem('app-manager-view', viewMode.value)
}

const filteredApps = computed(() => {
  let list = apps.value
  if (searchText.value) {
    const keyword = searchText.value.toLowerCase()
    list = list.filter(
      (a) =>
        a.config.name.toLowerCase().includes(keyword) ||
        a.config.command.toLowerCase().includes(keyword) ||
        (a.config.group && a.config.group.toLowerCase().includes(keyword)) ||
        (a.config.description && a.config.description.toLowerCase().includes(keyword)) ||
        // 静态服务器 command 恒为空，补齐端口与根目录的匹配
        (a.config.static_server &&
          (String(a.config.static_server.port).includes(keyword) ||
            a.config.static_server.root_dir.toLowerCase().includes(keyword)))
    )
  }
  if (statusFilter.value === 'running') {
    list = list.filter((a) => a.running)
  } else if (statusFilter.value === 'stopped') {
    list = list.filter((a) => !a.running)
  }
  if (groupFilter.value !== 'all' && groupFilter.value !== '') {
    list = list.filter((a) => a.config.group === groupFilter.value)
  }
  if (typeFilter.value !== 'all') {
    list = list.filter((a) => a.config.app_type === typeFilter.value)
  }
  return list
})

const runningCount = computed(() => apps.value.filter((a) => a.running).length)
const stoppedCount = computed(() => apps.value.filter((a) => !a.running).length)

const statusOptions = computed(() => [
  { value: 'all' as const, label: '全部', count: apps.value.length },
  { value: 'running' as const, label: '运行中', count: runningCount.value },
  { value: 'stopped' as const, label: '已停止', count: stoppedCount.value },
])

function usageColor(value: number): string {
  if (value >= 90) return 'var(--el-color-danger)'
  if (value >= 70) return 'var(--el-color-warning)'
  return 'var(--el-color-success)'
}

function toggleTheme() {
  isDark.value = !isDark.value
  document.documentElement.classList.toggle('dark', isDark.value)
  localStorage.setItem('app-manager-theme', isDark.value ? 'dark' : 'light')
}

function initTheme() {
  // index.html 会在挂载前先应用主题，这里只做状态同步
  isDark.value = document.documentElement.classList.contains('dark')
  const savedView = localStorage.getItem('app-manager-view')
  if (savedView === 'grid' || savedView === 'list') {
    viewMode.value = savedView
  }
}

// ---- 筛选条件持久化 ----
const FILTERS_KEY = 'app-manager-filters'

function restoreFilters() {
  try {
    const saved = localStorage.getItem(FILTERS_KEY)
    if (!saved) return
    const data = JSON.parse(saved)
    if (typeof data.searchText === 'string') searchText.value = data.searchText
    if (data.statusFilter === 'all' || data.statusFilter === 'running' || data.statusFilter === 'stopped') {
      statusFilter.value = data.statusFilter
    }
    if (typeof data.groupFilter === 'string') groupFilter.value = data.groupFilter
    if (data.typeFilter === 'all' || data.typeFilter === 'Command' || data.typeFilter === 'StaticServer') {
      typeFilter.value = data.typeFilter
    }
  } catch {
    // localStorage 数据损坏时忽略，使用默认筛选
  }
}

function clearFilters() {
  searchText.value = ''
  statusFilter.value = 'all'
  groupFilter.value = 'all'
  typeFilter.value = 'all'
}

watch([searchText, statusFilter, groupFilter, typeFilter], () => {
  localStorage.setItem(FILTERS_KEY, JSON.stringify({
    searchText: searchText.value,
    statusFilter: statusFilter.value,
    groupFilter: groupFilter.value,
    typeFilter: typeFilter.value
  }))
})
// ---- 筛选条件持久化结束 ----

async function fetchGroups() {
  try {
    const res = await invoke<CommandResult<string[]>>('get_groups')
    if (res.code === 0 && res.data) {
      groups.value = res.data
      // 筛选条件是从 localStorage 恢复的：所选分组已经不存在时（分组的应用被删除、
      // 或改了分组名）必须复位，否则列表永远为空且下拉框已消失、无法自行恢复
      if (
        groupFilter.value !== 'all' &&
        !groups.value.includes(groupFilter.value)
      ) {
        groupFilter.value = 'all'
      }
    }
  } catch (e) {
    console.error('获取分组失败', e)
  }
}

async function loadFromDisk() {
  try {
    const res = await invoke<CommandResult<AppInstance[]>>('load_apps')
    if (res.code === 0 && res.data) {
      apps.value = res.data
    } else if (res.code !== 0) {
      ElMessage.error(res.msg || '加载配置失败')
    }
  } catch (e) {
    console.error('加载数据失败', e)
  }
}

async function fetchSystemInfo() {
  try {
    const res = await invoke<CommandResult<SystemInfo>>('get_system_info')
    if (res.code === 0 && res.data) {
      systemInfo.value = res.data
    }
  } catch (e) {
    console.error('获取系统信息失败', e)
  }
}

async function fetchHealthStates() {
  try {
    const res = await invoke<CommandResult<Record<string, HealthInfo>>>('get_health_states')
    if (res.code === 0 && res.data) {
      healthStates.value = res.data
    }
  } catch (e) {
    console.error('获取健康状态失败', e)
  }
}

async function fetchApps() {
  try {
    const res = await invoke<CommandResult<AppInstance[]>>('list_apps')
    if (res.code === 0 && res.data) {
      apps.value = res.data
    }
  } catch (e) {
    console.error('获取应用列表失败', e)
  }
}

function updateRefreshTime() {
  const now = new Date()
  lastRefreshTime.value = now.toLocaleTimeString('zh-CN', {
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit'
  })
}

async function refreshApps(manual = false) {
  if (manual) manualLoading.value = true
  try {
    const res = await invoke<CommandResult<AppInstance[]>>('refresh_all')
    if (res.code === 0 && res.data) {
      const prevRunning = new Set(apps.value.filter(a => a.running).map(a => a.config.id))
      apps.value = res.data
      const nowRunning = new Set(apps.value.filter(a => a.running).map(a => a.config.id))
      // 只有带退出原因的才是异常退出。手动停止、批量关闭、重启中间态造成的
      // 「运行中 → 已停止」后端不会写 exit_reason，不该再弹一条「进程退出通知」
      // （后端的系统通知也是这个口径），否则自己点的停止反而被告知「进程退出了」
      const exited = apps.value.filter(
        a => prevRunning.has(a.config.id) && !nowRunning.has(a.config.id) && a.exit_reason
      )
      // 窗口不可见时由后端发系统通知（见 Rust 侧 refresh_state），
      // 这里只在界面可见时提示，避免同一件事收到两条通知
      if (exited.length > 0 && !document.hidden) {
        const details = exited.map(a => `${a.config.name} (${a.exit_reason})`).join('\n')
        ElNotification({
          title: '进程退出通知',
          message: details,
          type: 'warning',
          duration: 8000
        })
      }
    }
    updateRefreshTime()
  } catch (e) {
    console.error('刷新失败', e)
  } finally {
    if (manual) manualLoading.value = false
  }
}

// ---- 拖拽排序 ----
type DropPosition = 'before' | 'after'
const dragId = ref<string | null>(null)
const dropId = ref<string | null>(null)
const dropPosition = ref<DropPosition>('before')

function handleDragStart(id: string) {
  dragId.value = id
}

function handleDragEnd() {
  dragId.value = null
  dropId.value = null
  dropPosition.value = 'before'
}

function handleDragEnter(id: string, position: DropPosition = 'before') {
  if (!dragId.value) return
  if (dragId.value === id) {
    dropId.value = null
    return
  }
  dropId.value = id
  dropPosition.value = position
}

async function handleReorder(targetId: string) {
  const dragged = dragId.value
  const position = dropPosition.value
  dragId.value = null
  dropId.value = null
  dropPosition.value = 'before'
  if (!dragged || dragged === targetId) return
  const list = [...apps.value]
  const fromIdx = list.findIndex(a => a.config.id === dragged)
  if (fromIdx < 0) return
  const [moved] = list.splice(fromIdx, 1)
  const targetIdx = list.findIndex(a => a.config.id === targetId)
  if (targetIdx < 0) return
  const insertAt = position === 'after' ? targetIdx + 1 : targetIdx
  list.splice(insertAt, 0, moved)
  apps.value = list
  const orders: [string, number][] = list.map((a, i) => [a.config.id, i])
  try {
    await invoke<CommandResult<null>>('update_sort_order', { params: { orders } })
    // 期间可能有轮询响应带着旧顺序回来，重新拉一次保证界面与后端一致
    await refreshApps()
  } catch {
    ElMessage.error('保存排序失败')
    await refreshApps()
  }
}
// ---- 拖拽排序结束 ----

async function handleStart(id: string) {
  if (pendingActions.value[id]) return
  pendingActions.value[id] = 'start'
  try {
    const res = await invoke<CommandResult<string>>('start_app', { id })
    if (res.code === 0) {
      ElMessage.success(`启动成功: ${res.data}`)
      await refreshApps()
    } else {
      ElMessage.error(res.msg)
    }
  } catch (e) {
    ElMessage.error('启动失败')
  } finally {
    delete pendingActions.value[id]
  }
}

async function handleStop(id: string, force: boolean = false) {
  if (pendingActions.value[id]) return
  if (force) {
    const app = apps.value.find(a => a.config.id === id)
    try {
      await ElMessageBox.confirm(
        `确定强制结束「${app?.config.name ?? '该应用'}」吗？未保存的数据可能会丢失。`,
        '强制关闭',
        { confirmButtonText: '强制关闭', cancelButtonText: '取消', type: 'warning' }
      )
    } catch {
      return
    }
  }
  pendingActions.value[id] = 'stop'
  try {
    const res = await invoke<CommandResult<null>>('stop_app', { id, force })
    if (res.code === 0) {
      ElMessage.success(res.msg)
      await refreshApps()
    } else {
      ElMessage.error(res.msg)
    }
  } catch (e) {
    ElMessage.error('关闭失败')
  } finally {
    delete pendingActions.value[id]
  }
}

async function handleRestart(id: string) {
  if (pendingActions.value[id]) return
  pendingActions.value[id] = 'restart'
  try {
    const res = await invoke<CommandResult<string>>('restart_app', { id })
    if (res.code === 0) {
      ElMessage.success(`重启成功: ${res.data}`)
      await refreshApps()
    } else {
      ElMessage.error(res.msg)
    }
  } catch (e) {
    ElMessage.error('重启失败')
  } finally {
    delete pendingActions.value[id]
  }
}

async function handleDelete(app: AppInstance) {
  try {
    await ElMessageBox.confirm(
      // 后端删除应用时会一并删除它的日志文件，确认前要让用户知道
      `确定要删除应用「${app.config.name}」吗？它的日志文件会一并删除。`,
      '确认删除',
      { confirmButtonText: '确定', cancelButtonText: '取消', type: 'warning' }
    )
  } catch {
    return // cancelled
  }
  try {
    const res = await invoke<CommandResult<null>>('delete_app', { id: app.config.id })
    if (res.code === 0) {
      ElMessage.success('删除成功')
      await fetchApps()
      await fetchGroups()
    } else {
      ElMessage.error(res.msg)
    }
  } catch (e) {
    ElMessage.error('删除失败')
  }
}

/** 批量启动 / 批量关闭的结果提示：有失败时逐个列出名称与原因，不再只报成功数 */
function notifyBatchResult(done: string[], failed: StartFailure[], action: string) {
  if (failed.length === 0) {
    ElMessage.success(`已${action} ${done.length} 个应用`)
    return
  }
  ElNotification.warning({
    title: `${action} ${done.length} 个，失败 ${failed.length} 个`,
    message: failed.map(f => `${f.name}：${f.reason}`).join('；'),
    duration: 8000
  })
}

async function handleStartAll() {
  if (batchLoading.value) return
  batchLoading.value = 'start'
  try {
    const res = await invoke<CommandResult<BatchStartResult>>('start_all_apps')
    if (res.code === 0 && res.data) {
      notifyBatchResult(res.data.started, res.data.failed, '启动')
      await refreshApps()
    } else {
      ElMessage.error(res.msg || '批量启动失败')
    }
  } catch (e) {
    ElMessage.error('批量启动失败')
  } finally {
    batchLoading.value = null
  }
}

async function handleStopAll() {
  try {
    await ElMessageBox.confirm('确定要关闭所有运行中的应用吗？', '批量关闭', {
      confirmButtonText: '确定',
      cancelButtonText: '取消',
      type: 'warning'
    })
  } catch {
    return // cancelled
  }
  if (batchLoading.value) return
  batchLoading.value = 'stop'
  try {
    const res = await invoke<CommandResult<BatchStopResult>>('stop_all_apps')
    if (res.code === 0 && res.data) {
      // 终止失败的应用后端会保留运行状态，如实列出来，不能一律报"已全部关闭"
      notifyBatchResult(res.data.stopped, res.data.failed, '关闭')
      await refreshApps()
    } else {
      ElMessage.error(res.msg || '批量关闭失败')
    }
  } catch (e) {
    ElMessage.error('批量关闭失败')
  } finally {
    batchLoading.value = null
  }
}

async function handleAutoStartApps() {
  try {
    const res = await invoke<CommandResult<BatchStartResult>>('start_auto_start_apps')
    if (res.code === 0 && res.data && (res.data.started.length > 0 || res.data.failed.length > 0)) {
      notifyBatchResult(res.data.started, res.data.failed, '自动启动')
      await refreshApps()
    }
  } catch (e) {
    console.error('自动启动失败', e)
  }
}

async function handleExport() {
  try {
    const res = await invoke<CommandResult<string>>('export_config')
    if (res.code === 0 && res.data) {
      const blob = new Blob([res.data], { type: 'application/json' })
      const url = URL.createObjectURL(blob)
      const a = document.createElement('a')
      a.href = url
      a.download = `app-manager-backup-${new Date().toISOString().slice(0, 10)}.json`
      document.body.appendChild(a)
      a.click()
      a.remove()
      // 立即 revoke 会在下载任务解析 blob URL 之前就失效，导致下载被取消
      setTimeout(() => URL.revokeObjectURL(url), 10000)
      ElMessage.success('导出成功')
    } else {
      ElMessage.error(res.msg || '导出失败')
    }
  } catch (e) {
    ElMessage.error('导出失败')
  }
}

async function handleImport() {
  const input = document.createElement('input')
  input.type = 'file'
  input.accept = '.json'
  input.onchange = async (e: Event) => {
    const file = (e.target as HTMLInputElement).files?.[0]
    if (!file) return
    try {
      const text = await file.text()
      const res = await invoke<CommandResult<number>>('import_config', { json: text })
      if (res.code === 0) {
        ElMessage.success(`导入成功，新增 ${res.data} 个应用`)
        // 只从内存状态刷新：load_apps 会重新读磁盘并覆盖运行期状态
        // （曾导致运行中的静态服务器被标成已停止、手动停止标记被清掉）
        await fetchApps()
        await fetchGroups()
      } else {
        ElMessage.error(res.msg)
      }
    } catch (e) {
      ElMessage.error('导入失败')
    }
  }
  input.click()
}

function handleEdit(app: AppInstance) {
  editingApp.value = app
  copySource.value = null
  dialogVisible.value = true
}

function handleAdd() {
  editingApp.value = null
  copySource.value = null
  dialogVisible.value = true
}

// 复制为新增：打开添加弹窗并预填被复制应用的配置
function handleCopy(app: AppInstance) {
  editingApp.value = null
  copySource.value = app
  dialogVisible.value = true
}

async function handleDialogSuccess() {
  dialogVisible.value = false
  await fetchApps()
  await fetchGroups()
}

function handleGlobalKeydown(event: KeyboardEvent) {
  if (!event.ctrlKey && !event.metaKey) return
  const key = event.key.toLowerCase()
  if (key === 'k') {
    event.preventDefault()
    searchRef.value?.focus()
  } else if (key === 'r') {
    event.preventDefault()
    refreshApps(true)
  }
}

// 递归 setTimeout 轮询：上一次刷新完成后再调度下一次，避免慢请求重叠堆积
async function scheduleRefresh() {
  if (disposed) return
  refreshTimer = setTimeout(async () => {
    await refreshApps()
    await fetchSystemInfo()
    await fetchHealthStates()
    scheduleRefresh()
  }, 3000)
}

onMounted(async () => {
  disposed = false
  window.addEventListener('keydown', handleGlobalKeydown)
  initTheme()
  // 最大化/还原图标切换：纯浏览器环境（无 Tauri）调用失败时静默忽略
  appWindow.isMaximized().then(v => { isMaximized.value = v }).catch(() => {})
  appWindow
    .onResized(() => {
      appWindow.isMaximized().then(v => { isMaximized.value = v }).catch(() => {})
    })
    .then(fn => { unlistenResize = fn })
    .catch(() => {})
  restoreFilters()
  try {
    await loadFromDisk()
    await refreshApps()
    await fetchSystemInfo()
    await fetchHealthStates()
    await fetchGroups()
  } finally {
    initializing.value = false
  }

  // 轮询先跑起来：批量自启动可能因为就绪探测等待很久，
  // 若等它完成再开始刷新，界面会长时间停在旧状态
  scheduleRefresh()

  handleAutoStartApps().catch(e => console.error('自动启动失败', e))
})

onUnmounted(() => {
  disposed = true
  unlistenResize?.()
  window.removeEventListener('keydown', handleGlobalKeydown)
  if (refreshTimer) {
    clearTimeout(refreshTimer)
    refreshTimer = null
  }
})
</script>

<template>
  <div class="app-manager">
    <header class="page-header" data-tauri-drag-region>
      <div class="header-brand" data-tauri-drag-region>
        <div class="brand-icon" data-tauri-drag-region>
          <el-icon :size="17"><Monitor /></el-icon>
        </div>
        <div class="brand-text" data-tauri-drag-region>
          <h1 data-tauri-drag-region>App-M</h1>
          <span class="brand-sub" data-tauri-drag-region>应用与服务管理器</span>
        </div>
      </div>
      <div class="header-actions">
        <div class="action-group">
          <el-tooltip content="切换主题" placement="bottom" :show-after="400">
            <button class="icon-action" aria-label="切换主题" @click="toggleTheme">
              <el-icon :size="16"><Sunny v-if="isDark" /><Moon v-else /></el-icon>
            </button>
          </el-tooltip>
          <el-dropdown trigger="click">
            <button class="icon-action" title="配置导入导出" aria-label="配置导入导出">
              <el-icon :size="16"><Operation /></el-icon>
            </button>
            <template #dropdown>
              <el-dropdown-menu>
                <el-dropdown-item @click="handleExport">
                  <el-icon><Download /></el-icon> 导出配置
                </el-dropdown-item>
                <el-dropdown-item @click="handleImport">
                  <el-icon><Upload /></el-icon> 导入配置
                </el-dropdown-item>
              </el-dropdown-menu>
            </template>
          </el-dropdown>
          <el-tooltip content="刷新" placement="bottom" :show-after="400">
            <button
              class="icon-action"
              :class="{ spinning: manualLoading }"
              aria-label="刷新"
              @click="refreshApps(true)"
            >
              <el-icon :size="16"><Refresh /></el-icon>
            </button>
          </el-tooltip>
          <el-tooltip :content="viewMode === 'list' ? '卡片视图' : '列表视图'" placement="bottom" :show-after="400">
            <button class="icon-action" :aria-label="viewMode === 'list' ? '卡片视图' : '列表视图'" @click="toggleView">
              <el-icon :size="16"><Grid v-if="viewMode === 'list'" /><List v-else /></el-icon>
            </button>
          </el-tooltip>
          <el-tooltip content="系统工具箱" placement="bottom" :show-after="400">
            <button class="icon-action" aria-label="系统工具箱" @click="toolKitVisible = true">
              <el-icon :size="16"><SetUp /></el-icon>
            </button>
          </el-tooltip>
        </div>
        <button class="add-btn" @click="handleAdd">
          <el-icon><Plus /></el-icon>
          <span>添加应用</span>
        </button>
        <div class="win-controls">
          <button class="win-btn" aria-label="最小化" title="最小化" @click="minimizeWindow">
            <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round">
              <path d="M3.5 12.5h9" />
            </svg>
          </button>
          <button
            class="win-btn"
            :aria-label="isMaximized ? '还原' : '最大化'"
            :title="isMaximized ? '还原' : '最大化'"
            @click="toggleMaximize"
          >
            <svg v-if="isMaximized" viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round">
              <path d="M5.5 3.5h7v7" />
              <rect x="3.5" y="5.5" width="7" height="7" rx="1" />
            </svg>
            <svg v-else viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linejoin="round">
              <rect x="3.5" y="3.5" width="9" height="9" rx="1" />
            </svg>
          </button>
          <button class="win-btn win-close" aria-label="关闭" title="关闭" @click="closeWindow">
            <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round">
              <path d="M4 4l8 8M12 4l-8 8" />
            </svg>
          </button>
        </div>
      </div>
    </header>

    <section class="system-bar" v-if="systemInfo">
      <div class="sys-card">
        <div class="sys-icon">
          <el-icon :size="15"><Cpu /></el-icon>
        </div>
        <div class="sys-detail">
          <div class="sys-head">
            <span class="sys-title">CPU</span>
            <span class="sys-value tnum">{{ Math.round(systemInfo.cpu_usage) }}%</span>
          </div>
          <el-progress
            :percentage="Math.min(systemInfo.cpu_usage, 100)"
            :stroke-width="4"
            :show-text="false"
            :color="usageColor(systemInfo.cpu_usage)"
          />
        </div>
      </div>
      <div class="sys-sep" />
      <div class="sys-card">
        <div class="sys-icon">
          <el-icon :size="15"><Odometer /></el-icon>
        </div>
        <div class="sys-detail">
          <div class="sys-head">
            <span class="sys-title">内存</span>
            <span class="sys-value tnum">
              {{ systemInfo.used_memory_gb.toFixed(1) }} / {{ systemInfo.total_memory_gb.toFixed(0) }} GB
            </span>
          </div>
          <el-progress
            :percentage="Math.min(systemInfo.memory_usage_percent, 100)"
            :stroke-width="4"
            :show-text="false"
            :color="usageColor(systemInfo.memory_usage_percent)"
          />
        </div>
      </div>
    </section>

    <section class="toolbar">
      <div class="toolbar-left">
        <el-input
          ref="searchRef"
          v-model="searchText"
          placeholder="搜索应用…"
          :prefix-icon="Search"
          clearable
          class="search-input"
          aria-keyshortcuts="Control+K"
          title="搜索应用（Ctrl+K）"
        />
        <div class="segmented status-filter" role="group" aria-label="运行状态筛选">
          <button
            v-for="opt in statusOptions"
            :key="opt.value"
            type="button"
            :class="{ active: statusFilter === opt.value }"
            @click="statusFilter = opt.value"
          >
            {{ opt.label }}<span class="seg-count tnum">{{ opt.count }}</span>
          </button>
        </div>
        <el-select v-model="typeFilter" class="type-select" aria-label="应用类型筛选">
          <el-option label="所有类型" value="all" />
          <el-option label="命令" value="Command" />
          <el-option label="静态" value="StaticServer" />
        </el-select>
        <el-select
          v-if="groups.length > 0"
          v-model="groupFilter"
          placeholder="分组"
          clearable
          class="group-select"
          aria-label="分组筛选"
          @clear="groupFilter = 'all'"
        >
          <el-option label="全部分组" value="all" />
          <el-option v-for="g in groups" :key="g" :label="g" :value="g" />
        </el-select>
      </div>
      <div class="toolbar-right">
        <el-button title="全部启动" aria-label="全部启动" :loading="batchLoading === 'start'" @click="handleStartAll" :disabled="stoppedCount === 0 || batchLoading !== null">
          <el-icon><VideoPlay /></el-icon> 全部启动
        </el-button>
        <el-button title="全部关闭" aria-label="全部关闭" type="danger" plain :loading="batchLoading === 'stop'" @click="handleStopAll" :disabled="runningCount === 0 || batchLoading !== null">
          <el-icon><SwitchButton /></el-icon> 全部关闭
        </el-button>
      </div>
    </section>

    <section class="skeleton-list" v-if="initializing" aria-hidden="true">
      <div v-for="n in 5" :key="n" class="skeleton-row">
        <span class="skeleton-dot" />
        <span class="skeleton-line w-name" />
        <span class="skeleton-line w-cmd" />
        <span class="skeleton-line w-metrics" />
        <span class="skeleton-line w-actions" />
      </div>
    </section>

    <section class="app-grid" v-else-if="filteredApps.length > 0 && viewMode === 'grid'">
      <AppCard
        v-for="app in filteredApps"
        :key="app.config.id"
        :app="app"
        :dragging="dragId === app.config.id"
        :drop-target="dropId === app.config.id && dragId !== null && dragId !== app.config.id"
        :drop-position="dropId === app.config.id && dragId !== null && dragId !== app.config.id ? dropPosition : null"
        :health="healthStates[app.config.id] || null"
        :pending-action="pendingActions[app.config.id] || null"
        @start="handleStart"
        @stop="handleStop"
        @restart="handleRestart"
        @edit="handleEdit"
        @copy="handleCopy"
        @delete="handleDelete"
        @dragstart="handleDragStart"
        @dragend="handleDragEnd"
        @dragenter="handleDragEnter"
        @drop="handleReorder"
      />
    </section>

    <section class="app-list" v-else-if="filteredApps.length > 0">
      <div class="list-header">
        <span />
        <span>应用</span>
        <span class="lh-cmd">命令 / 目录</span>
        <span>运行指标</span>
        <span class="lh-actions">操作</span>
      </div>
      <AppListItem
        v-for="app in filteredApps"
        :key="app.config.id"
        :app="app"
        :dragging="dragId === app.config.id"
        :drop-target="dropId === app.config.id && dragId !== null && dragId !== app.config.id"
        :drop-position="dropId === app.config.id && dragId !== null && dragId !== app.config.id ? dropPosition : null"
        :health="healthStates[app.config.id] || null"
        :pending-action="pendingActions[app.config.id] || null"
        @start="handleStart"
        @stop="handleStop"
        @restart="handleRestart"
        @edit="handleEdit"
        @copy="handleCopy"
        @delete="handleDelete"
        @dragstart="handleDragStart"
        @dragend="handleDragEnd"
        @dragenter="handleDragEnter"
        @drop="handleReorder"
      />
    </section>

    <section class="empty-state" v-else-if="apps.length === 0">
      <div class="empty-content">
        <div class="empty-icon">
          <el-icon :size="26"><Box /></el-icon>
        </div>
        <h3>还没有添加应用</h3>
        <p>把常用的启动命令收进来，一处启动、监控和管理。</p>
        <button class="add-btn" @click="handleAdd">
          <el-icon><Plus /></el-icon>
          <span>添加应用</span>
        </button>
      </div>
    </section>

    <section class="empty-state" v-else>
      <div class="empty-content">
        <div class="empty-icon">
          <el-icon :size="24"><Search /></el-icon>
        </div>
        <h3>没有匹配的应用</h3>
        <p>调整关键词或筛选条件后再试。</p>
        <button class="ghost-btn" @click="clearFilters">清除筛选</button>
      </div>
    </section>

    <footer class="status-bar">
      <span class="status-text">App-M v{{ appVersion }}</span>
      <span class="status-dot" :class="{ on: runningCount > 0 }" />
      <span class="status-text">{{ runningCount }} 运行 · {{ stoppedCount }} 停止</span>
      <span class="status-spacer" />
      <span class="status-text muted tnum">刷新于 {{ lastRefreshTime || '—' }}</span>
    </footer>
    <span class="sr-only" role="status" aria-live="polite">
      {{ runningCount }} 个应用运行中，{{ stoppedCount }} 个已停止
    </span>

    <AppFormDialog
      v-model:visible="dialogVisible"
      :editing-app="editingApp"
      :copy-source="copySource"
      :groups="groups"
      @success="handleDialogSuccess"
    />

    <ToolKit v-model:visible="toolKitVisible" />
  </div>
</template>

<style scoped lang="scss">
.app-manager {
  height: 100%;
  padding: 12px 16px;
  display: flex;
  flex-direction: column;
  overflow: hidden;
  gap: 8px;
  background: var(--app-bg);
}

.page-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  flex-shrink: 0;
  gap: 12px;
  // header 即窗口拖拽区，禁止选中文字以免拖动窗口时闪烁
  user-select: none;
  -webkit-user-select: none;
}

.header-brand {
  display: flex;
  align-items: center;
  gap: 9px;
  min-width: 0;

  .brand-icon {
    width: 30px;
    height: 30px;
    background: var(--el-color-primary);
    border-radius: var(--radius-md);
    display: flex;
    align-items: center;
    justify-content: center;
    color: #fff;
    flex-shrink: 0;
  }

  .brand-text {
    min-width: 0;

    h1 {
      margin: 0;
      font-size: 16px;
      font-weight: 650;
      color: var(--text-1);
      line-height: 1.2;
      letter-spacing: -0.01em;
    }

    .brand-sub {
      display: block;
      margin-top: 1px;
      font-size: 11px;
      color: var(--text-3);
      line-height: 1.3;
      white-space: nowrap;
    }
  }
}

.header-actions {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-shrink: 0;
}

.action-group {
  display: flex;
  gap: 1px;
  padding: 2px;
  background: var(--surface-1);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-md);
}

.win-controls {
  display: flex;
  gap: 1px;
  padding: 2px;
  margin-left: 4px;
  background: var(--surface-1);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-md);
}

.win-btn {
  border: none;
  background: transparent;
  cursor: pointer;
  width: 28px;
  height: 28px;
  border-radius: var(--radius-xs);
  display: flex;
  align-items: center;
  justify-content: center;
  color: var(--text-3);
  transition: background 0.15s ease, color 0.15s ease;

  &:hover {
    background: var(--surface-2);
    color: var(--text-1);
  }

  &.win-close:hover {
    background: var(--el-color-danger);
    color: #fff;
  }
}

.icon-action {
  border: none;
  background: transparent;
  cursor: pointer;
  width: 28px;
  height: 28px;
  border-radius: var(--radius-xs);
  display: flex;
  align-items: center;
  justify-content: center;
  color: var(--text-3);
  transition: background 0.15s ease, color 0.15s ease;

  &:hover {
    background: var(--surface-2);
    color: var(--text-1);
  }

  &.spinning .el-icon {
    animation: app-spin 1s linear infinite;
  }
}

@keyframes app-spin {
  to { transform: rotate(360deg); }
}

.add-btn {
  border: none;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 5px;
  height: 30px;
  padding: 0 12px;
  border-radius: var(--radius-sm);
  background: var(--el-color-primary);
  color: #fff;
  font-size: 12.5px;
  font-weight: 600;
  font-family: inherit;
  transition: filter 0.15s ease;

  &:hover {
    filter: brightness(0.94);
  }
}

.system-bar {
  display: flex;
  align-items: center;
  background: var(--surface-1);
  border-radius: var(--radius-md);
  border: 1px solid var(--border-subtle);
  flex-shrink: 0;
  overflow: hidden;
}

.sys-card {
  flex: 1;
  min-width: 0;
  display: flex;
  align-items: center;
  gap: 9px;
  padding: 6px 12px;

  .sys-icon {
    width: 26px;
    height: 26px;
    flex-shrink: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    border-radius: var(--radius-sm);
    background: var(--surface-2);
    color: var(--text-3);
  }

  .sys-detail {
    flex: 1;
    min-width: 0;
  }

  .sys-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    margin-bottom: 3px;
  }

  .sys-title {
    font-size: 11px;
    color: var(--text-3);
    font-weight: 500;
    white-space: nowrap;
  }

  .sys-value {
    font-size: 11px;
    color: var(--text-2);
    font-weight: 600;
    white-space: nowrap;
  }

  :deep(.el-progress-bar__outer) {
    background: var(--surface-3);
  }
}

.sys-sep {
  width: 1px;
  align-self: stretch;
  background: var(--border-subtle);
  margin: 6px 0;
}

.toolbar {
  display: flex;
  justify-content: space-between;
  align-items: center;
  flex-shrink: 0;
  flex-wrap: wrap;
  gap: 8px;

  .toolbar-left {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    min-width: 0;
  }

  .toolbar-right {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  :deep(.el-button) {
    height: 30px;
  }
}

.search-input {
  width: 200px;
}

.status-filter {
  flex-shrink: 0;
}

.seg-count {
  margin-left: 5px;
  font-size: 10.5px;
  font-weight: 500;
  color: var(--text-3);
}

.segmented button.active .seg-count {
  color: var(--text-3);
}

.type-select {
  width: 110px;
}

.group-select {
  width: 124px;
}

.app-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(240px, 1fr));
  gap: 8px;
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 0 0 8px;
  align-content: start;
}

.app-list {
  --list-grid: 8px minmax(150px, 1.1fr) minmax(150px, 1.7fr) minmax(220px, 1.3fr) 112px;
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 0 0 8px;
}

.list-header {
  position: sticky;
  top: 0;
  z-index: 2;
  display: grid;
  grid-template-columns: var(--list-grid);
  align-items: center;
  gap: 12px;
  height: 26px;
  flex-shrink: 0;
  padding: 0 10px;
  background: var(--app-bg);
  font-size: 11px;
  font-weight: 600;
  color: var(--text-3);
  letter-spacing: 0.02em;
}

.lh-actions {
  text-align: right;
}

.skeleton-list {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 0 0 8px;
  overflow: hidden;
}

.skeleton-row {
  display: flex;
  align-items: center;
  gap: 12px;
  height: 38px;
  padding: 0 10px;
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);
  background: var(--surface-1);
}

.skeleton-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: var(--surface-3);
  flex-shrink: 0;
}

.skeleton-line {
  height: 8px;
  border-radius: 999px;
  background: var(--surface-3);
  animation: skeleton-pulse 1.4s ease-in-out infinite;

  &.w-name { width: 110px; }
  &.w-cmd { flex: 1; max-width: 280px; }
  &.w-metrics { width: 180px; }
  &.w-actions { width: 76px; margin-left: auto; }
}

@keyframes skeleton-pulse {
  0%, 100% { opacity: 0.55; }
  50% { opacity: 1; }
}

.empty-state {
  display: flex;
  justify-content: center;
  align-items: center;
  flex: 1;
  min-height: 0;
}

.empty-content {
  text-align: center;
  padding: 24px;
  max-width: 340px;

  .empty-icon {
    width: 52px;
    height: 52px;
    margin: 0 auto 12px;
    border-radius: 14px;
    background: var(--surface-2);
    border: 1px solid var(--border-subtle);
    color: var(--text-3);
    display: flex;
    align-items: center;
    justify-content: center;
  }

  h3 {
    font-size: 14px;
    font-weight: 600;
    color: var(--text-1);
    margin: 0 0 4px;
  }

  p {
    color: var(--text-3);
    margin: 0 0 14px;
    font-size: 12px;
    line-height: 1.55;
  }
}

.ghost-btn {
  height: 30px;
  padding: 0 12px;
  border: 1px solid var(--border-strong);
  background: transparent;
  color: var(--text-2);
  border-radius: var(--radius-sm);
  font-size: 12px;
  transition: background 0.15s ease, color 0.15s ease;

  &:hover {
    background: var(--surface-2);
    color: var(--text-1);
  }
}

.status-bar {
  display: flex;
  align-items: center;
  gap: 8px;
  height: 26px;
  padding: 0 12px;
  background: var(--surface-1);
  border-radius: var(--radius-sm);
  border: 1px solid var(--border-subtle);
  flex-shrink: 0;

  .status-dot {
    width: 5px;
    height: 5px;
    border-radius: 50%;
    background: var(--text-4);
    flex-shrink: 0;

    &.on {
      background: var(--el-color-success);
      box-shadow: 0 0 4px var(--el-color-success-light-5);
    }
  }

  .status-text {
    font-size: 11px;
    color: var(--text-3);
    font-weight: 500;
    white-space: nowrap;

    &.muted { color: var(--text-3); font-weight: 400; }
  }

  .status-spacer { flex: 1; }
}

@media (max-width: 1000px) {
  .app-list {
    --list-grid: 8px minmax(150px, 1.5fr) minmax(200px, 1.6fr) 108px;
  }

  .list-header .lh-cmd {
    display: none;
  }
}

@media (max-width: 940px) {
  .toolbar-right :deep(.el-button) {
    width: 30px;
    padding: 0;
  }

  .toolbar-right :deep(.el-button > span) {
    font-size: 0;
  }

  .toolbar-right :deep(.el-button .el-icon) {
    font-size: 14px;
  }
}

@media (max-width: 860px) {
  .search-input { width: 160px; }
  .type-select { width: 100px; }
  .group-select { width: 110px; }

  .brand-sub { display: none; }
}
</style>
