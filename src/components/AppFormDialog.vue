<script setup lang="ts">
import { ref, watch, computed } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { open } from '@tauri-apps/plugin-dialog'
import { ElMessage } from 'element-plus'
import { errorMessage } from '../utils/error'
import { Plus, Delete, FolderOpened, Check, InfoFilled } from '@element-plus/icons-vue'
import type { AppInstance, AppConfig, AppType, CommandResult, ProxyRule, ReadyCheckKind } from '../types/app'

const props = defineProps<{
  visible: boolean
  editingApp: AppInstance | null
  copySource: AppInstance | null
  groups?: string[]
}>()

const emit = defineEmits<{
  'update:visible': [val: boolean]
  success: []
}>()

const PRESET_COLORS = [
  '#2563EB', '#16A34A', '#D97706', '#DC2626',
  '#64748B', '#7C3AED', '#0D9488', '#EA580C',
  '#0284C7', '#059669', '#CA8A04', '#DB2777',
]

type FormTab = 'basic' | 'static' | 'run' | 'monitor'
const activeTab = ref<FormTab>('basic')
const appType = ref<AppType>('Command')

const form = ref({
  name: '',
  command: '',
  work_dir: '',
  description: '',
  color: '',
  auto_start: false,
  group: '',
  env_vars: [] as { key: string; value: string }[],
  delay_seconds: 0,
  static_port: 8080,
  static_root_dir: '',
  static_spa: true,
  static_index: 'index.html',
  static_allow_lan: false,
  proxy_rules: [] as ProxyRule[],
  url: '',
  watch_restart: false,
  watch_dirs: [] as string[],
  exit_restart: false,
  ready_check: 'None' as ReadyCheckKind,
  ready_check_value: '',
  ready_timeout_secs: 30,
  health_check: 'None' as ReadyCheckKind,
  health_check_value: '',
  health_interval_secs: 30,
  health_failure_threshold: 3,
  max_health_restarts: 5
})

const submitting = ref(false)
const isEdit = ref(false)
const dialogTitle = computed(() => isEdit.value ? '编辑应用' : '添加应用')

const readyValuePlaceholder = computed(() => {
  switch (form.value.ready_check) {
    case 'Tcp':
      return '端口号，例如 5173（也可填 host:port）'
    case 'Http':
      return '完整地址，例如 http://127.0.0.1:5173/health'
    case 'Log':
      return '日志关键字，例如 Local: 或 ready in'
    default:
      return ''
  }
})

const healthValuePlaceholder = computed(() =>
  form.value.health_check === 'Http'
    ? '完整地址，例如 http://127.0.0.1:5173/health'
    : '端口号，例如 5173'
)

function fillForm(cfg: AppConfig, nameSuffix = '') {
  const envVars = cfg.env_vars
    ? Object.entries(cfg.env_vars).map(([key, value]) => ({ key, value }))
    : []
  appType.value = cfg.app_type || 'Command'
  form.value = {
    name: nameSuffix ? `${cfg.name}${nameSuffix}` : cfg.name,
    command: cfg.command,
    work_dir: cfg.work_dir || '',
    description: cfg.description || '',
    color: cfg.color || '',
    auto_start: cfg.auto_start,
    group: cfg.group || '',
    env_vars: envVars,
    delay_seconds: cfg.delay_seconds,
    static_port: cfg.static_server?.port || 8080,
    static_root_dir: cfg.static_server?.root_dir || '',
    static_spa: cfg.static_server?.spa_mode ?? true,
    static_allow_lan: cfg.static_server?.allow_lan ?? false,
    static_index: cfg.static_server?.index_file || 'index.html',
    proxy_rules: cfg.static_server?.proxy_rules
      ? [...cfg.static_server.proxy_rules]
      : [],
    url: cfg.url || '',
    ready_check: cfg.ready_check || 'None',
    ready_check_value: cfg.ready_check_value || '',
    ready_timeout_secs: cfg.ready_timeout_secs || 30,
    health_check: cfg.health_check || 'None',
    health_check_value: cfg.health_check_value || '',
    health_interval_secs: cfg.health_interval_secs || 30,
    health_failure_threshold: cfg.health_failure_threshold || 3,
    max_health_restarts: cfg.max_health_restarts ?? 5,
    watch_restart: cfg.watch_restart || false,
    watch_dirs: cfg.watch_dirs ? [...cfg.watch_dirs] : [],
    exit_restart: cfg.exit_restart || false
  }
}

