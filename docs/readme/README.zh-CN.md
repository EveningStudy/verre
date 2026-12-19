<p align="center">
  <img src="../../apps/desktop/icon.svg" width="80" height="80" alt="Verre 图标">
</p>

<h1 align="center">Verre</h1>

<p align="center">
  用一个轻量、干净的窗口，驱动你电脑上已经装好的编程代理。
</p>

<p align="center">
  <a href="https://github.com/EveningStudy/verre/releases"><strong>下载安装</strong></a> ·
  <a href="../remote.md">远程访问</a> ·
  <a href="../ARCHITECTURE.md">架构说明</a> ·
  <a href="../../CONTRIBUTING.md">参与贡献</a>
</p>

<p align="center">
  <a href="../../README.md">English</a> ·
  <strong>简体中文</strong> ·
  <a href="README.zh-Hant.md">繁體中文</a> ·
  <a href="README.ja.md">日本語</a> ·
  <a href="README.ko.md">한국어</a> ·
  <a href="README.es.md">Español</a> ·
  <a href="README.de.md">Deutsch</a> ·
  <a href="README.fr.md">Français</a>
</p>

<p align="center">
  <img src="../images/zh/hero.webp" width="100%" alt="T3 Chat 深色主题下的 Verre，展示 Codex 会话与工具日志">
</p>

