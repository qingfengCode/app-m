<script setup lang="ts">
import { ref, computed } from 'vue'
import { MoreFilled, VideoPlay, SwitchButton, Document, Loading, WarningFilled, CircleCheckFilled, Clock } from '@element-plus/icons-vue'
import type { AppInstance, HealthInfo } from '../types/app'
import { useAppDisplay, type DropPosition } from '../composables/useAppDisplay'
import { useAppMenu } from '../composables/useAppMenu'
import AppContextMenu from './AppContextMenu.vue'
import AppLogDialog from './AppLogDialog.vue'
import AppInfoDialog from './AppInfoDialog.vue'
import MonitorChart from './MonitorChart.vue'

const props = defineProps<{
  app: AppInstance
  dragging?: boolean
  dropTarget?: boolean
  dropPosition?: DropPosition | null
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
  dragenter: [id: string, position: DropPosition]
  drop: [id: string]
}>()

const logVisible = ref(false)
const monitorVisible = ref(false)
const infoVisible = ref(false)

const {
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
} = useAppDisplay(
  () => props.app,
  () => props.health,
  (id, position) => emit('dragenter', id, position)
)

/** 「命令 / 目录」一列：命令应用显示启动命令，静态服务器显示端口与根目录 */
const displayCommand = computed(() => {
  if (isStaticServer.value) {
    return `:${props.app.config.static_server?.port || '-'} ${props.app.config.static_server?.root_dir || ''}`
  }
  return props.app.config.command
})

function handleStop() { emit('stop', props.app.config.id, false) }
function handleForceStop() { emit('stop', props.app.config.id, true) }

const rootRef = ref<HTMLElement | null>(null)
const contextMenuRef = ref<InstanceType<typeof AppContextMenu> | null>(null)
const contextMenuVisible = ref(false)

const { menuItems } = useAppMenu(
  () => props.app,
  () => props.pendingAction,
  { isStaticServer, serverUrl, workDir, workDirLabel, openInBrowser },
  {
    start: () => emit('start', props.app.config.id),
    stop: (force) => { if (force) handleForceStop(); else handleStop() },
    restart: () => emit('restart', props.app.config.id),
    edit: () => emit('edit', props.app),
    copy: () => emit('copy', props.app),
    remove: () => emit('delete', props.app),
    logs: () => { logVisible.value = true },
    monitor: () => { monitorVisible.value = true },
    info: () => { infoVisible.value = true }
  }
)

function handleContextMenu(event: MouseEvent) {
  event.preventDefault()
  if (props.dragging) return
  void contextMenuRef.value?.open(event.clientX, event.clientY)
}

function handleContextMenuKeydown(event: KeyboardEvent) {
  if (event.key !== 'ContextMenu' && !(event.shiftKey && event.key === 'F10')) return
  event.preventDefault()
  if (props.dragging) return
  const rect = rootRef.value?.getBoundingClientRect()
  if (rect) void contextMenuRef.value?.open(rect.left + 16, rect.top + 20)
}

function handleDropdownVisibleChange(open: boolean) {
  if (open) contextMenuRef.value?.close(false)
}
</script>

<template>
  <div
    ref="rootRef"
    class="list-item"
    :class="{ running: app.running, stopped: !app.running, dragging, 'context-open': contextMenuVisible, 'drop-target': dropTarget, 'drop-before': dropPosition === 'before', 'drop-after': dropPosition === 'after' }"
    :aria-busy="pendingAction ? 'true' : undefined"
    draggable="true"
    @dragstart="emit('dragstart', app.config.id)"
    @dragend="emit('dragend')"
    @dragenter.prevent="handleDragOver"
    @dragover.prevent="handleDragOver"
    @drop.prevent.stop="emit('drop', app.config.id)"
    @contextmenu.prevent.stop="handleContextMenu"
    @keydown="handleContextMenuKeydown"
  >
    <span class="dot" :class="statusDot" />

    <div class="col-identity">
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
      <el-tooltip v-if="!app.running && app.exit_reason" :content="app.exit_reason" placement="top">
        <el-icon class="warn-icon"><WarningFilled /></el-icon>
      </el-tooltip>
    </div>

    <div class="col-cmd" :title="displayCommand">
      {{ displayCommand }}
    </div>

    <div class="col-stats">
      <template v-if="app.running">
        <span class="metric metric-pid" v-if="app.pid">PID <b>{{ app.pid }}</b></span>
        <span class="metric">{{ runningDuration }}</span>
        <span class="metric"><span class="metric-k">CPU</span><b class="cpu">{{ cpuText }}</b></span>
        <span class="metric"><span class="metric-k">MEM</span><b class="mem">{{ memoryText }}</b></span>
        <span class="metric" v-if="app.process_info && app.process_info.process_count > 1">×{{ app.process_info.process_count }}</span>
        <span class="metric starting" v-if="readyState === 'pending'">启动中…</span>
        <el-tooltip
          v-else-if="readyState === 'timeout'"
          content="就绪探测超时：进程在运行，但探测一直未通过，请检查探测配置"
          placement="top"
        >
          <span class="metric notready">未就绪</span>
        </el-tooltip>
      </template>
      <span class="metric muted" v-else>已停止</span>
    </div>

    <div class="col-actions">
      <template v-if="pendingAction">
        <span class="pending-text" :class="pendingAction">
          <el-icon class="is-loading"><Loading /></el-icon>
          {{ pendingAction === 'restart' ? '重启中…' : pendingAction === 'start' ? '启动中…' : '停止中…' }}
        </span>
      </template>
      <template v-else-if="!app.running">
        <button type="button" class="btn start" title="启动" aria-label="启动" @click="emit('start', app.config.id)">
          <el-icon><VideoPlay /></el-icon><span>启动</span>
        </button>
      </template>
      <template v-else-if="app.stopping">
        <span class="closing-text" title="正在关闭…"><el-icon class="is-loading"><Loading /></el-icon></span>
      </template>
      <template v-else>
        <button type="button" class="btn stop" title="停止" aria-label="停止" @click="handleStop">
          <el-icon><SwitchButton /></el-icon><span>停止</span>
        </button>
      </template>

      <button type="button" class="btn ghost" title="日志" aria-label="日志" @click="logVisible = true">
        <el-icon><Document /></el-icon>
      </button>

      <el-dropdown trigger="click" size="small" @visible-change="handleDropdownVisibleChange">
        <button type="button" class="btn ghost" title="更多操作" aria-label="更多操作">
          <el-icon><MoreFilled /></el-icon>
        </button>
        <template #dropdown>
          <el-dropdown-menu>
            <el-dropdown-item
              v-for="item in menuItems"
              :key="item.key"
              :divided="item.divided"
              :disabled="item.disabled"
              :class="{ 'danger-menu-item': item.danger }"
              :title="item.title"
              @click="item.action"
            >
              <el-icon v-if="item.icon"><component :is="item.icon" /></el-icon> {{ item.label }}
            </el-dropdown-item>
          </el-dropdown-menu>
        </template>
      </el-dropdown>
    </div>
  </div>

  <AppContextMenu
    ref="contextMenuRef"
    v-model:visible="contextMenuVisible"
    :items="menuItems"
    :aria-label="`${app.config.name} 操作菜单`"
  />
  <AppLogDialog v-model:visible="logVisible" :app="app" />
  <AppInfoDialog v-model:visible="infoVisible" :app="app" />
  <MonitorChart v-model:visible="monitorVisible" :app-id="app.config.id" :app-name="app.config.name" />
