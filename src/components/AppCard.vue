<script setup lang="ts">
import { computed, ref } from 'vue'
import { MoreFilled, Edit, Delete, VideoPlay, SwitchButton, CloseBold, Document, RefreshRight, Link, TrendCharts, CopyDocument, Loading, WarningFilled, CircleCheckFilled, Clock, FolderOpened, InfoFilled } from '@element-plus/icons-vue'
import { ElMessage } from 'element-plus'
import { openUrl } from '@tauri-apps/plugin-opener'
import type { AppInstance, HealthInfo } from '../types/app'
import { useAppStats } from '../composables/useAppStats'
import { openAppWorkDir } from '../utils/openWorkDir'
import AppLogDialog from './AppLogDialog.vue'
import AppInfoDialog from './AppInfoDialog.vue'
import MonitorChart from './MonitorChart.vue'

const props = defineProps<{
  app: AppInstance
  dragging?: boolean
  dropTarget?: boolean
  dropPosition?: 'before' | 'after' | null
  health?: HealthInfo | null
  pendingAction?: 'start' | 'stop' | 'restart' | null
}>()

const emit = defineEmits<{
  start: [id: string]
  stop: [id: string, force: boolean]
  restart: [id: string]
  edit: [app: AppInstance]
  copy: [app: AppInstance]
  delete: [app: AppInstance]
  dragstart: [id: string]
  dragend: []
  dragenter: [id: string, position: 'before' | 'after']
  drop: [id: string]
}>()

const logVisible = ref(false)
const monitorVisible = ref(false)
const infoVisible = ref(false)

const { isStaticServer, cpuText, memoryText, runningDuration, serverUrl, readyState } = useAppStats(
  () => props.app
)

const appTypeText = computed(() => isStaticServer.value ? '静态' : '命令')

const workDir = computed(() => (
  isStaticServer.value
    ? (props.app.config.static_server?.root_dir || '')
    : (props.app.config.work_dir || '')
).trim())

const workDirLabel = computed(() => isStaticServer.value ? '打开文件目录' : '打开工作目录')

const statusDot = computed(() => {
  if (props.app.stopping) return 'closing'
  if (!props.app.running) return 'stopped'
  if (readyState.value === 'timeout') return 'notready'
  if (readyState.value === 'pending') return 'starting'
  return 'running'
})

const nameTitle = computed(() => {
  const desc = props.app.config.description
  return desc ? `${props.app.config.name} · ${desc}` : props.app.config.name
})

const showHealth = computed(() =>
  props.app.running && props.app.config.health_check !== 'None'
)

const healthState = computed(() => {
  if (!props.health || props.health.last_check_at === 0) return 'pending'
  return props.health.healthy ? 'healthy' : 'unhealthy'
})

function formatClock(ts: number) {
  return new Date(ts * 1000).toLocaleTimeString('zh-CN', { hour12: false })
}

const healthTitle = computed(() => {
  const health = props.health
  if (!health || health.last_check_at === 0) return '等待首次健康检查'
  const parts = [health.healthy ? '健康' : `连续失败 ${health.consecutive_failures} 次`]
  parts.push(`最近检查 ${formatClock(health.last_check_at)}`)
  if (health.restarts_last_hour > 0) {
    parts.push(`近 1 小时重启 ${health.restarts_last_hour} 次`)
  }
  return parts.join(' · ')
})

const colorVar = computed(() => ({
  '--accent': props.app.config.color || 'var(--el-color-primary)'
}))

function handleDragOver(event: DragEvent) {
  const el = event.currentTarget as HTMLElement
  const rect = el.getBoundingClientRect()
  const position = event.clientY < rect.top + rect.height / 2 ? 'before' : 'after'
  emit('dragenter', props.app.config.id, position)
}

function handleStop() { emit('stop', props.app.config.id, false) }
function handleForceStop() { emit('stop', props.app.config.id, true) }

async function openInBrowser() {
  const url = serverUrl.value
  if (!url) return
  try {
    await openUrl(url)
  } catch {
    ElMessage.error('打开浏览器失败')
  }
}
</script>

