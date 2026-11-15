import { invoke } from '@tauri-apps/api/core'
import { ElMessage } from 'element-plus'
import type { CommandResult } from '../types/app'

/** 用系统文件管理器打开应用的工作目录（静态服务器为文件根目录） */
export async function openAppWorkDir(id: string) {
  try {
    const res = await invoke<CommandResult<string>>('open_app_work_dir', { id })
    if (res.code !== 0) {
      ElMessage.warning(res.msg || '无法打开工作目录')
    }
  } catch (e) {
    console.error('打开工作目录失败', e)
    ElMessage.error('打开工作目录失败')
  }
}