watch(() => props.visible, (val) => {
  if (!val) return
  activeTab.value = 'basic'
  if (props.editingApp) {
    isEdit.value = true
    fillForm(props.editingApp.config)
  } else if (props.copySource) {
    // 复制为新增：预填被复制应用的配置，但按“添加应用”提交（后端生成新 ID）
    isEdit.value = false
    fillForm(props.copySource.config, ' 副本')
  } else {
    isEdit.value = false
    appType.value = 'Command'
    form.value = {
      name: '',
      command: '',
      work_dir: '',
      description: '',
      color: '',
      auto_start: false,
      group: '',
      env_vars: [],
      delay_seconds: 0,
      static_port: 8080,
      static_root_dir: '',
      static_spa: true,
      static_index: 'index.html',
      static_allow_lan: false,
      proxy_rules: [],
      url: '',
      ready_check: 'None',
      ready_check_value: '',
      ready_timeout_secs: 30,
      health_check: 'None',
      health_check_value: '',
      health_interval_secs: 30,
      health_failure_threshold: 3,
      max_health_restarts: 5,
      watch_restart: false,
      watch_dirs: [] as string[],
      exit_restart: false
    }
  }
})

watch(appType, (val) => {
  if (val === 'StaticServer' && activeTab.value === 'monitor') {
    activeTab.value = 'basic'
  } else if (val === 'Command' && activeTab.value === 'static') {
    activeTab.value = 'basic'
  }
})

const formRules = computed(() => ({
  name: [{ required: true, message: '请输入应用名称', trigger: 'blur' }],
  command: [{
    required: appType.value === 'Command',
    message: '请输入启动命令',
    trigger: 'blur'
  }],
  static_root_dir: [{
    required: appType.value === 'StaticServer',
    message: '请输入静态文件目录',
    trigger: 'blur'
  }],
  // 选了探测方式却没填目标时后端会拒绝，这里先给出可读提示。
  // 探测配置只对命令应用有意义：静态服务器下这两个输入框根本不在页面上，
  // 存量数据 /「复制为新增」带来的探测配置不能拿它们拦住保存（报错在看不见的字段上，没法改）
  ready_check_value: [{
    required: appType.value === 'Command' && form.value.ready_check !== 'None',
    message: '请填写就绪探测目标',
    trigger: 'blur'
  }],
  health_check_value: [{
    required: appType.value === 'Command' && form.value.health_check !== 'None',
    message: '请填写健康检查目标',
    trigger: 'blur'
  }],
  static_port: [{
    validator: (_rule: unknown, value: number | null, callback: (e?: Error) => void) => {
      if (appType.value !== 'StaticServer') return callback()
      if (value === null || value === undefined || !Number.isInteger(value) || value < 1 || value > 65535) {
        return callback(new Error('请填写 1-65535 之间的端口号'))
      }
      callback()
    },
    trigger: 'blur'
  }]
}))

const formRef = ref()

function addEnvVar() {
  form.value.env_vars.push({ key: '', value: '' })
}

function removeEnvVar(index: number) {
  form.value.env_vars.splice(index, 1)
}

function addProxyRule() {
  form.value.proxy_rules.push({ path: '/api', target: 'http://localhost:8080', rewrite: true })
}

function removeProxyRule(index: number) {
  form.value.proxy_rules.splice(index, 1)
}

function addWatchDir() {
  form.value.watch_dirs.push('')
}

function removeWatchDir(index: number) {
  form.value.watch_dirs.splice(index, 1)
}

async function selectWatchDir(index: number) {
  try {
    const selected = await open({
      directory: true,
      multiple: false,
      title: '选择监控目录'
    })
    if (selected) {
      form.value.watch_dirs[index] = selected
    }
  } catch (e) {
    console.error('选择文件夹失败', e)
  }
}

async function selectFolder() {
  try {
    const selected = await open({
      directory: true,
      multiple: false,
      title: '选择静态文件目录'
    })
    if (selected) {
      form.value.static_root_dir = selected
    }
  } catch (e) {
    console.error('选择文件夹失败', e)
  }
}

