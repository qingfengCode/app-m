#!/usr/bin/env node
// 版本号设置脚本（显式指定版本，不做自增）。
// 自增 + 打包请用: npm run release
//
// 用法: npm run version:set -- 0.1.3
import { VERSION_KINDS, isValidVersion, readVersion, writeVersion } from './lib/version.mjs'

const version = process.argv[2]

if (!isValidVersion(version)) {
  console.error(`用法: npm run version:set -- <x.y.z>`)
  console.error(`（自增 + 打包请用 npm run release [${VERSION_KINDS.join('|')}]）`)
  process.exit(1)
}

const current = readVersion()
console.log(`版本号: ${current} → ${version}`)
for (const file of writeVersion(version)) {
  console.log(`  ✔ ${file}`)
}
console.log('\n提示: Cargo.lock 会在下次构建时自动更新。')
