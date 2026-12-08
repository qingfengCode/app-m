<script setup lang="ts">
import { computed, ref, watch, onUnmounted } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { ElMessage } from 'element-plus'
import { openUrl } from '@tauri-apps/plugin-opener'
import { WarningFilled } from '@element-plus/icons-vue'
import type { AppInstance, AppRuntimeInfo, CommandResult } from '../types/app'
import { formatDuration, formatCpuPercent, formatMemoryMb } from '../composables/useAppStats'

const props = defineProps<{
  visible: boolean
  app: AppInstance | null
}>()

const emit = defineEmits<{
  'update:visible': [val: boolean]
}>()

const info = ref<AppRuntimeInfo | null>(null)
const loading = ref(false)
const errorMsg = ref('')

const isStaticServer = computed(() => props.app?.config.app_type === 'StaticServer')

const envEntries = computed(() => {
  const env = props.app?.config.env_vars
  return env ? Object.entries(env) : []
})

async function fetchInfo(showLoading = false) {
  if (!props.app) return
  if (showLoading) loading.value = true
  try {
    const res = await invoke<CommandResult<AppRuntimeInfo>>('get_app_runtime_info', {
      id: props.app.config.id
    })
    if (res.code === 0 && res.data) {
      info.value = res.data
      errorMsg.value = ''
    } else {
      // 应用已停止 / 正在重启：展示原因，但轮询不能停——否则应用被自动重启拉起来之后，
      // 弹窗会永远停在「应用未运行」。应用被删除时整行连同弹窗一起卸载，轮询在 onUnmounted 里清
      info.value = null
      errorMsg.value = res.msg || '获取运行信息失败'
    }
  } catch (e) {
    console.error('获取运行信息失败', e)
    info.value = null
    errorMsg.value = '获取运行信息失败'
  } finally {
    if (showLoading) loading.value = false
  }
}

async function openPort(port: number) {
  try {
    await openUrl(`http://localhost:${port}`)
  } catch {
    ElMessage.error('打开浏览器失败')
  }
}

async function copyPort(port: number) {
  const text = `localhost:${port}`
  try {
    await navigator.clipboard.writeText(text)
    ElMessage.success(`已复制 ${text}`)
  } catch {
    ElMessage.error('复制失败')
  }
}

let infoTimer: ReturnType<typeof setInterval> | null = null

function stopTimer() {
  if (infoTimer) {
    clearInterval(infoTimer)
    infoTimer = null
  }
}

function startTimer() {
  stopTimer()
  infoTimer = setInterval(() => fetchInfo(), 3000)
}

watch(() => props.visible, (val) => {
  if (val) {
    info.value = null
    errorMsg.value = ''
    fetchInfo(true)
    startTimer()
  } else {
    stopTimer()
  }
})

// 组件可能在不关闭弹窗的情况下被卸载（例如应用退出后卡片被状态筛选过滤掉），
// 这里必须兜底清理，否则 3 秒一次的轮询会一直跑下去
onUnmounted(stopTimer)

function handleClose() {
  emit('update:visible', false)
}
</script>