**Verre**（法语“玻璃”，读作 vair）是一个轻量原生界面，默认支持 **24 个内置编程代理**——覆盖 **Claude Code**、**Codex**、**Cursor**、**Antigravity**、**Gemini CLI**、**DeepSeek Harness**、**Grok**、**GitHub Copilot**、**OpenCode**、**Cline**、**CodeBuddy / WorkBuddy**、**Kiro**、**Devin**、**Pi**、**TRAE CLI**、**Rovo CLI** 等主流工具，以及任意 [Agent Client Protocol](https://agentclientprotocol.com)（ACP）代理，界面参照 [T3 Code](https://github.com/pingdotgg/t3code) 打造。

## 为什么叫「玻璃」

- **像玻璃一样透明直达。** 你的输入原样传给官方原生程序——不注入系统提示词、不包一层工具，也不改动配置。`CLAUDE.md`、`config.toml`、hooks、skills、自定义网关和订阅额度全部照常工作，原始日志面板可随时核对每一帧收发。唯一由 Verre 自己写的请求是可选的自动标题，默认关闭。
- **原生轻量体验。** 单 Rust 核心（约 14 MB）搭配系统 WebView（空闲内存约 40 MB，无 Electron 与 Node），内置只读 Git Diff、10 套可定制主题、可选离线语音输入和 8 种界面语言。
- **零侵入，退出即净。** 自身数据只写在 `~/.verre`（可用 `VERRE_HOME` 改目录）和你在**设置 → 存储**里选的文件夹，只读打开各家历史库，绝不往项目里塞隐藏配置，退出时清理整棵子进程树；改名或删除对话走该代理自己的命令，和你在它里面操作一样；Verre 自己的数据会自动清理，并在**设置 → 存储**分项列出；删掉应用和这些文件夹即彻底卸载；开了**登录时在后台启动**的话先把它关掉。
- **跨代理同一侧边栏。** 统一浏览 Verre、官方桌面端和 CLI 的本地会话，支持中英文全文检索，并直接点开代理调用产生的关联子会话（例如 Claude Code 启动的 `codex exec`）。
- **手机与多设备私密远控。** 支持同一 Wi-Fi 局域网、Tailscale Serve 或自备 HTTPS 反向代理，从手机、平板或另一台电脑随时查看会话、审批权限并中途插话；HTTPS 下支持手机添加到主屏幕与推送提醒（见下方[连接手机或其他设备](#连接手机或其他设备)）。

## 界面一览

**10 套内置与自定义主题**

![外观设置页展示全部 10 套内置主题](../images/zh/themes.webp)

<details>
<summary>展开更多截图：原始通信日志、权限审批与关联子会话</summary>

#### 原始通信日志与启动命令行

![Codex 会话旁展开的原始通信日志面板](../images/zh/raw-log.webp)

#### 权限审批卡片与暖白纸感主题

![Devin 权限请求与暖白纸感浅色主题](../images/zh/permission.webp)

#### Claude Code 发起的关联子会话

![Claude Code 会话右侧展开的 Codex 子会话](../images/zh/linked-child.webp)

</details>

## 支持的代理

Verre 直接按各家官方协议拉起代理，并完整保留你本机的配置、登录态与可用功能：

| 代理 | 接入协议 | 完整保留的本机配置 |
|---|---|---|
| **Claude Code** | `claude -p`（双向 `stream-json`） | `CLAUDE.md`、hooks、skills、插件、MCP、登录态 |
| **Codex** | `codex app-server` | `~/.codex/config.toml`、ChatGPT / API 登录、自定义网关、MCP |
| **22 个内置 ACP 代理**<br>Cursor、Antigravity、Gemini CLI、GitHub Copilot、DeepSeek Harness、Grok、OpenCode、Cline、CodeBuddy / WorkBuddy、Qwen Code、Kimi Code、Kiro、Devin、Pi、TRAE CLI、Rovo CLI、Goose、Factory Droid、Amp、Auggie、Mistral Vibe、Kilo | 官方 ACP（`acp` / `--acp` / `acp serve` / `--profile acp`）与社区 ACP 桥接器（`amp-acp`、`pi-acp`） | 各代理自身的工具、设置与认证状态 |
| **自定义 ACP** | 任意 stdio ACP 命令 | 在**设置 → 代理**中自行添加 |

## 安装

前往 [Releases](https://github.com/EveningStudy/verre/releases) 下载对应平台的桌面安装包或无窗口版 `verre` CLI：

- **Windows：** NSIS 安装包（`*-setup.exe`）与独立 `verre` CLI。
- **macOS：** Apple Silicon 与 Intel 版本的 `.dmg` / `.app` 与 `verre` CLI。
- **Linux：** `.deb` 与 `.AppImage`（x86_64），以及静态链接的 `verre` CLI（x86_64 和 ARM64，Alpine 等 musl 系统也能直接运行）。

Verre 的数据都在 `~/.verre`。快速对话和语音模型可以在**设置 → 存储**里换到其他磁盘；想把其余数据也搬走，或在 Windows 卸载时一并删除，见[数据目录](../desktop.md#data-folder)。

发布包已启用应用内自动更新签名，暂未购买商业 OS 代码签名证书：

- **Windows SmartScreen：** 点击**更多信息** → **仍要运行**。
- **macOS Gatekeeper：** 如提示未验证开发者，在终端运行 `xattr -cr /Applications/Verre.app`。

### 无窗口模式（Headless）

不启桌面窗口，直接在浏览器里使用同一个本地核心：

```sh
verre serve --open
```

常用命令：`verre agents`、`verre threads`、`verre show <thread-id>` 与 `verre probe`。开始前请确保本机已装好并登录至少一个受支持的代理。

## 连接手机或其他设备

Verre 和编程代理都运行在你的主机（电脑或服务器）上，**不需要单独下载手机 App**。在主机打开 **设置 → 远程访问**，选一种连接方式后，用手机扫码或在其他设备输入配对码即可连接：

| 使用场景 | 在 Verre 里选 | 特点 |
|---|---|---|
| **同一 Wi-Fi（最快，零配置）** | **局域网** | 手机浏览器扫码即用，无需装额外软件（仅限可信局域网，不支持推送提醒） |
| **出门 / 手机流量访问（推荐）** | **Tailscale Serve** | 走自己的私密加密网络（HTTPS），在外也能连，支持**添加到主屏幕、推送提醒和语音输入** |
| **自有域名 / Linux 服务器** | **HTTPS 反向代理** | 用 Caddy / Nginx 反代到 `127.0.0.1:47600`（无窗口主机可运行 `verre serve --remote-url https://你的域名`） |

- **手机 / 平板（iOS & Android）：** 扫码或打开链接输入配对码即可使用。通过 **Tailscale 或 HTTPS 反代**连接时，可像原生 App 一样全屏使用并收通知：
  - **iPhone / iPad（Safari）：** 点底部分享按钮 → **添加到主屏幕**，从桌面图标打开后按提示再配对一次，然后在 **设置 → 提醒与通知** 里开启**在这台设备上通知**。
  - **Android（Chrome）：** 点右上角菜单 `⋮` → **安装应用**（或添加到主屏幕），随后开启**在这台设备上通知**。
- **另一台电脑（Windows / macOS / Linux）：** 可直接用浏览器打开主机地址并配对；也可以在本机安装 Verre 桌面端，在 **设置 → 远程访问 → 连接其他 Verre 主机** 输入对方 HTTPS 地址，用独立窗口连接（主机在 HTTPS 下还可单独签发**主机管理**配对码，授权受信任设备远程添加项目与切换代理）。

<p align="center">
  <img src="../images/zh/phone.webp" width="220" alt="手机端布局中的交互式选项卡片">
</p>

> 详细步骤（Tailscale 一次性配置、Caddy 示例、无窗口服务器 SSH 隧道与安全边界）见 **[远程访问指南](../remote.md)**。

## 从源码构建

需要稳定版 Rust（见 [rust-toolchain.toml](../../rust-toolchain.toml)）、Node.js 24 与 pnpm 10（Linux 系统依赖见 [docs/desktop.md](../desktop.md)）。

```sh
# 1. 构建 Web 界面（编译期自动内嵌进 Rust 核心）
pnpm --dir apps/web install --frozen-lockfile
pnpm --dir apps/web build

# 2. 打包桌面客户端（或仅编译下方的无窗口 CLI）
cd apps/desktop
pnpm dlx @tauri-apps/cli build

# 仅编译无窗口 CLI
cargo build --release -p verre-cli --features claude,codex,acp,antigravity-store
./target/release/verre serve --open
```

提交 PR 前请确认以下检查全部通过：

```sh
pnpm --dir apps/web check:i18n
pnpm --dir apps/web typecheck
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## 文档

- [远程访问指南](../remote.md) — Tailscale Serve、HTTPS 反向代理、局域网与配对权限边界
- [架构说明](../ARCHITECTURE.md) — 核心设计、目录结构与可验证测试（英文）
- [WebSocket / RPC 协议](../API.md) — 前后端通信接口契约（英文）
- [桌面端说明](../desktop.md) — Tauri 2 构建、多平台打包与图标生成（英文）
- [安全与数据边界](../../SECURITY.md) — 脱敏规则、存储清单与漏洞反馈（英文）
- [Antigravity 说明](../agents/antigravity.md) & [验收清单](../ACCEPTANCE.md)（英文）

## 致谢

- [T3 Code](https://github.com/pingdotgg/t3code) — 界面与交互设计基准；遵循 MIT 许可移植的展示层组件列于 [THIRD_PARTY_NOTICES.md](../../apps/web/THIRD_PARTY_NOTICES.md)。
- [Agent Client Protocol](https://agentclientprotocol.com) — 让单个客户端统一接入各类编程代理。

## 许可证

[MIT](../../LICENSE)