async function selectWorkDir() {
  try {
    const selected = await open({
      directory: true,
      multiple: false,
      title: '选择工作目录'
    })
    if (selected) {
      form.value.work_dir = selected
    }
  } catch (e) {
    console.error('选择文件夹失败', e)
  }
}

function buildEnvVars(): Record<string, string> | null {
  const valid = form.value.env_vars.filter(e => e.key.trim() !== '')
  if (valid.length === 0) return null
  const obj: Record<string, string> = {}
  for (const e of valid) {
    obj[e.key.trim()] = e.value
  }
  return obj
}

function buildStaticServer() {
  if (appType.value !== 'StaticServer') return null
  return {
    port: form.value.static_port,
    root_dir: form.value.static_root_dir,
    spa_mode: form.value.static_spa,
    index_file: form.value.static_index,
    proxy_rules: form.value.proxy_rules.filter(r => r.path && r.target),
    allow_lan: form.value.static_allow_lan
  }
}

async function handleSubmit() {
  try {
    await formRef.value?.validate()
  } catch (fields) {
    // 校验失败时切到对应标签页，避免错误提示藏在不可见的 tab 里
    const keys = Object.keys((fields || {}) as Record<string, unknown>)
    if (keys.some(k => k === 'ready_check_value' || k === 'health_check_value')) {
      activeTab.value = 'monitor'
    } else if (keys.some(k => k === 'static_root_dir' || k === 'static_port')) {
      activeTab.value = 'static'
    } else {
      activeTab.value = 'basic'
    }
    return
  }

  submitting.value = true
  try {
    const watchDirs = form.value.watch_dirs.filter(d => d.trim() !== '')
    const isCommand = appType.value === 'Command'
    const payload = {
      name: form.value.name,
      app_type: appType.value,
      command: isCommand ? form.value.command : '',
      work_dir: form.value.work_dir || null,
      description: form.value.description || null,
      color: form.value.color || null,
      auto_start: form.value.auto_start,
      group: form.value.group || null,
      env_vars: isCommand ? buildEnvVars() : null,
      delay_seconds: form.value.delay_seconds,
      static_server: buildStaticServer(),
      url: isCommand ? (form.value.url || null) : null,
      // 下面几项只对命令应用有意义，静态服务器下表单里也不展示。「复制为新增」时可以把
      // 命令应用切换成静态服务器，被复制的开关会原样带过来，在这里顺手归零
      watch_restart: isCommand && form.value.watch_restart,
      exit_restart: isCommand && form.value.exit_restart,
      ready_check: isCommand ? form.value.ready_check : 'None',
      ready_check_value: isCommand ? (form.value.ready_check_value || null) : null,
      ready_timeout_secs: form.value.ready_timeout_secs,
      health_check: isCommand ? form.value.health_check : 'None',
      health_check_value: isCommand ? (form.value.health_check_value || null) : null,
      health_interval_secs: form.value.health_interval_secs,
      health_failure_threshold: form.value.health_failure_threshold,
      max_health_restarts: form.value.max_health_restarts,
      watch_dirs: watchDirs.length > 0 ? watchDirs : null
    }

    if (isEdit.value && props.editingApp) {
      const res = await invoke<CommandResult<null>>('update_app', {
        params: { id: props.editingApp.config.id, ...payload }
      })
      if (res.code === 0) {
        ElMessage.success('更新成功')
        emit('success')
      } else {
        ElMessage.error(res.msg)
      }
    } else {
      const res = await invoke<CommandResult<null>>('add_app', {
        params: payload
      })
      if (res.code === 0) {
        ElMessage.success('添加成功')
        emit('success')
      } else {
        ElMessage.error(res.msg)
      }
    }
  } catch (e: unknown) {
    console.error('表单提交失败:', e)
    ElMessage.error(errorMessage(e))
  } finally {
    submitting.value = false
  }
}

function handleClose() {
  emit('update:visible', false)
}
</script>

