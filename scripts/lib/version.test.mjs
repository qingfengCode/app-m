// 版本号计算与写入的单元测试（node --test）。
// 自增逻辑出错很隐蔽（0.1.9 → 0.1.10 写成 0.2.0），所以单独覆盖。
import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'

import { isValidVersion, nextVersion, writeVersion } from './version.mjs'

test('末位自增（默认）', () => {
  assert.equal(nextVersion('0.1.2'), '0.1.3')
  assert.equal(nextVersion('0.1.9'), '0.1.10')
  assert.equal(nextVersion('1.2.9', 'patch'), '1.2.10')
})

test('中间位自增会把末位归零', () => {
  assert.equal(nextVersion('0.1.9', 'minor'), '0.2.0')
  assert.equal(nextVersion('0.9.9', 'minor'), '0.10.0')
})

test('首位自增会把后两位归零', () => {
  assert.equal(nextVersion('0.9.9', 'major'), '1.0.0')
})

test('非法输入应当报错而不是静默产出错误版本号', () => {
  assert.throws(() => nextVersion('0.1', 'patch'))
  assert.throws(() => nextVersion('abc', 'patch'))
  assert.throws(() => nextVersion('0.1.2', 'build'))
})

test('版本号格式校验要求三段式', () => {
  assert.ok(isValidVersion('1.2.3'))
  assert.ok(isValidVersion('1.2.3-beta.1'))
  assert.ok(!isValidVersion('1.2'))
  assert.ok(!isValidVersion('v1.2.3'))
  assert.ok(!isValidVersion(undefined))
})

// 两个写入测试各建一个临时目录，断言完就删：否则每跑一次测试就在系统临时目录里留一个
const tempProject = (t, prefix) => {
  const root = mkdtempSync(join(tmpdir(), prefix))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  return root
}

test('写入三处文件且保持格式不变', (t) => {
  const root = tempProject(t, 'appm-version-')
  const targets = {
    'package.json': '{\n  "name": "x",\n  "version": "0.1.2",\n  "private": true\n}\n',
    'src-tauri/tauri.conf.json': '{\n  "productName": "x",\n  "version": "0.1.2",\n  "identifier": "a.b"\n}\n',
    'src-tauri/Cargo.toml': '[package]\nname = "x"\nversion = "0.1.2"\nedition = "2021"\n'
  }
  for (const [file, content] of Object.entries(targets)) {
    const dir = join(root, file.split('/').slice(0, -1).join('/'))
    if (dir !== root) {
      mkdirSync(dir, { recursive: true })
    }
    writeFileSync(join(root, file), content)
  }

  const changed = writeVersion('0.2.0', root)
  assert.equal(changed.length, 3)
  for (const file of Object.keys(targets)) {
    const after = readFileSync(join(root, file), 'utf8')
    assert.match(after, /"version": "0\.2\.0"|version = "0\.2\.0"/)
    // 其余内容不受影响
    assert.equal(after.split('\n').length, targets[file].split('\n').length)
  }
})

test('README 存在时同步版本徽章', (t) => {
  const root = tempProject(t, 'appm-version-readme-')
  const targets = {
    'package.json': '{\n  "name": "x",\n  "version": "0.1.2"\n}\n',
    'src-tauri/tauri.conf.json': '{\n  "productName": "x",\n  "version": "0.1.2"\n}\n',
    'src-tauri/Cargo.toml': '[package]\nname = "x"\nversion = "0.1.2"\n',
    'README.md': '# App-M\n\n![version](https://img.shields.io/badge/version-0.1.2-blue)\n'
  }
  for (const [file, content] of Object.entries(targets)) {
    const dir = join(root, file.split('/').slice(0, -1).join('/'))
    if (dir !== root) {
      mkdirSync(dir, { recursive: true })
    }
    writeFileSync(join(root, file), content)
  }

  const changed = writeVersion('0.2.0', root)
  assert.deepEqual(changed, ['package.json', 'src-tauri/tauri.conf.json', 'src-tauri/Cargo.toml', 'README.md'])
  const readme = readFileSync(join(root, 'README.md'), 'utf8')
  assert.match(readme, /badge\/version-0\.2\.0-blue/)
})