<template>
  <el-dialog
    :model-value="visible"
    :title="`运行信息 · ${app?.config.name || ''}`"
    class="app-dialog dialog-flex info-dialog"
    width="760px"
    @close="handleClose"
    destroy-on-close
  >
    <div class="info-body" v-loading="loading">
      <div v-if="errorMsg" class="info-error">
        <el-icon><WarningFilled /></el-icon>
        <span>{{ errorMsg }}</span>
      </div>

      <template v-else-if="app">
        <section class="info-section">
          <div class="section-head">
            <h4>概览</h4>
            <span class="refresh-hint">每 3 秒自动刷新</span>
          </div>
          <div class="info-grid">
            <div class="info-item">
              <span class="k">PID</span>
              <span class="v tnum">{{ app.pid ?? '-' }}</span>
            </div>
            <div class="info-item">
              <span class="k">运行时长</span>
              <span class="v tnum">{{ app.started_at ? formatDuration(app.started_at) : '-' }}</span>
            </div>
            <div class="info-item">
              <span class="k">CPU</span>
              <span class="v tnum">{{ app.process_info ? formatCpuPercent(app.process_info.cpu_usage) : '-' }}</span>
            </div>
            <div class="info-item">
              <span class="k">内存</span>
              <span class="v tnum">{{ app.process_info ? formatMemoryMb(app.process_info.memory_mb) : '-' }}</span>
            </div>
            <div class="info-item" v-if="app.process_info && app.process_info.process_count > 0">
              <span class="k">进程数</span>
              <span class="v tnum">{{ app.process_info.process_count }}</span>
            </div>
          </div>

          <div class="config-grid">
            <template v-if="isStaticServer">
              <div class="cfg-item">
                <span class="k">根目录</span>
                <span class="v mono" :title="app.config.static_server?.root_dir">{{ app.config.static_server?.root_dir || '-' }}</span>
              </div>
              <div class="cfg-item">
                <span class="k">端口</span>
                <span class="v tnum">{{ app.config.static_server?.port ?? '-' }}</span>
              </div>
              <div class="cfg-item">
                <span class="k">局域网访问</span>
                <span class="v">{{ app.config.static_server?.allow_lan ? '已开启（0.0.0.0）' : '未开启（仅本机）' }}</span>
              </div>
              <div class="cfg-item" v-if="app.config.static_server?.spa_mode">
                <span class="k">SPA 模式</span>
                <span class="v">已开启</span>
              </div>
            </template>
            <template v-else>
              <div class="cfg-item">
                <span class="k">启动命令</span>
                <span class="v mono" :title="app.config.command">{{ app.config.command }}</span>
              </div>
              <div class="cfg-item">
                <span class="k">工作目录</span>
                <span class="v mono" :title="app.config.work_dir || undefined">{{ app.config.work_dir || '默认' }}</span>
              </div>
            </template>
          </div>

          <div class="env-block" v-if="envEntries.length">
            <div class="env-title">环境变量</div>
            <div class="env-list">
              <div v-for="[k, v] in envEntries" :key="k" class="env-line">{{ k }}={{ v }}</div>
            </div>
          </div>
        </section>

        <section class="info-section">
          <div class="section-head">
            <h4>监听端口</h4>
            <span class="count tnum" v-if="info">{{ info.ports.length }}</span>
          </div>
          <el-table
            v-if="info"
            :data="info.ports"
            size="small"
            class="app-table"
            empty-text="未发现监听端口"
          >
            <el-table-column prop="protocol" label="协议" width="70" />
            <el-table-column prop="local_addr" label="本地地址" min-width="150" class-name="cell-num" />
            <el-table-column prop="port" label="端口" width="80" class-name="cell-num" />
            <el-table-column prop="pid" label="PID" width="80" class-name="cell-num" />
            <el-table-column prop="process_name" label="进程名" min-width="110" show-overflow-tooltip />
            <el-table-column label="操作" width="110" align="center">
              <template #default="{ row }">
                <el-button
                  v-if="row.protocol.startsWith('TCP')"
                  link
                  type="primary"
                  size="small"
                  @click="openPort(row.port)"
                >打开</el-button>
                <el-button link size="small" @click="copyPort(row.port)">复制</el-button>
              </template>
            </el-table-column>
          </el-table>
        </section>

        <section class="info-section">
          <div class="section-head">
            <h4>进程树</h4>
            <span class="count tnum" v-if="info">{{ info.processes.length }}</span>
          </div>
          <el-table
            v-if="info"
            :data="info.processes"
            size="small"
            class="app-table"
            :empty-text="isStaticServer ? '静态服务器运行在 App-M 进程内，无子进程' : '暂无进程信息'"
          >
            <el-table-column prop="pid" label="PID" width="90" class-name="cell-num" />
            <el-table-column prop="name" label="进程名" min-width="160" show-overflow-tooltip />
            <el-table-column prop="cpu_usage" label="CPU" width="90" align="right">
              <template #default="{ row }">{{ formatCpuPercent(row.cpu_usage) }}</template>
            </el-table-column>
            <el-table-column prop="memory_mb" label="内存" width="100" align="right" class-name="cell-num">
              <template #default="{ row }">{{ formatMemoryMb(row.memory_mb) }}</template>
            </el-table-column>
          </el-table>
        </section>

        <section class="info-section">
          <div class="section-head">
            <h4>TCP 连接统计</h4>
          </div>
          <div class="conn-list" v-if="info && info.connections.length">
            <span v-for="c in info.connections" :key="c.state" class="conn-tag">
              <span class="conn-state">{{ c.state }}</span>
              <span class="conn-count tnum">×{{ c.count }}</span>
            </span>
          </div>
          <div v-else-if="info" class="section-empty">无活动连接</div>
        </section>
      </template>
    </div>

    <template #footer>
      <el-button @click="handleClose">关闭</el-button>
    </template>
  </el-dialog>
