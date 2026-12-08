<script setup lang="ts">
import { ref, computed, watch, nextTick, onUnmounted } from 'vue'
import { invoke } from '@tauri-apps/api/core'

defineOptions({ name: 'MonitorChart' })
import { ElMessage } from 'element-plus'
import type { CommandResult, MetricPoint } from '../types/app'

type TabKey = 'cpu' | 'mem' | 'net'
type TimeRange = 3600 | 1800 | 600

interface ChartPalette {
  bg: string
  grid: string
  axis: string
  cpu: string
  mem: string
  netIn: string
  netOut: string
  fillCpu: string
  fillMem: string
  fillIn: string
  fillOut: string
}

const props = defineProps<{
  visible: boolean
  appId: string
  appName: string
}>()

const emit = defineEmits<{
  'update:visible': [val: boolean]
}>()

// 第三项是进程 I/O（系统的 ReadTransferCount / WriteTransferCount，含文件、网络与设备 I/O）。
// IO 计数器分不出其中的网络部分，标成「网络」会误导排查，按实际口径叫 I/O。
// 三个指标都是整棵进程树的合计，口径不直观，悬停时说明
const chartTabs: { key: TabKey; label: string; hint: string }[] = [
  {
    key: 'cpu',
    label: 'CPU',
    hint: '整棵进程树的 CPU 占用合计。100% 表示占满一个核，多核机器上可以超过 100%'
  },
  { key: 'mem', label: '内存', hint: '整棵进程树的物理内存占用合计' },
  {
    key: 'net',
    label: 'I/O',
    hint: '整棵进程树的 I/O 读取 / 写入速率，包含文件、网络与设备 I/O，不只是网络流量'
  }
]

const timeRanges: { value: TimeRange; label: string }[] = [
  { value: 3600, label: '1 小时' },
  { value: 1800, label: '30 分钟' },
  { value: 600, label: '10 分钟' }
]

const metrics = ref<MetricPoint[]>([])
const canvasRef = ref<HTMLCanvasElement>()
const monitoringOn = ref(true)
const timeRange = ref<TimeRange>(3600)
const activeTab = ref<TabKey>('cpu')
let fetchTimer: ReturnType<typeof setInterval> | null = null
let resizeObserver: ResizeObserver | null = null
let themeObserver: MutationObserver | null = null

function observeTheme() {
  themeObserver?.disconnect()
  themeObserver = new MutationObserver(() => {
    if (props.visible) drawChart()
  })
  themeObserver.observe(document.documentElement, { attributes: true, attributeFilter: ['class'] })
}

const rangeLabel = computed(() =>
  timeRanges.find(r => r.value === timeRange.value)?.label ?? '1 小时'
)

function selectTab(tab: TabKey) {
  activeTab.value = tab
}

function selectRange(range: TimeRange) {
  timeRange.value = range
}

async function fetchMonitoringState() {
  try {
    const res = await invoke<CommandResult<boolean>>('get_monitoring')
    if (res.code === 0 && res.data !== null) {
      monitoringOn.value = res.data
    }
  } catch (e) {
    console.error('获取监控状态失败', e)
  }
}

async function toggleMonitoring(val: string | number | boolean) {
  const enabled = !!val
  try {
    await invoke<CommandResult<boolean>>('toggle_monitoring', { enabled })
    monitoringOn.value = enabled
    if (!enabled) {
      metrics.value = []
      drawChart()
    }
  } catch {
    monitoringOn.value = !enabled
    ElMessage.error('切换监控失败')
  }
}

async function fetchMetrics() {
  if (!props.appId || !props.visible) return
  try {
    const res = await invoke<CommandResult<MetricPoint[]>>('get_metrics', { id: props.appId })
    if (res.code === 0 && res.data) {
      const now = Math.floor(Date.now() / 1000)
      const cutoff = now - timeRange.value
      metrics.value = res.data.filter(p => p.ts >= cutoff)
      drawChart()
    }
  } catch (e) {
    console.error('获取监控数据失败', e)
  }
}

function formatBytes(v: number): string {
  if (v >= 1024 * 1024 * 1024) return `${(v / 1024 / 1024 / 1024).toFixed(1)}G`
  if (v >= 1024 * 1024) return `${(v / 1024 / 1024).toFixed(1)}M`
  return `${(v / 1024).toFixed(0)}K`
}