<template>
  <div
    class="app-card"
    :class="{ running: app.running, stopped: !app.running, dragging, 'drop-target': dropTarget, 'drop-before': dropPosition === 'before', 'drop-after': dropPosition === 'after' }"
    :aria-busy="pendingAction ? 'true' : undefined"
    :style="colorVar"
    draggable="true"
    @dragstart="emit('dragstart', app.config.id)"
    @dragend="emit('dragend')"
    @dragenter.prevent="handleDragOver"
    @dragover.prevent="handleDragOver"
    @drop.prevent.stop="emit('drop', app.config.id)"
  >
    <div class="card-accent" />

    <div class="card-row">
      <div class="name-row">
        <span class="dot" :class="statusDot" />
        <span class="app-name" :title="nameTitle">{{ app.config.name }}</span>
        <span class="badge type">{{ appTypeText }}</span>
        <span class="badge group" v-if="app.config.group" :title="app.config.group">{{ app.config.group }}</span>
        <el-tooltip v-if="showHealth" :content="healthTitle" placement="top">
          <span class="health" :class="healthState" :aria-label="healthTitle">
            <el-icon v-if="healthState === 'healthy'"><CircleCheckFilled /></el-icon>
            <el-icon v-else-if="healthState === 'unhealthy'"><WarningFilled /></el-icon>
            <el-icon v-else><Clock /></el-icon>
            <span v-if="health && health.restarts_last_hour > 0" class="health-restarts">↻{{ health.restarts_last_hour }}</span>
          </span>
        </el-tooltip>
      </div>
      <div class="sub-row">
        <template v-if="isStaticServer">
          <span class="sub-item">:{{ app.config.static_server?.port || '-' }}</span>
        </template>
        <template v-else>
          <el-tooltip :content="app.config.command" placement="top">
            <span class="sub-item cmd">{{ app.config.command }}</span>
          </el-tooltip>
        </template>
        <span class="sub-item desc" v-if="app.config.description" :title="app.config.description">{{ app.config.description }}</span>
      </div>
    </div>

    <div class="exit-banner" v-if="!app.running && app.exit_reason" :title="app.exit_reason">
      <el-icon :size="12"><WarningFilled /></el-icon>
      <span>{{ app.exit_reason }}</span>
    </div>

    <div class="card-stats" v-if="app.running">
      <span class="stat" v-if="app.pid">PID <b>{{ app.pid }}</b></span>
      <span class="stat" v-if="app.started_at">{{ runningDuration }}</span>
      <span class="stat" v-if="app.process_info"><span class="stat-k">CPU</span> <b class="cpu">{{ cpuText }}</b></span>
      <span class="stat" v-if="app.process_info"><span class="stat-k">MEM</span> <b class="mem">{{ memoryText }}</b></span>
      <span class="stat" v-if="app.process_info && app.process_info.process_count > 1">×{{ app.process_info.process_count }}</span>
      <span class="stat starting" v-if="readyState === 'pending'">启动中…</span>
      <el-tooltip
        v-else-if="readyState === 'timeout'"
        content="就绪探测超时：进程在运行，但探测一直未通过，请检查探测配置"
        placement="top"
      >
        <span class="stat notready">未就绪</span>
      </el-tooltip>
      <a v-if="serverUrl" class="stat link" @click.prevent="openInBrowser">{{ serverUrl }}</a>
    </div>

    <div class="card-actions">
      <template v-if="pendingAction">
        <span class="pending-text" :class="pendingAction">
          <el-icon class="is-loading"><Loading /></el-icon>
          {{ pendingAction === 'restart' ? '重启中…' : pendingAction === 'start' ? '启动中…' : '停止中…' }}
        </span>
      </template>
      <template v-else-if="!app.running">
        <button type="button" class="btn start" @click="emit('start', app.config.id)">
          <el-icon><VideoPlay /></el-icon> 启动
        </button>
      </template>
      <template v-else-if="app.stopping">
        <span class="closing-text"><el-icon class="is-loading"><Loading /></el-icon> 正在关闭…</span>
      </template>
      <template v-else>
        <button type="button" class="btn stop" @click="handleStop">
          <el-icon><SwitchButton /></el-icon> 停止
        </button>
      </template>

      <span class="grow" />

      <button type="button" class="btn ghost" title="日志" aria-label="日志" @click="logVisible = true">
        <el-icon><Document /></el-icon>
      </button>

      <el-dropdown trigger="click" size="small" :disabled="!!pendingAction">
        <button type="button" class="btn ghost" title="更多操作" aria-label="更多操作">
          <el-icon><MoreFilled /></el-icon>
        </button>
        <template #dropdown>
          <el-dropdown-menu>
            <el-dropdown-item v-if="serverUrl && app.running" @click="openInBrowser">
              <el-icon><Link /></el-icon> 打开
            </el-dropdown-item>
            <el-dropdown-item v-if="workDir" @click="openAppWorkDir(app.config.id)">
              <el-icon><FolderOpened /></el-icon> {{ workDirLabel }}
            </el-dropdown-item>
            <el-dropdown-item v-if="app.running && app.config.app_type === 'Command'" @click="monitorVisible = true">
              <el-icon><TrendCharts /></el-icon> 监控
            </el-dropdown-item>
            <el-dropdown-item v-if="app.running" @click="infoVisible = true">
              <el-icon><InfoFilled /></el-icon> 运行信息
            </el-dropdown-item>
            <el-dropdown-item v-if="app.running" @click="emit('restart', app.config.id)">
              <el-icon><RefreshRight /></el-icon> 重启
            </el-dropdown-item>
            <el-dropdown-item v-if="app.running && !isStaticServer" divided @click="handleForceStop">
              <el-icon><CloseBold /></el-icon> 强制关闭
            </el-dropdown-item>
            <el-dropdown-item divided @click="emit('copy', app)">
              <el-icon><CopyDocument /></el-icon> 复制
            </el-dropdown-item>
            <el-dropdown-item :disabled="app.running" @click="emit('edit', app)">
              <el-icon><Edit /></el-icon> 编辑
            </el-dropdown-item>
            <el-dropdown-item :disabled="app.running" divided @click="emit('delete', app)">
              <el-icon><Delete /></el-icon> 删除
            </el-dropdown-item>
          </el-dropdown-menu>
        </template>
      </el-dropdown>
    </div>
  </div>

  <AppLogDialog v-model:visible="logVisible" :app="app" />
  <AppInfoDialog v-model:visible="infoVisible" :app="app" />
  <MonitorChart v-model:visible="monitorVisible" :app-id="app.config.id" :app-name="app.config.name" />
