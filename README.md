<div align="center">

# App-M 应用管理器

**把散落在各个项目里的启动命令收进一个桌面窗口：一键启动 / 关闭 / 重启，实时看清每个服务的 CPU、内存、网络与日志。**

[![CI](https://github.com/qingfengCode/app-m/actions/workflows/ci.yml/badge.svg)](https://github.com/qingfengCode/app-m/actions/workflows/ci.yml)
![version](https://img.shields.io/badge/version-0.1.8-blue)
![platform](https://img.shields.io/badge/platform-Windows%2010%2F11-0078d4)
![tauri](https://img.shields.io/badge/Tauri-2-24c8db)
![vue](https://img.shields.io/badge/Vue-3-42b883)
![license](https://img.shields.io/badge/license-MIT-green)

<img src="docs/screenshots/main-window.png" alt="App-M 主界面" />

</div>

后台跑着五六个 `npm run dev`、`go run .` 的时候，谁还记得哪个窗口对应哪个服务、哪个服务已经悄悄挂了？App-M 把「启动命令 + 工作目录 + 就绪探测 + 健康检查」存成一条配置，之后启动、关闭、看日志、看资源占用都在一个窗口里完成。关掉窗口它会缩到系统托盘，后台常驻监控，进程退出、健康检查触发重启时发系统通知。

## 界面预览

| 卡片视图 | 运行日志 |
| --- | --- |
| ![卡片视图](docs/screenshots/cards.png) | ![运行日志](docs/screenshots/logs.png) |
| **资源监控**（CPU / 内存 / 网络 近一小时趋势） | **暗色主题** |
| ![资源监控](docs/screenshots/monitor.png) | ![暗色主题](docs/screenshots/dark-theme.png) |

> 截图中为演示数据，仅用于展示界面效果。

**目录**：[界面预览](#界面预览) · [功能特性](#功能特性) · [技术栈](#技术栈) · [环境要求](#环境要求) · [快速开始](#快速开始) · [代码检查](#代码检查) · [打包发版](#打包发版) · [使用说明](#使用说明) · [项目结构](#项目结构) · [代码约定](#代码约定) · [常见问题](#常见问题) · [数据存储](#数据存储) · [许可证](#许可证)

## 功能特性

### 应用管理

- 一键启动 / 停止 / 重启，支持批量启动全部与批量停止全部；停止时优先优雅退出，控制台进程无窗口可接收信号时自动强制结束进程树
- 按分组归类、拖拽调整顺序，卡片与列表两种视图可随时切换
- 每条应用可配置启动命令、工作目录、环境变量、启动延迟、标签颜色与描述
- 应用「更多」菜单可直接用系统文件管理器打开工作目录；静态服务器打开文件根目录
- 可设置「随管理器启动」，App-M 打开时自动拉起指定应用

<img src="docs/screenshots/app-form.png" width="640" alt="应用配置表单" />

### 进程监控

- **按应用聚合整棵进程树**的 CPU / 内存占用——`npm run dev` 这类一次拉起六七个进程的应用不再被严重低估
- 网络上下行速率统计（Windows）
- 近 1 小时资源占用趋势图表，支持 1 小时 / 30 分钟 / 10 分钟三档时间范围
- 系统全局 CPU / 内存概览与运行 / 停止应用计数

### 后台常驻监控

- 退出检测、自动重启、指标采样全部在 Rust 后台任务中执行（每 2 秒一轮）
- 窗口缩到托盘、界面没打开，都不影响监控与自动重启能力
- 托盘菜单提供「显示主窗口 / 退出」

### 自动重启

- **文件变更自动重启**：监控指定目录，文件变更后防抖重启应用
- **退出自动重启**：进程意外退出时自动拉起（手动停止不会触发）
- **健康检查**：进程还在但探测失败（服务僵死）时自动重启，带 30 秒冷却与每小时次数上限；应用列表实时显示健康 / 连续失败次数 / 近一小时自动重启次数

### 启动编排

- 就绪探测支持 **TCP 端口 / HTTP 地址 / 日志关键字**三种方式，探测通过才算启动完成
- 批量启动与随管理器启动会等上一个应用**真正就绪**再启动下一个，替代固定延迟盲等
- 探测配置不完整时直接拒绝保存，避免界面永久停在「启动中」或健康检查静默失效

### 稳定性保护

- 退出自动重启带 10 秒退避与每小时 10 次上限，命令写错时不会陷入无限重启风暴
- 记录进程创建时间用于校验 PID 身份，避免 Windows 回收 PID 后误操作到无关进程
- 强制关闭调用 `taskkill /F /T` 结束整棵子进程树，不留孤儿进程
- 普通停止会先尝试优雅关闭；控制台进程没有窗口可接收关闭信号时，自动回退为结束整棵进程树，不需要再手动强制关闭
- 子进程统一纳入 Windows Job Object，App-M 退出时随之下线，不在后台留下无人管理的服务

### 静态服务器

内置静态文件服务器，不用为了预览一份前端产物再去装 `serve` / `http-server`：

- 支持 SPA 模式与反向代理规则（类似 Vite 的 proxy 配置）
- 流式响应文件，完整支持单区间 `Range` / `ETag` 条件请求（304）/ `HEAD`，托管大文件时内存占用与文件大小无关
- 反向代理透传 3xx 与多值响应头（`Set-Cookie` 不再丢失）、保留尾部斜杠、支持 WebSocket 子协议与鉴权头转发，请求体流式转发
- **默认只监听 127.0.0.1**，需要同网段访问时在应用设置里打开「局域网访问」
- 端口可配置，启动后可直接从界面打开访问地址

![静态服务器配置](docs/screenshots/static-server.png)

### 运行日志

- 实时捕获 stdout / stderr，ANSI 颜色正常渲染
- 支持按级别筛选、关键词搜索、暂停拉取、复制和一键切换自动换行
- 内存中滚动保留最多 2000 条，可一键清空
- 同时按应用落盘到 `~/.app-m/logs/`，单文件超过 5MB 自动轮转；重启后自动回填历史日志，界面上可一键定位日志文件

### 系统工具箱

| 能力 | 说明 |
| --- | --- |
| 查找进程 | 按名称关键词搜索进程，查看 PID / CPU / 内存，可一键终止 |
| 查找端口 | 按端口号反查占用进程与监听地址 |
| 终止进程 | 输入 PID 强制终止，同时结束其所有子进程 |
| Hosts 管理 | 编辑 / 启停条目，写入前自动备份原文件 |
| DNS 缓存刷新 | 一键执行 `ipconfig /flushdns` |

![系统工具箱](docs/screenshots/toolkit.png)

### 数据持久化

- 应用配置保存于 `~/.app-m/apps.json`，支持配置导入 / 导出
- 重新打开时按 PID + 进程创建时间校验应用是否仍在运行，并回填历史日志

## 技术栈

| 部分 | 技术 |
| ---- | ---- |
| 桌面框架 | Tauri 2 |
| 前端 | Vue 3 (`<script setup>`) + TypeScript |
| UI 组件 | Element Plus |
| 构建工具 | Vite 6 |
| 后端 | Rust（axum、sysinfo、notify、serde） |

## 环境要求

- Windows 10 / 11
- Node.js 18+ 与 npm
- Rust（stable）与 Cargo
- WebView2 运行时（Windows 11 已内置；Windows 10 可能需要单独安装）与 MSVC Build Tools

## 快速开始

```bash
# 安装依赖
npm install

# 启动桌面应用（开发模式，自动带上 Vite 开发服务器）
npm run tauri dev

# 仅启动前端开发服务器
npm run dev
```

构建：

```bash
npm run build         # 前端类型检查 + 打包前端资源
npm run tauri build   # 构建桌面应用与安装包
```

## 代码检查

```bash
npm run lint         # 前端类型检查（vue-tsc）
npm run fmt:check    # Rust 格式检查（cargo fmt）
npm run clippy       # Rust 静态检查（clippy -D warnings）
npm run test         # Rust 单元测试
npm run test:scripts # 构建脚本的单元测试（node --test）

npm run check        # 以上全部跑一遍，提交前建议执行
```

CI（[`.github/workflows/ci.yml`](.github/workflows/ci.yml)）会执行同样的检查，前后端分开跑。

## 打包发版

版本号同时存在于 `package.json`、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml`，
且 Tauri 在构建时读取它写入安装包，因此必须**先升版本再打包**：同版本号的安装包在 Windows 上无法覆盖安装。
`npm run release` 把这两步合成一条命令：

```bash
npm run release                  # 末位 +1（0.1.3 → 0.1.4）后打包
npm run release -- minor         # 中间位 +1（0.1.3 → 0.2.0）
npm run release -- major         # 首位 +1（0.1.3 → 1.0.0）
npm run release -- 1.0.0         # 指定版本号后打包
npm run release -- --no-bump     # 不改版本，直接打包
npm run release -- --check       # 打包前先跑 npm run check
npm run release -- --dry-run     # 只打印将要执行的动作
```

打包完成后会列出主程序与安装包的路径、大小和 md5。只想改版本号不打包时用：

```bash
npm run version:set -- 0.1.3
```

## 使用说明

1. 点击「添加应用」，填写名称与启动命令（如 `npm run dev`），按需补充工作目录、分组与就绪探测。
2. 点击「启动」运行应用，列表 / 卡片上会实时显示 PID、运行时长、CPU、内存与进程数。
3. 「关闭」发送优雅关闭信号；进程不响应时用「强制关闭」结束整棵进程树。
4. 需要服务挂掉后自动拉起，在应用设置里打开「退出自动重启」；需要改代码即生效，打开「文件变更自动重启」。
5. 顶部工具栏可切换视图与主题、导入导出配置，或进入系统工具箱处理进程 / 端口 / Hosts 问题。

## 项目结构

```
src/                    前端（Vue 3）
  components/           应用卡片 / 列表项 / 配置弹窗 / 日志 / 监控图表 / 工具箱
  composables/          卡片与列表共用的展示字段
  types/                与后端对齐的类型定义
src-tauri/src/          后端（Rust）
  commands.rs           Tauri 命令入口与业务编排
  monitor.rs            后台监控：退出检测、健康检查、指标采样、自动重启
  static_server.rs      静态文件服务器与反向代理
  tools.rs              进程 / 端口 / Hosts 等系统工具箱实现
  models.rs             应用配置、日志环形缓冲、持久化
  job_object.rs         Windows Job Object 进程树管理
scripts/                版本同步与发版打包脚本
docs/screenshots/       README 配图
```

## 代码约定

- 文本文件统一 UTF-8 + LF（见 `.editorconfig` / `.gitattributes`），Rust 用 4 空格、前端用 2 空格。
- 提交前 `npm run check` 必须通过。
- 命令错误返回约定见 `src-tauri/src/commands.rs` 顶部注释：
  可预期的业务失败用 `Ok(CommandResult::error(..))`，意外的基础设施失败才用 `Err(String)`。
- release 版是无控制台的 GUI 程序，诊断信息一律写入 `~/.app-m/error.log`（不要用 `eprintln!`）。

## 常见问题

**启动后一直显示「启动中」？**
先检查就绪探测配置：选了「日志关键字」但关键字写错、或选了「TCP 端口」但端口填的是后端没监听的端口，都会一直等下去。改动配置后会立即重新探测。

**应用明明在跑，界面却显示「已停止」？**
App-M 通过回读 PID + 校验进程创建时间来判断身份。若进程是你在 App-M 之外手动启动的，它不会被接管；请在 App-M 里启动，或先结束外部进程再启动。

**为什么默认不能从局域网访问静态服务器？**
静态服务器的默认目录往往就是项目产物目录，默认只监听 `127.0.0.1` 可以避免整个目录被同网段机器读取。确实需要时在应用设置里打开「局域网访问」。

**关闭窗口后应用就不见了？**
默认关闭窗口即隐藏到系统托盘，进程继续在后台监控。真正退出请用托盘菜单的「退出」。

## 数据存储

| 内容 | 位置 |
| --- | --- |
| 应用配置 | `~/.app-m/apps.json` |
| 运行日志 | `~/.app-m/logs/<应用名>-<id>.log`（超过 5MB 轮转为 `.log.1`） |
| 错误日志 | `~/.app-m/error.log` |

配置导出格式为 JSON，与 `apps.json` 一致，可导入恢复。

## 许可证

本项目采用 [MIT 许可证](LICENSE)。