function formatRate(v: number): string {
  if (v >= 1024 * 1024) return `${(v / 1024 / 1024).toFixed(1)}MB/s`
  if (v >= 1024) return `${(v / 1024).toFixed(1)}KB/s`
  return `${v.toFixed(0)}B/s`
}

function niceMax(value: number): number {
  if (!Number.isFinite(value) || value <= 0) return 10
  const exponent = Math.floor(Math.log10(value))
  const base = Math.pow(10, exponent)
  const n = value / base
  const step = n <= 1 ? 1 : n <= 2 ? 2 : n <= 5 ? 5 : 10
  return step * base
}

function readPalette(): ChartPalette {
  const styles = getComputedStyle(document.documentElement)
  const read = (name: string, fallback: string) =>
    styles.getPropertyValue(name).trim() || fallback

  return {
    bg: read('--chart-bg', '#ffffff'),
    grid: read('--chart-grid', 'rgba(21, 24, 29, 0.07)'),
    axis: read('--chart-axis', '#8b929e'),
    cpu: read('--chart-cpu', '#2563eb'),
    mem: read('--chart-mem', '#d97706'),
    netIn: read('--chart-in', '#16a34a'),
    netOut: read('--chart-out', '#d97706'),
    fillCpu: read('--chart-fill-cpu', 'rgba(37, 99, 235, 0.08)'),
    fillMem: read('--chart-fill-mem', 'rgba(217, 119, 6, 0.08)'),
    fillIn: read('--chart-fill-in', 'rgba(22, 163, 74, 0.08)'),
    fillOut: read('--chart-fill-out', 'rgba(217, 119, 6, 0.06)')
  }
}

function drawChart() {
  const canvas = canvasRef.value
  if (!canvas) return
  const ctx = canvas.getContext('2d')
  if (!ctx) return

  const dpr = window.devicePixelRatio || 1
  const rect = canvas.getBoundingClientRect()
  if (rect.width === 0 || rect.height === 0) return
  canvas.width = rect.width * dpr
  canvas.height = rect.height * dpr
  ctx.scale(dpr, dpr)

  const W = rect.width
  const H = rect.height
  const padL = 56
  const padR = 16
  const padT = 16
  const padB = 30
  const chartW = W - padL - padR
  const chartH = H - padT - padB
  const palette = readPalette()
  const font = '"Segoe UI", "Microsoft YaHei UI", sans-serif'

  ctx.clearRect(0, 0, W, H)
  ctx.fillStyle = palette.bg
  ctx.fillRect(0, 0, W, H)

  ctx.strokeStyle = palette.grid
  ctx.lineWidth = 1
  for (let i = 0; i <= 4; i++) {
    const y = padT + (chartH / 4) * i
    ctx.beginPath()
    ctx.moveTo(padL, y)
    ctx.lineTo(padL + chartW, y)
    ctx.stroke()
  }

  if (metrics.value.length < 2) {
    ctx.fillStyle = palette.axis
    ctx.font = `12px ${font}`
    ctx.textAlign = 'center'
    ctx.fillText('暂无监控数据', W / 2, H / 2)
    return
  }

  const data = metrics.value
  const now = Math.floor(Date.now() / 1000)
  const rangeStart = now - timeRange.value

  const scaleX = (ts: number) => padL + ((ts - rangeStart) / timeRange.value) * chartW
  const bottomY = padT + chartH

  if (activeTab.value === 'cpu') {
    const maxVal = niceMax(Math.max(10, ...data.map(p => p.cpu)))
    const scaleY = (v: number) => padT + chartH - (v / maxVal) * chartH
    drawLine(ctx, data, scaleX, scaleY, palette.cpu, palette.fillCpu, (p) => p.cpu, bottomY)
    drawAxesLabels(ctx, padL, padT, chartH, maxVal, (v) => `${v.toFixed(0)}%`, palette.axis, font)
  } else if (activeTab.value === 'mem') {
    const maxVal = niceMax(Math.max(10 * 1024 * 1024, ...data.map(p => p.mem)))
    const scaleY = (v: number) => padT + chartH - (v / maxVal) * chartH
    drawLine(ctx, data, scaleX, scaleY, palette.mem, palette.fillMem, (p) => p.mem, bottomY)
    drawAxesLabels(ctx, padL, padT, chartH, maxVal, formatBytes, palette.axis, font)
  } else {
    const maxVal = niceMax(Math.max(1024, data.reduce((acc, p) => Math.max(acc, p.net_in, p.net_out), 0)))
    const scaleY = (v: number) => padT + chartH - (v / maxVal) * chartH
    drawLine(ctx, data, scaleX, scaleY, palette.netIn, palette.fillIn, (p) => p.net_in, bottomY)
    drawLine(ctx, data, scaleX, scaleY, palette.netOut, palette.fillOut, (p) => p.net_out, bottomY)
    drawAxesLabels(ctx, padL, padT, chartH, maxVal, formatRate, palette.axis, font)

    ctx.font = `11px ${font}`
    ctx.textAlign = 'right'
    ctx.fillStyle = palette.netIn
    ctx.fillText('— 读取', W - padR, padT + 12)
    ctx.fillStyle = palette.netOut
    ctx.fillText('— 写入', W - padR, padT + 26)
  }

  const timeLabels = timeRange.value === 600 ? 5 : 6
  const step = timeRange.value / timeLabels
  ctx.fillStyle = palette.axis
  ctx.font = `10px ${font}`
  ctx.textAlign = 'center'
  for (let i = 0; i <= timeLabels; i++) {
    const ts = rangeStart + step * i
    const x = scaleX(ts)
    const mins = Math.round((now - ts) / 60)
    const label = mins === 0 ? '现在' : `-${mins}m`
    ctx.fillText(label, x, padT + chartH + 18)
  }
}

