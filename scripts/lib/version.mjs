// 版本号处理的共用逻辑。
//
// 版本号必须同时出现在三处，且没有共用的来源：
//   - package.json             （前端）
//   - src-tauri/tauri.conf.json（Tauri 打包，决定安装包版本号）
//   - src-tauri/Cargo.toml     （Rust crate）
// README 的版本徽章存在时也一并同步，避免文档版本落后。
// 手工改很容易漏掉一处，导致安装包版本与实际代码不一致——同版本号的安装包
// 在 Windows 上无法覆盖安装。
import { existsSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

/** 仓库根目录 */
export const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..')

/** 支持的自增类型 */
export const VERSION_KINDS = ['major', 'minor', 'patch']

const TARGETS = [
  { file: 'package.json', pattern: /("version"\s*:\s*")[^"]+(")/ },
  { file: 'src-tauri/tauri.conf.json', pattern: /("version"\s*:\s*")[^"]+(")/ },
  { file: 'src-tauri/Cargo.toml', pattern: /(^version\s*=\s*")[^"]+(")/m },
  {
    file: 'README.md',
    pattern: /(badge\/version-)[0-9]+\.[0-9]+\.[0-9]+(?:-[\w.]+)?(-blue)/,
    optional: true
  }
]

/** 是否为合法的语义化版本号（要求三段式，可选预发布后缀） */
export function isValidVersion(version) {
  return typeof version === 'string' && /^\d+\.\d+\.\d+(?:-[\w.]+)?$/.test(version)
}

/** 读取当前版本号（以 package.json 为准，另外两处应与之保持一致） */
export function readVersion(root = ROOT) {
  return JSON.parse(readFileSync(resolve(root, 'package.json'), 'utf8')).version
}

/**
 * 计算下一个版本号。
 * kind 为 `patch`（末位 +1）、`minor`（中间位 +1，末位归零）或 `major`（首位 +1，其余归零）。
 */
export function nextVersion(current, kind = 'patch') {
  const matched = /^(\d+)\.(\d+)\.(\d+)/.exec(current ?? '')
  if (!matched) {
    throw new Error(`无法解析当前版本号: ${current}`)
  }
  let major = Number(matched[1])
  let minor = Number(matched[2])
  let patch = Number(matched[3])

  if (kind === 'major') {
    major += 1
    minor = 0
    patch = 0
  } else if (kind === 'minor') {
    minor += 1
    patch = 0
  } else if (kind === 'patch') {
    patch += 1
  } else {
    throw new Error(`未知的版本号类型: ${kind}（可选 ${VERSION_KINDS.join(' / ')}）`)
  }
  return `${major}.${minor}.${patch}`
}

/**
 * 把版本号写入三处文件。
 * 返回被修改的文件列表；找不到版本号字段时抛错，避免"改了一半"。
 */
export function writeVersion(version, root = ROOT) {
  if (!isValidVersion(version)) {
    throw new Error(`版本号格式不合法: ${version}（应形如 1.2.3）`)
  }

  const changed = []
  for (const { file, pattern, optional } of TARGETS) {
    const path = resolve(root, file)
    if (!existsSync(path)) {
      if (optional) continue
      throw new Error(`${file}: 文件不存在`)
    }
    const before = readFileSync(path, 'utf8')
    if (!pattern.test(before)) {
      throw new Error(`${file}: 未找到版本号字段`)
    }
    const after = before.replace(pattern, `$1${version}$2`)
    if (after !== before) {
      writeFileSync(path, after)
      changed.push(file)
    }
  }
  return changed
}
