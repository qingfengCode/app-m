<script setup lang="ts">
import { ref, computed, watch, nextTick, onUnmounted } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { ElMessage, ElMessageBox } from 'element-plus'
import { Delete, FolderOpened, Search, VideoPause, VideoPlay, CopyDocument, MoreFilled } from '@element-plus/icons-vue'
import type { AppInstance, LogEntry, CommandResult } from '../types/app'

const props = defineProps<{
  visible: boolean
  app: AppInstance | null
}>()

const emit = defineEmits<{
  'update:visible': [val: boolean]
}>()

type LogLevelFilter = 'all' | 'info' | 'warn' | 'error'

const logs = ref<LogEntry[]>([])
const loading = ref(false)
const autoScroll = ref(true)
const searchText = ref('')
const levelFilter = ref<LogLevelFilter>('all')
const paused = ref(false)
const wrapLines = ref(true)
const logContainer = ref<HTMLElement>()

const filteredLogs = computed(() => {
  const keyword = searchText.value.trim().toLowerCase()
  return logs.value.filter((log) => {
    const level = log.level.toLowerCase()
    if (levelFilter.value !== 'all' && level !== levelFilter.value) return false
    if (keyword && !log.content.toLowerCase().includes(keyword)) return false
    return true
  })
})

const levelOptions = computed<{ value: LogLevelFilter; label: string; count: number }[]>(() => {
  const count = (level: string) => logs.value.filter(log => log.level.toLowerCase() === level).length
  return [
    { value: 'all', label: '全部', count: logs.value.length },
    { value: 'info', label: 'INFO', count: count('info') },
    { value: 'warn', label: 'WARN', count: count('warn') },
    { value: 'error', label: 'ERROR', count: count('error') },
  ]
})

function scrollToBottom() {
  nextTick(() => {
    if (logContainer.value) {
      logContainer.value.scrollTop = logContainer.value.scrollHeight
    }
  })
}

// 日志会按应用写入 ~/.app-m/logs/<名称>-<id>.log，这里直接定位到该文件
async function handleOpenLogDir() {
  if (!props.app) return
  try {
    const res = await invoke<CommandResult<string>>('open_log_dir', {
      id: props.app.config.id
    })
    if (res.code !== 0) {
      ElMessage.warning(res.msg || '打开日志文件失败')
    }
  } catch (e) {
    console.error('打开日志文件失败', e)
    ElMessage.error('打开日志文件失败')
  }
}

async function fetchLogs(showLoading = false) {
  if (!props.app || paused.value) return
  if (showLoading) loading.value = true
  try {
    const res = await invoke<CommandResult<LogEntry[]>>('get_app_logs', { id: props.app.config.id })
    if (res.code === 0 && res.data) {
      logs.value = res.data
      if (autoScroll.value) scrollToBottom()
    }
  } catch (e) {
    console.error('获取日志失败', e)
  } finally {
    if (showLoading) loading.value = false
  }
}

async function handleClear() {
  if (!props.app) return
  // 清空的是落盘的日志文件，无法恢复，先确认
  try {
    await ElMessageBox.confirm(
      `确定要清空「${props.app.config.name}」的日志吗？日志文件会被清空，无法恢复。`,
      '清空日志',
      { confirmButtonText: '清空', cancelButtonText: '取消', type: 'warning' }
    )
  } catch {
    return
  }
  try {
    const res = await invoke<CommandResult<null>>('clear_app_logs', { id: props.app.config.id })
    if (res.code === 0) {
      logs.value = []
      ElMessage.success('日志已清空')
    }
  } catch (e) {
    ElMessage.error('清空日志失败')
  }
}

async function handleCopy() {
  const text = filteredLogs.value
    .map(log => `${formatTime(log.timestamp)} ${log.level.toUpperCase()} ${log.content.replace(ANSI_SGR, '')}`)
    .join('\n')
  if (!text) {
    ElMessage.info('没有可复制的日志')
    return
  }
  try {
    await navigator.clipboard.writeText(text)
    ElMessage.success(`已复制 ${filteredLogs.value.length} 条日志`)
  } catch {
    const textarea = document.createElement('textarea')
    textarea.value = text
    textarea.style.position = 'fixed'
    textarea.style.opacity = '0'
    document.body.appendChild(textarea)
    textarea.select()
    document.execCommand('copy')
    textarea.remove()
    ElMessage.success(`已复制 ${filteredLogs.value.length} 条日志`)
  }
}