<template>
  <el-dialog
    :model-value="visible"
    :title="dialogTitle"
    class="app-dialog dialog-flex form-dialog"
    width="760px"
    @close="handleClose"
    destroy-on-close
  >
    <el-form
      ref="formRef"
      :model="form"
      :rules="formRules"
      :validate-on-rule-change="false"
      label-position="top"
      class="app-form"
    >
      <el-tabs v-model="activeTab" class="app-tabs form-tabs">
        <el-tab-pane label="基础" name="basic">
          <div class="form-grid">
            <el-form-item label="应用名称" prop="name" class="span-2">
              <el-input v-model="form.name" placeholder="例如：Nginx Web Server" />
            </el-form-item>

            <el-form-item label="应用类型" class="span-2">
              <el-radio-group v-model="appType" :disabled="isEdit">
                <el-radio-button value="Command">命令模式</el-radio-button>
                <el-radio-button value="StaticServer">静态服务器</el-radio-button>
              </el-radio-group>
              <div class="field-hint">
                <template v-if="appType === 'Command'">通过启动命令运行外部程序或服务</template>
                <template v-else>内置静态文件服务器，适合托管前端项目和静态页面</template>
              </div>
            </el-form-item>

            <template v-if="appType === 'Command'">
              <el-form-item label="启动命令" prop="command" class="span-2">
                <el-input
                  v-model="form.command"
                  placeholder="例如：nginx -g 'daemon off;'"
                  type="textarea"
                  :rows="3"
                />
              </el-form-item>

              <el-form-item label="工作目录" class="span-2">
                <div class="dir-input-row">
                  <el-input v-model="form.work_dir" placeholder="可选，进程的工作目录" />
                  <el-button :icon="FolderOpened" @click="selectWorkDir" plain>选择</el-button>
                </div>
              </el-form-item>

              <el-form-item label="环境变量" class="span-2">
                <div class="row-editor">
                  <div v-for="(env, idx) in form.env_vars" :key="idx" class="env-row">
                    <el-input v-model="env.key" placeholder="变量名" />
                    <span class="env-eq">=</span>
                    <el-input v-model="env.value" placeholder="变量值" />
                    <el-button
                      :icon="Delete"
                      text
                      type="danger"
                      size="small"
                      aria-label="删除环境变量"
                      @click="removeEnvVar(idx)"
                    />
                  </div>
                  <el-button size="small" :icon="Plus" @click="addEnvVar" plain>添加变量</el-button>
                </div>
              </el-form-item>

              <el-form-item label="访问地址" class="span-2">
                <el-input v-model="form.url" placeholder="可选，例如：http://localhost:3000（用于快速打开浏览器）" />
              </el-form-item>
            </template>

            <el-form-item label="分组">
              <el-select
                v-model="form.group"
                placeholder="可选，例如：Web 服务"
                filterable
                allow-create
                default-first-option
                clearable
                style="width: 100%"
              >
                <el-option v-for="g in props.groups" :key="g" :label="g" :value="g" />
              </el-select>
            </el-form-item>

            <el-form-item label="标签颜色">
              <div class="color-picker">
                <button
                  v-for="c in PRESET_COLORS"
                  :key="c"
                  type="button"
                  class="color-swatch"
                  :class="{ active: form.color === c }"
                  :style="{ backgroundColor: c }"
                  :aria-label="`选择颜色 ${c}`"
                  @click="form.color = form.color === c ? '' : c"
                >
                  <el-icon v-if="form.color === c" :size="12"><Check /></el-icon>
                </button>
                <button
                  type="button"
                  class="color-swatch none"
                  :class="{ active: !form.color }"
                  @click="form.color = ''"
                >
                  无
                </button>
              </div>
            </el-form-item>

            <el-form-item label="描述" class="span-2">
              <el-input
                v-model="form.description"
                placeholder="可选，应用的简要描述"
                type="textarea"
                :rows="2"
              />
            </el-form-item>
          </div>
        </el-tab-pane>

        <el-tab-pane v-if="appType === 'StaticServer'" label="静态服务" name="static">
          <div class="form-grid">
            <el-form-item label="局域网访问" class="span-2">
              <el-switch
                v-model="form.static_allow_lan"
                active-text="允许同网段机器访问"
                inactive-text="仅本机 (127.0.0.1)"
              />
              <div class="field-hint">默认只监听本机，避免整个项目目录被同网段的其它机器读取。</div>
            </el-form-item>

            <el-form-item label="端口" prop="static_port">
              <el-input-number
                v-model="form.static_port"
                :min="1"
                :max="65535"
                controls-position="right"
                class="num-md"
              />
              <div class="field-hint">访问地址：http://localhost:{{ form.static_port }}</div>
            </el-form-item>

            <el-form-item label="默认首页">
              <el-input v-model="form.static_index" placeholder="index.html" />
            </el-form-item>

            <el-form-item label="文件目录" prop="static_root_dir" class="span-2">
              <div class="dir-input-row">
                <el-input
                  v-model="form.static_root_dir"
                  placeholder="静态文件根目录，例如：D:/projects/my-app/dist"
                />
                <el-button :icon="FolderOpened" @click="selectFolder" plain>选择</el-button>
              </div>
            </el-form-item>

            <el-form-item label="SPA 模式" class="span-2">
              <el-switch
                v-model="form.static_spa"
                active-text="启用"
                inactive-text="关闭"
              />
              <div class="field-hint">路由未匹配时返回 index.html，Vue / React 等单页应用需要开启。</div>
            </el-form-item>

            <el-form-item label="反向代理" class="span-2">
              <div class="field-hint proxy-hint">
                类似 Vite 的 proxy 配置，将指定路径的请求转发到后端服务。
              </div>
              <div class="row-editor proxy-editor">
                <div v-for="(rule, idx) in form.proxy_rules" :key="idx" class="proxy-row">
                  <el-input v-model="rule.path" placeholder="/api" />
                  <el-input v-model="rule.target" placeholder="http://localhost:8080" />
                  <el-checkbox v-model="rule.rewrite" label="重写" />
                  <el-button
                    :icon="Delete"
                    text
                    type="danger"
                    size="small"
                    aria-label="删除代理规则"
                    @click="removeProxyRule(idx)"
                  />
                </div>
                <el-button size="small" :icon="Plus" @click="addProxyRule" plain>添加代理规则</el-button>
              </div>
            </el-form-item>
          </div>
        </el-tab-pane>

        <el-tab-pane label="运行" name="run">
          <div class="form-grid">
            <el-form-item label="启动延迟">
              <div class="field-stack">
                <div class="inline-row">
                  <el-input-number
                    v-model="form.delay_seconds"
                    :min="0"
                    :max="300"
                    :step="1"
                    controls-position="right"
                    class="num-sm"
                  />
                  <span class="inline-suffix">秒</span>
                </div>
                <!-- 单个启动同样会等这么久：此前写的是"批量启动时"，与实际行为不符 -->
                <div class="field-hint">
                  每次启动该应用前的等待时间，单个启动与批量启动都会生效。
                  批量启动时可用它给前置应用多留一点时间（前一个应用就绪或超时后才开始计时）。
                </div>
              </div>
            </el-form-item>

            <el-form-item label="自动启动">
              <el-switch
                v-model="form.auto_start"
                active-text="随管理器启动"
                inactive-text="手动启动"
              />
            </el-form-item>

            <el-form-item v-if="appType === 'Command'" label="退出重启">
              <el-switch
                v-model="form.exit_restart"
                active-text="自动重启"
                inactive-text="关闭"
              />
              <div class="field-hint">进程意外退出时自动重新启动，手动停止不会触发。</div>
            </el-form-item>

            <!-- 静态服务器每次请求都读磁盘，不提供文件监控：重启它没有收益，只有端口重绑失败的风险 -->
            <el-form-item v-if="appType === 'Command'" label="文件监控">
              <el-switch
                v-model="form.watch_restart"
                active-text="改动自动重启"
                inactive-text="关闭"
              />
              <div class="field-hint">
                监控目录内文件变动后自动重启应用。会自动忽略 node_modules、.git、dist、target
                等依赖与构建产物目录，以及日志和编辑器临时文件。
              </div>
            </el-form-item>

            <el-form-item v-if="appType === 'Command' && form.watch_restart" label="监控目录" class="span-2">
              <div class="row-editor">
                <div class="field-hint" v-if="form.watch_dirs.length === 0">
                  未指定目录时，将使用工作目录作为监控目录。
                </div>
                <div v-for="(_dir, idx) in form.watch_dirs" :key="idx" class="watch-dir-row">
                  <el-input v-model="form.watch_dirs[idx]" placeholder="监控目录路径" />
                  <el-button :icon="FolderOpened" @click="selectWatchDir(idx)" plain>选择</el-button>
                  <el-button
                    :icon="Delete"
                    text
                    type="danger"
                    size="small"
                    aria-label="删除监控目录"
                    @click="removeWatchDir(idx)"
                  />
                </div>
                <el-button size="small" :icon="Plus" @click="addWatchDir" plain>添加监控目录</el-button>
              </div>
            </el-form-item>
          </div>
        </el-tab-pane>

        <el-tab-pane v-if="appType === 'Command'" label="监控" name="monitor">
          <div class="form-grid">
            <el-form-item label="就绪探测" class="span-2">
              <div class="field-stack">
                <div class="inline-row">
                  <el-select v-model="form.ready_check" class="w-check">
                    <el-option label="不探测" value="None" />
                    <el-option label="TCP 端口" value="Tcp" />
                    <el-option label="HTTP 地址" value="Http" />
                    <el-option label="日志关键字" value="Log" />
                  </el-select>
                  <el-input
                    v-if="form.ready_check !== 'None'"
                    v-model="form.ready_check_value"
                    :placeholder="readyValuePlaceholder"
                    class="flex-1"
                  />
                  <span class="inline-suffix" v-if="form.ready_check !== 'None'">
                    超时
                    <el-input-number
                      v-model="form.ready_timeout_secs"
                      :min="1"
                      :max="600"
                      :step="5"
                      controls-position="right"
                      class="num-xs"
                    />
                    秒
                  </span>
                </div>
                <div class="field-hint" v-if="form.ready_check !== 'None'">
                  批量启动时会等这个应用真正就绪再启动下一个，替代固定延迟。
                </div>
              </div>
            </el-form-item>

            <el-form-item label="健康检查" class="span-2">
              <div class="field-stack">
                <div class="inline-row">
                  <el-select v-model="form.health_check" class="w-check">
                    <el-option label="不检查" value="None" />
                    <el-option label="TCP 端口" value="Tcp" />
                    <el-option label="HTTP 地址" value="Http" />
                  </el-select>
                  <el-input
                    v-if="form.health_check !== 'None'"
                    v-model="form.health_check_value"
                    :placeholder="healthValuePlaceholder"
                    class="flex-1"
                  />
                </div>

                <div class="settings-grid" v-if="form.health_check !== 'None'">
                  <div class="setting">
                    <span class="setting-label">检查间隔</span>
                    <div class="setting-control">
                      <el-input-number
                        v-model="form.health_interval_secs"
                        :min="5"
                        :max="3600"
                        :step="5"
                        controls-position="right"
                        class="num-fluid"
                      />
                      <span>秒</span>
                    </div>
                  </div>
                  <div class="setting">
                    <span class="setting-label">连续失败</span>
                    <div class="setting-control">
                      <el-input-number
                        v-model="form.health_failure_threshold"
                        :min="1"
                        :max="10"
                        controls-position="right"
                        class="num-fluid"
                      />
                      <span>次</span>
                    </div>
                  </div>
                  <div class="setting">
                    <span class="setting-label">每小时最多重启</span>
                    <div class="setting-control">
                      <el-input-number
                        v-model="form.max_health_restarts"
                        :min="0"
                        :max="100"
                        controls-position="right"
                        class="num-fluid"
                      />
                      <span>次</span>
                    </div>
                  </div>
                </div>

                <div class="field-hint" v-if="form.health_check !== 'None'">
                  进程还在但服务已僵死时自动重启，带 30 秒冷却；每小时 0 表示不限制。
                </div>
              </div>
            </el-form-item>

            <div
              v-if="form.ready_check === 'None' && form.health_check === 'None'"
              class="info-callout span-2"
            >
              <el-icon><InfoFilled /></el-icon>
              <span>尚未启用探测。需要判断“真正启动完成”或自动恢复僵死服务时，再开启对应项。</span>
            </div>
          </div>
        </el-tab-pane>
      </el-tabs>
    </el-form>

    <template #footer>
      <el-button @click="handleClose">取消</el-button>
      <el-button type="primary" @click="handleSubmit" :loading="submitting">
        {{ isEdit ? '保存' : '添加' }}
      </el-button>
    </template>
  </el-dialog>
