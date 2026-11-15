#!/usr/bin/env node
// 打包脚本：默认先把版本号末位 +1，再执行完整打包。
//
// 为什么必须"先升版本再打包"：Tauri 在构建时读取 package.json / tauri.conf.json
// 里的版本号写入安装包，版本号没变的话新安装包在 Windows 上无法覆盖旧版本。
//
// 用法：
//   npm run release                  末位 +1（0.1.2 → 0.1.3）后打包
//   npm run release -- minor         中间位 +1（0.1.2 → 0.2.0）
//   npm run release -- major         首位 +1（0.1.2 → 1.0.0）
//   npm run release -- 0.3.0         指定版本号后打包
//   npm run release -- --no-bump     不升版本，直接打包当前版本
//   npm run release -- --check       打包前先跑一遍 npm run check
//   npm run release -- --dry-run     只打印将要执行的动作，不改版本也不打包
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs'
import { resolve } from 'node:path'

import { ROOT, VERSION_KINDS, isValidVersion, nextVersion, readVersion, writeVersion } from './lib/version.mjs'

const args = process.argv.slice(2)
const flags = args.filter((a) => a.startsWith('--'))
const positional = args.filter((a) => !a.startsWith('--'))

const noBump = flags.includes('--no-bump')
const dryRun = flags.includes('--dry-run')
const runCheck = flags.includes('--check')
const requested = positional[0] ?? 'patch'

// 传整条命令而不是"程序 + 参数数组"：后者与 shell: true 并用会触发 Node 的
// DEP0190 弃用警告（参数不会被转义，只做拼接）。这里的命令都是固定字面量，
// 不含任何外部输入。
function run(commandLine) {
  const result = spawnSync(commandLine, {
    cwd: ROOT,
    stdio: 'inherit',
    shell: true
  })
  return result.status ?? 1
}

const current = readVersion()
let target = current

if (noBump) {
  console.log(`\n版本号: ${current}（未变更）`)
} else {
  try {
    target = isValidVersion(requested) ? requested : nextVersion(current, requested)
  } catch (e) {
    console.error(`\n✖ ${e.message}`)
    process.exit(1)
  }
  try {
    const changed = dryRun ? [] : writeVersion(target)
    console.log(`\n版本号: ${current} → ${target}`)
    for (const file of changed) {
      console.log(`  ✔ ${file}`)
    }
  } catch (e) {
    console.error(`\n✖ 版本号写入失败: ${e.message}`)
    process.exit(1)
  }
}

if (dryRun) {
  console.log('\n[dry-run] 将执行：')
  if (runCheck) {
    console.log('  npm run check')
  }
  console.log('  npm run tauri build')
  const plan = noBump ? '不改动' : `写入 ${target}`
  console.log(`\n[dry-run] 版本文件: ${plan}，未执行任何实际操作。`)
  process.exit(0)
}

if (runCheck) {
  console.log('\n[1/2] 代码检查（npm run check）…')
  const checkStatus = run('npm run check')
  if (checkStatus !== 0) {
    console.error('\n✖ 代码检查未通过，已终止打包。')
    process.exit(checkStatus)
  }
}

console.log(`\n[打包] app-m v${target} …`)
const buildStatus = run('npm run tauri build')
if (buildStatus !== 0) {
  console.error(`\n✖ 打包失败（退出码 ${buildStatus}）。`)
  if (!noBump && target !== current) {
    console.error(
      `  注意：版本号已改为 ${target}。若这次打包作废，可用下面的命令还原：\n` +
        '    git checkout -- package.json src-tauri/tauri.conf.json src-tauri/Cargo.toml'
    )
  }
  process.exit(buildStatus)
}

// ---------- 输出产物清单 ----------
const bundleDirs = [
  'src-tauri/target/release/bundle/nsis',
  'src-tauri/target/release/bundle/msi'
]

function describe(path) {
  const size = statSync(path).size
  const digest = createHash('md5').update(readFileSync(path)).digest('hex')
  return { size, digest }
}

console.log(`\n✔ 打包完成：app-m v${target}\n`)

const exePath = resolve(ROOT, 'src-tauri/target/release/app-m.exe')
if (existsSync(exePath)) {
  const { size, digest } = describe(exePath)
  console.log(`  主程序   ${exePath}`)
  console.log(`           ${size} 字节  md5=${digest}\n`)
}

for (const dir of bundleDirs) {
  const abs = resolve(ROOT, dir)
  if (!existsSync(abs)) continue
  const files = readdirSync(abs).filter((name) => name.includes(target))
  for (const name of files) {
    const filePath = resolve(abs, name)
    if (!statSync(filePath).isFile()) continue
    const { size, digest } = describe(filePath)
    console.log(`  安装包   ${filePath}`)
    console.log(`           ${size} 字节  md5=${digest}\n`)
  }
}

if (!noBump) {
  console.log('提示：Cargo.lock 会在本次构建中同步更新，记得一并提交版本号相关的改动。')
}