</template>

<style scoped lang="scss">
.app-card {
  position: relative;
  background: var(--surface-1);
  border-radius: var(--radius-md);
  border: 1px solid var(--border-subtle);
  padding: 9px 10px 8px 13px;
  display: flex;
  flex-direction: column;
  gap: 6px;
  min-height: 147px;
  transition: border-color 0.15s ease, box-shadow 0.15s ease;
  overflow: hidden;
  cursor: grab;

  &:hover {
    border-color: var(--border-strong);
    box-shadow: var(--shadow-sm);
  }

  &:active {
    cursor: grabbing;
  }

  &.dragging {
    opacity: 0.5;
    cursor: grabbing;
  }

  &.drop-target {
    border-color: var(--el-color-primary);
    box-shadow: 0 0 0 2px var(--el-color-primary-light-7);
  }

  &.drop-before {
    box-shadow: inset 0 2px 0 var(--el-color-primary), 0 0 0 2px var(--el-color-primary-light-7);
  }

  &.drop-after {
    box-shadow: inset 0 -2px 0 var(--el-color-primary), 0 0 0 2px var(--el-color-primary-light-7);
  }
}

.card-accent {
  position: absolute;
  top: 0;
  left: 0;
  width: 2px;
  height: 100%;
  background: var(--accent);
  opacity: 0.75;
}

.card-row {
  display: flex;
  flex-direction: column;
  gap: 3px;
  min-width: 0;
}

.name-row {
  display: flex;
  align-items: center;
  gap: 5px;
  min-width: 0;

  .dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    flex-shrink: 0;
    background: var(--text-4);

    &.running {
      background: var(--el-color-success);
      box-shadow: 0 0 4px var(--el-color-success-light-5);
    }

    &.starting,
    &.closing {
      background: var(--el-color-warning);
      box-shadow: 0 0 4px var(--el-color-warning-light-5);
    }

    &.notready {
      background: var(--el-color-danger);
      box-shadow: 0 0 4px var(--el-color-danger-light-5);
    }
  }

  .app-name {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text-1);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    line-height: 1.3;
    min-width: 0;
  }
}