</template>

<style scoped lang="scss">
.form-grid {
  display: grid;
  grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
  column-gap: 16px;
  align-content: start;
}

.span-2 {
  grid-column: 1 / -1;
}

:deep(.el-form-item) {
  margin-bottom: 14px;
}

// 校验提示是绝对定位在字段下方的，默认间距放不下，会和下一个字段的标题叠在一起
:deep(.el-form-item.is-error) {
  margin-bottom: 32px;
}

:deep(.el-form-item__label) {
  padding-bottom: 4px;
  font-size: 12px;
  font-weight: 500;
  line-height: 1.4;
  color: var(--text-2);
}

:deep(.el-form-item__content) {
  line-height: 1.45;
}

:deep(.el-radio-button__inner) {
  font-size: 12.5px;
}

.field-hint {
  width: 100%;
  margin-top: 5px;
  font-size: 11px;
  line-height: 1.5;
  color: var(--text-3);
}

.proxy-hint {
  margin-top: 0;
  margin-bottom: 8px;
}

.dir-input-row {
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto;
  align-items: center;
  gap: 8px;
  width: 100%;

  :deep(.el-button) {
    height: 30px;
  }
}

.inline-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
  width: 100%;
}

.flex-1 {
  flex: 1;
  min-width: 150px;
}

