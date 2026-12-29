import { invoke } from '@tauri-apps/api/core'
import { ElMessage } from 'element-plus'
import type { CommandResult } from '../types/app'
import { errorMessage } from './error'

/** 在应用工作目录（静态服务器为文件根目录）打开独立命令行窗口 */
export async function openAppTerminal(id: string) {
  try {
    const res = await invoke<CommandResult<string>>('open_app_terminal', { id })
    if (res.code !== 0) {
      ElMessage.warning(res.msg || '无法打开命令行')
    }
  } catch (e) {
    console.error('打开命令行失败', e)
    ElMessage.error(errorMessage(e, '打开命令行失败'))
  }
}