function togglePause() {
  paused.value = !paused.value
}

function clearLogFilters() {
  searchText.value = ''
  levelFilter.value = 'all'
}

function formatTime(ts: number) {
  const d = new Date(ts * 1000)
  return d.toLocaleTimeString('zh-CN', {
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false
  })
}

function formatFullTime(ts: number) {
  return new Date(ts * 1000).toLocaleString('zh-CN')
}

function levelClass(level: string) {
  switch (level) {
    case 'error': return 'log-error'
    case 'warn': return 'log-warn'
    case 'info': return 'log-info'
    default: return 'log-default'
  }
}

// 16 色基础色板（映射 ANSI 30-37 / 90-97 / 40-47 / 100-107）
const ANSI_PALETTE = [
  '#000000', '#800000', '#008000', '#808000',
  '#000080', '#800080', '#008080', '#c0c0c0',
  '#808080', '#ff0000', '#00ff00', '#ffff00',
  '#0000ff', '#ff00ff', '#00ffff', '#ffffff'
]

function ansi256Color(n: number): string {
  if (n < 16) return ANSI_PALETTE[n]
  if (n < 232) {
    // 6x6x6 彩色立方体
    const idx = n - 16
    const r = Math.floor(idx / 36)
    const g = Math.floor((idx % 36) / 6)
    const b = idx % 6
    const conv = (v: number) => (v === 0 ? 0 : 55 + v * 40)
    return `rgb(${conv(r)},${conv(g)},${conv(b)})`
  }
  // 灰度
  const g = 8 + (n - 232) * 10
  return `rgb(${g},${g},${g})`
}