.inline-suffix {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-size: 11.5px;
  color: var(--text-3);
  white-space: nowrap;
}

.w-check {
  width: 128px;
  flex-shrink: 0;
}

.field-stack {
  display: flex;
  flex-direction: column;
  gap: 4px;
  width: 100%;
}

.num-sm { width: 116px; }
.num-md { width: 150px; }
.num-xs { width: 82px; }
.num-fluid { width: 100%; }

.settings-grid {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 10px;
  width: 100%;
  margin-top: 8px;
  padding: 10px;
  background: var(--surface-2);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);
}

.setting {
  display: flex;
  flex-direction: column;
  gap: 5px;
  min-width: 0;
}

.setting-label {
  font-size: 11px;
  color: var(--text-3);
  font-weight: 500;
}

.setting-control {
  display: flex;
  align-items: center;
  gap: 5px;
  font-size: 11.5px;
  color: var(--text-3);

  :deep(.el-input-number) {
    flex: 1;
    min-width: 0;
  }
}

.color-picker {
  display: flex;
  gap: 6px;
  flex-wrap: wrap;
  align-items: center;
  min-height: 30px;
}

.color-swatch {
  width: 24px;
  height: 24px;
  padding: 0;
  border: 2px solid transparent;
  border-radius: var(--radius-sm);
  cursor: pointer;
  display: flex;
  align-items: center;
  justify-content: center;
  color: #fff;
  transition: border-color 0.15s ease, box-shadow 0.15s ease;

  &:hover {
    border-color: var(--border-strong);
  }

  &.active {
    border-color: var(--el-color-primary);
    box-shadow: 0 0 0 2px var(--el-color-primary-light-8);
  }

  &.none {
    width: 30px;
    background: var(--surface-2);
    border: 1px dashed var(--border-strong);
    color: var(--text-3);
    font-size: 10.5px;
    font-weight: 500;

    &.active {
      border-style: solid;
      border-color: var(--el-color-primary);
      color: var(--text-1);
    }
  }
}