</template>

<style scoped lang="scss">
.list-item {
  display: grid;
  grid-template-columns: var(--list-grid, 8px minmax(150px, 1.1fr) minmax(150px, 1.7fr) minmax(220px, 1.3fr) 112px);
  align-items: center;
  gap: 12px;
  min-height: 38px;
  padding: 0 10px;
  background: var(--surface-1);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);
  cursor: grab;
  transition: background 0.15s ease, border-color 0.15s ease, box-shadow 0.15s ease;

  &:hover {
    background: var(--surface-2);
    border-color: var(--border-strong);
  }

  &:active {
    cursor: grabbing;
  }

  &.context-open {
    background: var(--surface-2);
    border-color: var(--el-color-primary);
    box-shadow: 0 0 0 2px var(--el-color-primary-light-8);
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

  &.starting {
    background: var(--el-color-warning);
    box-shadow: 0 0 4px var(--el-color-warning-light-5);
  }

  &.notready {
    background: var(--el-color-danger);
    box-shadow: 0 0 4px var(--el-color-danger-light-5);
  }

  &.closing {
    background: var(--el-color-warning);
    box-shadow: 0 0 4px var(--el-color-warning-light-5);
  }
}

.col-identity {
  display: flex;
  align-items: center;
  gap: 5px;
  min-width: 0;
}

.app-name {
  font-size: 12.5px;
  font-weight: 600;
  color: var(--text-1);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  min-width: 0;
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

.warn-icon {
  color: var(--el-color-warning);
  font-size: 13px;
  flex-shrink: 0;
}

.col-cmd {
  font-size: 11px;
  font-family: var(--font-mono);
  color: var(--text-3);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  min-width: 0;
}

.col-stats {
  display: flex;
  align-items: center;
  gap: 10px;
  min-width: 0;
  overflow: hidden;
  font-size: 11px;
  color: var(--text-3);
  white-space: nowrap;
}

.metric {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  flex-shrink: 0;

  b {
    font-family: var(--font-mono);
    font-weight: 600;
    font-variant-numeric: tabular-nums;
    color: var(--text-2);

    &.cpu { color: var(--el-color-primary-dark-2); }
    &.mem { color: var(--el-color-warning-dark-2); }
  }

  .metric-k {
    font-size: 10px;
    font-weight: 600;
    letter-spacing: 0.02em;
    color: var(--text-3);
  }

  &.muted { color: var(--text-4); }
  &.starting { color: var(--el-color-warning-dark-2); }
  &.notready { color: var(--el-color-danger-dark-2); cursor: help; }
}

.col-actions {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 2px;
}

.closing-text {
  width: 26px;
  height: 26px;
  display: flex;
  align-items: center;
  justify-content: center;
  color: var(--el-color-warning);
  flex-shrink: 0;
}

.pending-text {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  font-size: 11px;
  white-space: nowrap;
  color: var(--el-color-primary-dark-2);

  &.stop { color: var(--el-color-warning-dark-2); }
}

.btn {
  border: none;
  background: transparent;
  cursor: pointer;
  height: 26px;
  min-width: 26px;
  padding: 0 6px;
  border-radius: var(--radius-xs);
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 4px;
  color: var(--text-3);
  font-size: 11.5px;
  font-weight: 500;
  font-family: inherit;
  line-height: 1;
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

.danger-menu-item:not(.is-disabled),
.danger-menu-item:not(.is-disabled):hover {
  color: var(--el-color-danger);
}

.danger-menu-item:not(.is-disabled):hover {
  background-color: var(--el-color-danger-light-9);
}

@media (max-width: 1000px) {
  .col-cmd {
    display: none;
  }
}

@media (max-width: 900px) {
  .metric-pid {
    display: none;
  }

  .badge.group {
    display: none;
  }
}
</style>
