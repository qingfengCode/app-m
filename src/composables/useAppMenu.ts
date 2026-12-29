import { computed, type ComputedRef } from 'vue'
import {
  CloseBold,
  Document,
  FolderOpened,
  InfoFilled,
  Link,
  RefreshRight,
  SwitchButton,
  TrendCharts,
  VideoPlay,
  CopyDocument,
  Edit,
  Delete
} from '@element-plus/icons-vue'
import type { AppInstance } from '../types/app'
import { buildMenuGroups, type AppMenuItem } from '../utils/appMenu'
import { openAppTerminal } from '../utils/openTerminal'
import { openAppWorkDir } from '../utils/openWorkDir'
import TerminalIcon from '../components/TerminalIcon.vue'

interface AppMenuDisplay {
  isStaticServer: ComputedRef<boolean>
  serverUrl: ComputedRef<string | null>
  workDir: ComputedRef<string>
  workDirLabel: ComputedRef<string>
  openInBrowser: () => void
}

interface AppMenuCallbacks {
  start: () => void
  stop: (force: boolean) => void
  restart: () => void
  edit: () => void
  copy: () => void
  remove: () => void
  logs: () => void
  monitor: () => void
  info: () => void
}

/**
 * 「…」下拉与右键菜单共用的完整操作清单：条件、禁用规则和回调只维护一份。
 * 比原先「…」补齐了启动/停止/日志，常用动作在右键与按钮菜单里都能直接找到。
 */
export function useAppMenu(
  getApp: () => AppInstance,
  getPendingAction: () => 'start' | 'stop' | 'restart' | null | undefined,
  display: AppMenuDisplay,
  callbacks: AppMenuCallbacks
) {
  const menuItems = computed<AppMenuItem[]>(() => {
    const app = getApp()
    const busy = Boolean(getPendingAction())
    const closing = app.stopping

    const lifecycle: AppMenuItem[] = []
    if (!app.running) {
      lifecycle.push({
        key: 'start',
        label: '启动',
        icon: VideoPlay,
        disabled: busy || closing,
        action: callbacks.start
      })
    } else {
      lifecycle.push(
        {
          key: 'stop',
          label: closing ? '正在关闭…' : '停止',
          icon: SwitchButton,
          disabled: busy || closing,
          action: () => callbacks.stop(false)
        },
        {
          key: 'restart',
          label: '重启',
          icon: RefreshRight,
          disabled: busy || closing,
          action: callbacks.restart
        }
      )
      if (!display.isStaticServer.value) {
        lifecycle.push({
          key: 'force-stop',
          label: '强制关闭',
          icon: CloseBold,
          disabled: busy,
          danger: true,
          action: () => callbacks.stop(true)
        })
      }
    }

    const common: AppMenuItem[] = [
      { key: 'logs', label: '日志', icon: Document, action: callbacks.logs }
    ]
    if (display.workDir.value) {
      common.push(
        {
          key: 'terminal',
          label: '打开命令行',
          title: `在 ${display.workDir.value} 中打开命令行`,
          icon: TerminalIcon,
          action: () => { void openAppTerminal(app.config.id) }
        },
        {
          key: 'work-dir',
          label: display.workDirLabel.value,
          icon: FolderOpened,
          action: () => { void openAppWorkDir(app.config.id) }
        }
      )
    }
    if (display.serverUrl.value && app.running) {
      common.push({
        key: 'open-url',
        label: '在浏览器中打开',
        icon: Link,
        action: display.openInBrowser
      })
    }

    const diagnostics: AppMenuItem[] = []
    if (app.running && app.config.app_type === 'Command') {
      diagnostics.push({
        key: 'monitor',
        label: '监控',
        icon: TrendCharts,
        action: callbacks.monitor
      })
    }
    if (app.running) {
      diagnostics.push({
        key: 'runtime-info',
        label: '运行信息',
        icon: InfoFilled,
        action: callbacks.info
      })
    }

    const management: AppMenuItem[] = [
      { key: 'copy', label: '复制', icon: CopyDocument, action: callbacks.copy },
      {
        key: 'edit',
        label: '编辑',
        icon: Edit,
        disabled: app.running || busy,
        action: callbacks.edit
      }
    ]

    const destructive: AppMenuItem[] = [
      {
        key: 'delete',
        label: '删除',
        icon: Delete,
        disabled: app.running || busy,
        danger: true,
        action: callbacks.remove
      }
    ]

    return buildMenuGroups([lifecycle, common, diagnostics, management, destructive])
  })

  return { menuItems }
}
