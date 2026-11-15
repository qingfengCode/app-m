/**
 * Tauri 命令的错误既可能是字符串（Rust 侧 `Err(String)`，promise 直接 reject），
 * 也可能是 JS 的 Error 对象。统一转成可展示的文本，避免各处重复写
 * `typeof e === 'string' ? e : e?.message` 这类判断。
 */
export function errorMessage(e: unknown, fallback = '操作失败'): string {
  if (typeof e === 'string' && e.trim() !== '') return e
  if (e instanceof Error && e.message) return e.message
  return fallback
}