.badge {
  font-size: 10px;
  padding: 0 5px;
  border-radius: var(--radius-xs);
  font-weight: 500;
  line-height: 16px;
  white-space: nowrap;
  flex-shrink: 0;
  color: var(--text-3);
  background: var(--surface-2);
  border: 1px solid var(--border-subtle);

  &.group {
    max-width: 80px;
    overflow: hidden;
    text-overflow: ellipsis;
  }
}

.health {
  display: inline-flex;
  align-items: center;
  gap: 2px;
  flex-shrink: 0;
  font-size: 12px;
  color: var(--text-3);

  &.healthy { color: var(--el-color-success); }
  &.unhealthy { color: var(--el-color-danger); }
  &.pending { color: var(--text-4); }
}

.health-restarts {
  font-size: 10px;
  font-family: var(--font-mono);
  font-variant-numeric: tabular-nums;
  color: var(--el-color-warning-dark-2);
}

.sub-row {
  display: flex;
  gap: 6px;
  align-items: center;
  min-width: 0;
  overflow: hidden;

  .sub-item {
    font-size: 11px;
    color: var(--text-3);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    min-width: 0;

    &.cmd {
      font-family: var(--font-mono);
      background: var(--surface-2);
      padding: 0 4px;
      border-radius: 3px;
      line-height: 16px;
      max-width: 190px;
    }
  }
}

.exit-banner {
  display: flex;
  align-items: center;
  gap: 5px;
  font-size: 11px;
  color: var(--el-color-warning-dark-2);
  padding: 3px 7px;
  background: var(--el-color-warning-light-9);
  border: 1px solid var(--el-color-warning-light-8);
  border-radius: var(--radius-xs);
  line-height: 1.4;
  min-width: 0;

  span {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .el-icon { flex-shrink: 0; }
}

.card-stats {
  display: flex;
  flex-wrap: wrap;
  gap: 4px 10px;
  align-items: center;
  font-size: 11px;
  border-radius: var(--radius-xs);
  padding: 4px 8px;
  background: var(--surface-2);
  border: 1px solid var(--border-subtle);
}

.stat {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  color: var(--text-3);
  white-space: nowrap;

  b {
    color: var(--text-2);
    font-family: var(--font-mono);
    font-weight: 600;
    font-variant-numeric: tabular-nums;

    &.cpu { color: var(--el-color-primary-dark-2); }
    &.mem { color: var(--el-color-warning-dark-2); }
  }

  .stat-k {
    font-size: 10px;
    font-weight: 600;
    letter-spacing: 0.02em;
    color: var(--text-3);
  }

  &.starting { color: var(--el-color-warning-dark-2); }
  &.notready { color: var(--el-color-danger-dark-2); cursor: help; }

  &.link {
    color: var(--el-color-primary);
    text-decoration: none;
    cursor: pointer;
    &:hover { text-decoration: underline; }
  }
}

.card-actions {
  display: flex;
  gap: 3px;
  align-items: center;
  padding-top: 6px;
  border-top: 1px solid var(--border-subtle);
  margin-top: auto;
}

.grow { flex: 1; }

.closing-text {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  font-size: 11px;
  color: var(--el-color-warning-dark-2);
  white-space: nowrap;
}

.pending-text {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  font-size: 11px;
  white-space: nowrap;
  color: var(--el-color-primary-dark-2);

  &.stop { color: var(--el-color-warning-dark-2); }
}

.btn {
  border: none;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 4px;
  height: 26px;
  padding: 0 8px;
  border-radius: var(--radius-xs);
  font-size: 11.5px;
  font-weight: 500;
  font-family: inherit;
  line-height: 1;
  color: var(--text-3);
  background: transparent;
  transition: background 0.15s ease, color 0.15s ease;

  &:hover {
    background: var(--surface-3);
    color: var(--text-1);
  }

  &.start {
    background: var(--el-color-success);
    color: #fff;

    &:hover {
      background: var(--el-color-success-dark-2);
      color: #fff;
    }
  }

  &.stop {
    background: var(--el-color-warning-light-9);
    color: var(--el-color-warning-dark-2);

    &:hover {
      background: var(--el-color-warning-light-8);
      color: var(--el-color-warning-dark-2);
    }
  }

  &.ghost {
    width: 26px;
    padding: 0;
  }
}
</style>