</template>

<style scoped lang="scss">
.info-body {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 14px;
}

.info-error {
  flex: 1;
  min-height: 200px;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 8px;
  color: var(--text-4);
  font-size: 12.5px;

  .el-icon {
    color: var(--el-color-warning);
  }
}

.info-section {
  flex-shrink: 0;
}

.section-head {
  display: flex;
  align-items: baseline;
  gap: 8px;
  margin-bottom: 8px;

  h4 {
    margin: 0;
    font-size: 12px;
    font-weight: 600;
    color: var(--text-2);
    letter-spacing: 0.02em;
  }

  .count {
    font-size: 10.5px;
    color: var(--text-4);
  }

  .refresh-hint {
    margin-left: auto;
    font-size: 10.5px;
    color: var(--text-4);
  }
}

.info-grid {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;

  .info-item {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 3px 8px;
    background: var(--surface-2);
    border: 1px solid var(--border-subtle);
    border-radius: var(--radius-sm);
    font-size: 11px;

    .k {
      color: var(--text-4);
    }

    .v {
      font-family: var(--font-mono);
      font-variant-numeric: tabular-nums;
      color: var(--text-1);
    }
  }
}

.config-grid {
  margin-top: 8px;
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 8px 10px;
  background: var(--surface-2);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);

  .cfg-item {
    display: grid;
    grid-template-columns: 72px 1fr;
    align-items: baseline;
    gap: 10px;
    font-size: 11.5px;
    min-width: 0;

    .k {
      color: var(--text-4);
      flex-shrink: 0;
    }

    .v {
      color: var(--text-2);
      word-break: break-all;
      min-width: 0;

      &.mono {
        font-family: var(--font-mono);
        font-size: 11px;
      }
    }
  }
}

.env-block {
  margin-top: 8px;

  .env-title {
    font-size: 10.5px;
    color: var(--text-4);
    margin-bottom: 4px;
  }

  .env-list {
    max-height: 120px;
    overflow-y: auto;
    padding: 6px 10px;
    background: var(--surface-2);
    border: 1px solid var(--border-subtle);
    border-radius: var(--radius-sm);
    font-family: var(--font-mono);
    font-size: 11px;
    line-height: 1.6;

    .env-line {
      color: var(--text-2);
      word-break: break-all;
      user-select: text;
    }
  }
}

.section-empty {
  padding: 10px 0 2px;
  color: var(--text-4);
  font-size: 11.5px;
}

.conn-list {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;

  .conn-tag {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 2px 8px;
    background: var(--surface-2);
    border: 1px solid var(--border-subtle);
    border-radius: var(--radius-sm);
    font-size: 11px;

    .conn-state {
      font-family: var(--font-mono);
      color: var(--text-2);
    }

    .conn-count {
      color: var(--el-color-primary);
      font-weight: 600;
    }
  }
}
</style>