const ANSI_SGR = /\x1b\[([0-9;]*)m/g

/**
 * 将 ANSI 转义序列转换为彩色 HTML。
 * 先转义 HTML 实体再注入受控的 <span>，避免子进程输出被当作 HTML 注入。
 */
function ansiToHtml(text: string): string {
  let html = text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
  let opened = 0
  html = html.replace(ANSI_SGR, (_m, codes: string) => {
    const nums = codes ? codes.split(';').map(Number) : [0]
    // 重置：关闭所有已打开的 span。它常和别的代码写在同一组里（`0;31` 表示「清掉原样式再变红」，
    // 空参数按规范也等于 0），组里排在它后面的代码仍然有效，不能整组一起丢掉
    let close = ''
    let rest = nums
    const resetAt = nums.indexOf(0)
    if (resetAt !== -1) {
      close = '</span>'.repeat(opened)
      opened = 0
      rest = nums.slice(resetAt + 1)
    }
    let style = ''
    let i = 0
    while (i < rest.length) {
      const n = rest[i]
      if (n === 1) style += 'font-weight:bold;'
      else if (n === 2) style += 'opacity:.65;'
      else if (n === 3) style += 'font-style:italic;'
      else if (n === 4) style += 'text-decoration:underline;'
      else if (n === 9) style += 'text-decoration:line-through;'
      else if (n === 38 && rest[i + 1] === 5) { style += `color:${ansi256Color(rest[i + 2])};`; i += 2 }
      else if (n === 38 && rest[i + 1] === 2) { style += `color:rgb(${rest[i + 2]},${rest[i + 3]},${rest[i + 4]});`; i += 4 }
      else if (n === 48 && rest[i + 1] === 5) { style += `background-color:${ansi256Color(rest[i + 2])};`; i += 2 }
      else if (n === 48 && rest[i + 1] === 2) { style += `background-color:rgb(${rest[i + 2]},${rest[i + 3]},${rest[i + 4]});`; i += 4 }
      else if (n >= 30 && n <= 37) style += `color:${ANSI_PALETTE[n - 30]};`
      else if (n >= 90 && n <= 97) style += `color:${ANSI_PALETTE[n - 90 + 8]};`
      else if (n >= 40 && n <= 47) style += `background-color:${ANSI_PALETTE[n - 40]};`
      else if (n >= 100 && n <= 107) style += `background-color:${ANSI_PALETTE[n - 100 + 8]};`
      i++
    }
    if (!style) return close
    opened++
    return `${close}<span style="${style}">`
  })
  return html + '</span>'.repeat(opened)
}

let logTimer: ReturnType<typeof setInterval> | null = null

function stopLogTimer() {
  if (logTimer) {
    clearInterval(logTimer)
    logTimer = null
  }
}

function startLogTimer() {
  stopLogTimer()
  logTimer = setInterval(fetchLogs, 2000)
}

watch(() => props.visible, (val) => {
  if (val) {
    searchText.value = ''
    levelFilter.value = 'all'
    wrapLines.value = true
    paused.value = false
    if (props.app) fetchLogs(true)
    startLogTimer()
  } else {
    stopLogTimer()
  }
})

watch(paused, (val) => {
  if (!props.visible) return
  if (val) {
    stopLogTimer()
  } else {
    fetchLogs()
    startLogTimer()
  }
})

watch([searchText, levelFilter], () => {
  if (autoScroll.value) scrollToBottom()
})

// 组件可能在不关闭弹窗的情况下被卸载（例如应用退出后行被状态筛选过滤掉），
// 这里必须兜底清理，否则 2 秒一次的轮询会一直跑下去
onUnmounted(stopLogTimer)

function handleClose() {
  emit('update:visible', false)
}
</script>

<template>
  <el-dialog
    :model-value="visible"
    :title="`日志 · ${app?.config.name || ''}`"
    class="app-dialog dialog-flex log-dialog"
    width="760px"
    @close="handleClose"
    destroy-on-close
  >
    <div class="log-toolbar">
      <div class="segmented log-levels" role="group" aria-label="日志级别筛选">
        <button
          v-for="opt in levelOptions"
          :key="opt.value"
          type="button"
          :class="{ active: levelFilter === opt.value }"
          @click="levelFilter = opt.value"
        >
          {{ opt.label }}<span class="level-count tnum">{{ opt.count }}</span>
        </button>
      </div>

      <el-input
        v-model="searchText"
        placeholder="搜索日志…"
        :prefix-icon="Search"
        clearable
        class="log-search"
      />

      <span class="log-count tnum" title="当前显示 / 总条数">{{ filteredLogs.length }}/{{ logs.length }}</span>

      <div class="log-actions">
        <el-checkbox v-model="autoScroll" size="small">跟随</el-checkbox>
        <button
          type="button"
          class="tool-btn"
          :title="paused ? '继续拉取' : '暂停拉取'"
          :aria-label="paused ? '继续拉取' : '暂停拉取'"
          @click="togglePause"
        >
          <el-icon><VideoPlay v-if="paused" /><VideoPause v-else /></el-icon>
        </button>
        <button
          type="button"
          class="tool-btn text"
          :class="{ active: wrapLines }"
          title="切换自动换行"
          :aria-pressed="wrapLines"
          @click="wrapLines = !wrapLines"
        >
          换行
        </button>
        <button type="button" class="tool-btn" title="复制当前日志" aria-label="复制当前日志" @click="handleCopy">
          <el-icon><CopyDocument /></el-icon>
        </button>
        <el-dropdown trigger="click" size="small">
          <button type="button" class="tool-btn" title="更多日志操作" aria-label="更多日志操作">
            <el-icon><MoreFilled /></el-icon>
          </button>
          <template #dropdown>
            <el-dropdown-menu>
              <el-dropdown-item @click="handleOpenLogDir">
                <el-icon><FolderOpened /></el-icon> 打开日志文件
              </el-dropdown-item>
              <el-dropdown-item divided @click="handleClear">
                <el-icon><Delete /></el-icon> 清空日志
              </el-dropdown-item>
            </el-dropdown-menu>
          </template>
        </el-dropdown>
      </div>
    </div>

    <div class="log-container" :class="{ 'no-wrap': !wrapLines }" ref="logContainer" v-loading="loading">
      <div v-if="filteredLogs.length === 0" class="log-empty">
        <template v-if="logs.length === 0">暂无日志</template>
        <template v-else>
          没有匹配的日志
          <button type="button" class="link-btn" @click="clearLogFilters">清除筛选</button>
        </template>
      </div>
      <div
        v-for="(log, idx) in filteredLogs"
        :key="idx"
        class="log-line"
        :class="levelClass(log.level)"
      >
        <span class="log-time" :title="formatFullTime(log.timestamp)">{{ formatTime(log.timestamp) }}</span>
        <span class="log-level">{{ log.level.toUpperCase() }}</span>
        <span class="log-content" v-html="ansiToHtml(log.content)"></span>
      </div>
    </div>

    <template #footer>
      <el-button @click="handleClose">关闭</el-button>
    </template>
  </el-dialog>
</template>

<style scoped lang="scss">
.log-toolbar {
  flex-shrink: 0;
  display: flex;
  align-items: center;
  gap: 6px;
  margin-bottom: 6px;
  padding: 4px 6px;
  background: var(--surface-2);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);
  flex-wrap: wrap;
}