function drawLine(
  ctx: CanvasRenderingContext2D,
  data: MetricPoint[],
  scaleX: (ts: number) => number,
  scaleY: (v: number) => number,
  color: string,
  fillColor: string,
  getValue: (p: MetricPoint) => number,
  bottomY: number
) {
  if (data.length < 2) return
  ctx.beginPath()
  ctx.moveTo(scaleX(data[0].ts), scaleY(getValue(data[0])))
  for (let i = 1; i < data.length; i++) {
    ctx.lineTo(scaleX(data[i].ts), scaleY(getValue(data[i])))
  }
  ctx.strokeStyle = color
  ctx.lineWidth = 1.5
  ctx.stroke()

  ctx.lineTo(scaleX(data[data.length - 1].ts), bottomY)
  ctx.lineTo(scaleX(data[0].ts), bottomY)
  ctx.closePath()
  ctx.fillStyle = fillColor
  ctx.fill()
}

function drawAxesLabels(
  ctx: CanvasRenderingContext2D,
  padL: number,
  padT: number,
  chartH: number,
  maxVal: number,
  fmt: (v: number) => string,
  color: string,
  font: string
) {
  ctx.font = `10px ${font}`
  ctx.textAlign = 'right'
  for (let i = 0; i <= 4; i++) {
    const y = padT + (chartH / 4) * i
    const val = maxVal - (maxVal / 4) * i
    ctx.fillStyle = color
    ctx.fillText(fmt(val), padL - 6, y + 3)
  }
}

function observeCanvas() {
  resizeObserver?.disconnect()
  const parent = canvasRef.value?.parentElement
  if (!parent) return
  resizeObserver = new ResizeObserver(() => drawChart())
  resizeObserver.observe(parent)
}

watch(() => props.visible, async (val) => {
  if (val) {
    // 先装定时器再 await：若在 await 期间被关闭，
    // false 分支才能把它清掉，否则会残留一个永不停止的轮询
    if (fetchTimer) clearInterval(fetchTimer)
    fetchTimer = setInterval(fetchMetrics, 3000)
    await fetchMonitoringState()
    await fetchMetrics()
    if (!props.visible) {
      clearInterval(fetchTimer)
      fetchTimer = null
      return
    }
    await nextTick()
    observeCanvas()
    observeTheme()
    drawChart()
  } else {
    if (fetchTimer) {
      clearInterval(fetchTimer)
      fetchTimer = null
    }
    resizeObserver?.disconnect()
    resizeObserver = null
    themeObserver?.disconnect()
    themeObserver = null
  }
})

watch(timeRange, () => {
  fetchMetrics()
})

watch(activeTab, () => {
  drawChart()
})