.row-editor {
  width: 100%;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.env-row {
  display: grid;
  grid-template-columns: minmax(0, 1fr) 14px minmax(0, 1fr) 28px;
  align-items: center;
  gap: 6px;
  padding: 5px 7px;
  background: var(--surface-2);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);

  .env-eq {
    text-align: center;
    color: var(--text-4);
    font-family: var(--font-mono);
    font-size: 11px;
  }
}

.proxy-row {
  display: grid;
  grid-template-columns: minmax(110px, 0.9fr) minmax(150px, 1.2fr) auto 28px;
  align-items: center;
  gap: 6px;
  padding: 5px 7px;
  background: var(--surface-2);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);
}

.watch-dir-row {
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto 28px;
  align-items: center;
  gap: 6px;
  padding: 5px 7px;
  background: var(--surface-2);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);
}

.info-callout {
  display: flex;
  align-items: flex-start;
  gap: 7px;
  padding: 10px 12px;
  background: var(--surface-2);
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);
  font-size: 11.5px;
  line-height: 1.55;
  color: var(--text-3);

  .el-icon {
    margin-top: 2px;
    flex-shrink: 0;
    color: var(--text-4);
  }
}

@media (max-width: 680px) {
  .form-grid {
    grid-template-columns: minmax(0, 1fr);
  }

  .settings-grid {
    grid-template-columns: minmax(0, 1fr);
  }
}
</style>