.log-levels {
  flex-shrink: 0;
  background: var(--surface-3);
}

.level-count {
  margin-left: 4px;
  font-size: 9.5px;
  font-weight: 500;
  color: var(--text-4);
}

.segmented button.active .level-count {
  color: var(--text-3);
}

.log-search {
  flex: 1;
  min-width: 140px;
}

.log-count {
  flex-shrink: 0;
  font-size: 10.5px;
  color: var(--text-4);
  white-space: nowrap;
}

.log-actions {
  display: flex;
  align-items: center;
  gap: 2px;
  flex-shrink: 0;
  margin-left: auto;
}

.tool-btn {
  height: 24px;
  min-width: 24px;
  padding: 0 5px;
  border: 0;
  border-radius: var(--radius-xs);
  background: transparent;
  color: var(--text-3);
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 3px;
  font-size: 10.5px;
  font-family: inherit;
  transition: background 0.15s ease, color 0.15s ease;

  &:hover {
    background: var(--surface-3);
    color: var(--text-1);
  }

  &.active {
    background: var(--surface-1);
    color: var(--text-1);
    box-shadow: var(--shadow-sm);
  }

  &.text {
    padding: 0 6px;
  }
}

.log-container {
  flex: 1;
  min-height: 220px;
  overflow-y: auto;
  padding: 6px 8px;
  background: var(--surface-terminal);
  border-radius: var(--radius-sm);
  font-family: var(--font-mono);
  font-size: 11px;
  line-height: 1.45;
  border: 1px solid rgba(255, 255, 255, 0.06);

  &.no-wrap {
    overflow-x: auto;

    .log-line {
      width: max-content;
      min-width: 100%;
    }

    .log-content {
      white-space: pre;
    }
  }

  .log-empty {
    height: 100%;
    min-height: 160px;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    color: #6e7681;
    font-size: 11.5px;
  }

  .link-btn {
    border: 0;
    padding: 0;
    background: transparent;
    color: #58a6ff;
    font-size: inherit;
    cursor: pointer;

    &:hover { text-decoration: underline; }
  }

  .log-line {
    display: flex;
    gap: 6px;
    padding: 0 2px;
    border-radius: 2px;
    transition: background 0.15s ease;

    &:hover { background: rgba(255, 255, 255, 0.03); }

    .log-time {
      color: #7d8590;
      flex-shrink: 0;
      min-width: 52px;
      font-variant-numeric: tabular-nums;
      user-select: text;
    }

    .log-level {
      flex-shrink: 0;
      min-width: 36px;
      font-size: 10px;
      font-weight: 600;
      color: #8b949e;
    }

    .log-content {
      color: #c9d1d9;
      word-break: break-word;
      white-space: pre-wrap;
      user-select: text;
    }
  }

  .log-info {
    .log-level { color: #58a6ff; }
  }

  .log-warn {
    background: rgba(210, 153, 34, 0.05);
    .log-level { color: #d29922; }
    .log-content { color: #e3b341; }
  }

  .log-error {
    background: rgba(248, 81, 73, 0.06);
    .log-level { color: #f85149; }
    .log-content { color: #ffa198; }
  }

  .log-default {
    .log-level { color: #8b949e; }
  }
}
</style>