onUnmounted(() => {
  if (fetchTimer) {
    clearInterval(fetchTimer)
    fetchTimer = null
  }
  resizeObserver?.disconnect()
  resizeObserver = null
  themeObserver?.disconnect()
  themeObserver = null
})

function handleClose() {
  emit('update:visible', false)
}
</script>

<template>
  <el-dialog
    :model-value="visible"
    :title="`监控 · ${appName}`"
    class="app-dialog dialog-flex monitor-dialog"
    width="760px"
    @close="handleClose"
    destroy-on-close
  >
    <div class="monitor-toolbar">
      <div class="segmented chart-tabs" role="tablist" aria-label="监控指标">
        <el-tooltip v-for="tab in chartTabs" :key="tab.key" :content="tab.hint" placement="top">
          <button
            type="button"
            :class="{ active: activeTab === tab.key }"
            role="tab"
            :aria-selected="activeTab === tab.key"
            @click="selectTab(tab.key)"
          >
            {{ tab.label }}
          </button>
        </el-tooltip>
      </div>

      <div class="toolbar-right">
        <div class="global-toggle">
          <el-tooltip
            content="所有应用的采集开关（关闭后全部应用停止采样并清空历史）"
            placement="top"
          >
            <span class="toolbar-label">采集</span>
          </el-tooltip>
          <el-switch v-model="monitoringOn" @change="toggleMonitoring" size="small" />
        </div>

        <div class="segmented range-filter" role="group" aria-label="时间范围">
          <button
            v-for="range in timeRanges"
            :key="range.value"
            type="button"
            :class="{ active: timeRange === range.value }"
            :aria-pressed="timeRange === range.value"
            @click="selectRange(range.value)"
          >
            {{ range.label }}
          </button>
        </div>
      </div>
    </div>

    <div class="chart-wrapper">
      <canvas ref="canvasRef" class="chart-canvas" />
    </div>

    <div class="chart-summary">
      <template v-if="metrics.length > 0">
        <span class="summary-item">最近 {{ rangeLabel }}</span>
        <template v-if="activeTab === 'cpu'">
          <span class="summary-item">最新 CPU <b class="cpu">{{ metrics[metrics.length - 1].cpu.toFixed(2) }}%</b></span>
        </template>
        <template v-else-if="activeTab === 'mem'">
          <span class="summary-item">最新内存 <b class="mem">{{ formatBytes(metrics[metrics.length - 1].mem) }}</b></span>
        </template>
        <template v-else>
          <span class="summary-item">读取 <b class="in">{{ formatRate(metrics[metrics.length - 1].net_in) }}</b></span>
          <span class="summary-item">写入 <b class="out">{{ formatRate(metrics[metrics.length - 1].net_out) }}</b></span>
        </template>
      </template>
      <span v-else class="summary-item muted">暂无采样数据</span>
    </div>

    <template #footer>
      <el-button @click="handleClose">关闭</el-button>
    </template>
  </el-dialog>
</template>

<style scoped lang="scss">
.monitor-toolbar {
  flex-shrink: 0;
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 10px;
  margin-bottom: 10px;

  .toolbar-right {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .global-toggle {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .toolbar-label {
    font-size: 11.5px;
    color: var(--text-3);
    cursor: default;
  }
}

.chart-wrapper {
  flex: 1;
  min-height: 220px;
  border-radius: var(--radius-sm);
  overflow: hidden;
  border: 1px solid var(--border-subtle);
  background: var(--chart-bg);
}

.chart-canvas {
  display: block;
  width: 100%;
  height: 100%;
}

.chart-summary {
  flex-shrink: 0;
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px 16px;
  margin-top: 9px;
  padding: 0 2px;
  font-size: 11.5px;
  color: var(--text-3);

  .summary-item {
    white-space: nowrap;
  }

  b {
    font-family: var(--font-mono);
    font-weight: 600;
    font-variant-numeric: tabular-nums;
    color: var(--text-2);

    &.cpu { color: var(--el-color-primary-dark-2); }
    &.mem { color: var(--el-color-warning-dark-2); }
    &.in { color: var(--el-color-success-dark-2); }
    &.out { color: var(--el-color-warning-dark-2); }
  }

  .muted { color: var(--text-4); }
}

@media (max-width: 700px) {
  .monitor-toolbar {
    flex-wrap: wrap;
  }
}
</style>
