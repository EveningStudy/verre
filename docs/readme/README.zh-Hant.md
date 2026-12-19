<p align="center">
  <img src="../../apps/desktop/icon.svg" width="80" height="80" alt="Verre 圖示">
</p>

<h1 align="center">Verre</h1>

<p align="center">
  用一個輕量、乾淨的視窗，操作你電腦上已經裝好的程式設計代理。
</p>

<p align="center">
  <a href="https://github.com/EveningStudy/verre/releases"><strong>下載安裝</strong></a> ·
  <a href="../remote.md">遠端存取</a> ·
  <a href="../ARCHITECTURE.md">架構說明</a> ·
  <a href="../../CONTRIBUTING.md">參與貢獻</a>
</p>

<p align="center">
  <a href="../../README.md">English</a> ·
  <a href="README.zh-CN.md">简体中文</a> ·
  <strong>繁體中文</strong> ·
  <a href="README.ja.md">日本語</a> ·
  <a href="README.ko.md">한국어</a> ·
  <a href="README.es.md">Español</a> ·
  <a href="README.de.md">Deutsch</a> ·
  <a href="README.fr.md">Français</a>
</p>

<p align="center">
  <img src="../images/zh-Hant/hero.webp" width="100%" alt="T3 Chat 深色主題下的 Verre，顯示 Codex 對話與工具日誌">
</p>

**Verre**（法文「玻璃」，讀作 vair）是一款輕量原生介面，預設支援 **24 個內建程式設計代理**——涵蓋 **Claude Code**、**Codex**、**Cursor**、**Antigravity**、**Gemini CLI**、**DeepSeek Harness**、**Grok**、**GitHub Copilot**、**OpenCode**、**Cline**、**CodeBuddy / WorkBuddy**、**Kiro**、**Devin**、**Pi**、**TRAE CLI**、**Rovo CLI** 等工具，以及任何支援 [Agent Client Protocol](https://agentclientprotocol.com)（ACP）的代理，介面參照 [T3 Code](https://github.com/pingdotgg/t3code) 設計。

## 為什麼叫「玻璃」

- **像玻璃般透明直達。** 你的輸入一字不改送往官方原生程式——不注入系統提示詞、不加包裝，也不安插額外工具或 MCP。`CLAUDE.md`、`config.toml`、hooks、skills、自訂閘道與訂閱額度皆與終端機相同，且可隨時開啟原始日誌面板核對每一筆通訊。唯一由 Verre 自行撰寫的請求是選用的自動標題，預設關閉。
- **原生輕量架構。** 單一 Rust 核心（約 14 MB）搭配系統 WebView（待機約 40 MB 記憶體，無 Electron 與 Node），內建唯讀 Git Diff、10 款可自訂主題、選用離線語音輸入與 8 種介面語言。
- **零痕跡，退出即淨。** 自身資料只存放在 `~/.verre`（可用 `VERRE_HOME` 更改）和你在**設定 → 儲存空間**選的資料夾，其他工具的資料庫一律唯讀開啟，絕不往專案資料夾寫入隱藏設定；結束時自動清理所有子程序樹；改名或刪除對話時走該代理自己的指令，與你在它裡面操作相同；Verre 自身資料會自動清理，並在**設定 → 儲存空間**分項列出；刪除程式與這些資料夾即完全移除；若開啟了**登入時在背景啟動**，請先關閉。
- **跨代理共用單一側邊欄。** 統一瀏覽 Verre、各家桌面版與 CLI 的本機紀錄，支援中英文全文檢索，並能直接展開由代理啟動的關聯子工作階段（如 Claude Code 執行的 `codex exec`）。
- **手機與多裝置私密遠控。** 支援同一 Wi-Fi 區域網路、Tailscale Serve 或自建 HTTPS 反向代理，從手機、平板或另一台電腦隨時檢視對話、核准權限並中途插話；HTTPS 下支援手機加入主畫面與推播通知（見下方[連接手機或其他裝置](#連接手機或其他裝置)）。

## 介面一覽

**10 款內建與自訂主題**

![外觀設定頁面展示全部 10 款內建主題](../images/zh-Hant/themes.webp)

<details>
<summary>展開更多截圖：原始通訊日誌、權限核准與關聯子工作階段</summary>

#### 原始通訊日誌與啟動命令列

![Codex 對話旁展開的原始通訊日誌面板](../images/zh-Hant/raw-log.webp)

#### 權限核准卡片與暖白紙感主題

![Devin 權限請求與暖白紙感淺色主題](../images/zh-Hant/permission.webp)

#### Claude Code 發起的關聯子工作階段

![Claude Code 對話右側展開的 Codex 子工作階段](../images/zh-Hant/linked-child.webp)

</details>

## 支援的代理

Verre 直接透過各家官方協定啟動代理，完整保留你既有的設定、登入狀態與工具能力：

| 代理 | 協定 | 完整保留的本機設定 |
|---|---|---|
| **Claude Code** | `claude -p`（雙向 `stream-json`） | `CLAUDE.md`、hooks、skills、外掛、MCP、登入態 |
| **Codex** | `codex app-server` | `~/.codex/config.toml`、ChatGPT / API 登入、自訂供應商、MCP |
| **22 個內建 ACP 代理**<br>Cursor、Antigravity、Gemini CLI、GitHub Copilot、DeepSeek Harness、Grok、OpenCode、Cline、CodeBuddy / WorkBuddy、Qwen Code、Kimi Code、Kiro、Devin、Pi、TRAE CLI、Rovo CLI、Goose、Factory Droid、Amp、Auggie、Mistral Vibe、Kilo | 官方 ACP（`acp` / `--acp` / `acp serve` / `--profile acp`）與社群 ACP 轉接器（`amp-acp`、`pi-acp`） | 各代理自身的工具、設定與驗證狀態 |
| **自訂 ACP** | 任意 stdio ACP 命令 | 可於**設定 → 代理**新增 |

## 安裝

前往 [Releases](https://github.com/EveningStudy/verre/releases) 下載桌面安裝檔或無視窗版 `verre` CLI：

- **Windows：** NSIS 安裝檔（`*-setup.exe`）與可攜式 `verre` CLI。
- **macOS：** Apple Silicon 與 Intel 版 `.dmg` / `.app` 及 `verre` CLI。
- **Linux：** `.deb` 與 `.AppImage`（x86_64），以及靜態連結的 `verre` CLI（x86_64 與 ARM64，Alpine 等 musl 系統也能直接執行）。

Verre 的資料都在 `~/.verre`。快速對話和語音模型可以在**設定 → 儲存空間**換到其他磁碟；想把其餘資料也搬走，或在 Windows 解除安裝時一併刪除，請見[資料目錄](../desktop.md#data-folder)。

發行版已內建自動更新簽章，尚未購置商業作業系統程式碼簽章憑證：

- **Windows SmartScreen：** 點選**更多資訊** → **仍要執行**。
- **macOS Gatekeeper：** 若系統提示無法驗證開發者，請在終端機執行 `xattr -cr /Applications/Verre.app`。

### 無視窗模式（Headless）

不開啟桌面視窗，直接透過瀏覽器使用同一個核心：

```sh
verre serve --open
```

常用工具：`verre agents`、`verre threads`、`verre show <thread-id>` 與 `verre probe`。開始前請確保本機已安裝並登入至少一個受支援的代理。

## 連接手機或其他裝置

Verre 與程式設計代理皆執行於你的主機（電腦或伺服器），**不需另外下載手機 App**。在主機開啟 **設定 → 遠端存取**，選擇連線方式後，以手機掃碼或於其他裝置輸入配對碼即可連線：

| 使用情境 | 在 Verre 選擇 | 特點 |
|---|---|---|
| **同一 Wi-Fi（最快，零設定）** | **區域網路** | 手機瀏覽器掃碼即用，免裝額外軟體（僅限可信區域網路，不支援推播通知） |
| **外出 / 行動網路存取（推薦）** | **Tailscale Serve** | 透過個人加密私網（HTTPS）隨時連線，支援**加入主畫面、推播通知與語音輸入** |
| **自有網域 / Linux 伺服器** | **HTTPS 反向代理** | 以 Caddy / Nginx 反代至 `127.0.0.1:47600`（無視窗主機可執行 `verre serve --remote-url https://你的網域`） |

- **手機 / 平板（iOS & Android）：** 掃碼或開啟連結並輸入配對碼即可使用。透過 **Tailscale 或 HTTPS 反代**連線時，可加入桌面全螢幕使用並接收通知：
  - **iPhone / iPad（Safari）：** 點選分享按鈕 → **加入主畫面**，從主畫面圖示開啟並依提示再次配對，再於 **設定 → 通知** 開啟**在這台裝置上通知**。
  - **Android（Chrome）：** 點選右上角 `⋮` → **安裝應用程式**（或加入主畫面），隨後開啟**在這台裝置上通知**。
- **另一台電腦（Windows / macOS / Linux）：** 可直接用瀏覽器開啟主機位址配對；亦可在桌面版開啟 **設定 → 遠端存取 → 連接其他 Verre 主機** 輸入對方 HTTPS 位址，以獨立視窗連線（主機於 HTTPS 下可另行簽發**主機管理**配對碼，授權受信任裝置遠端新增專案與切換代理）。

<p align="center">
  <img src="../images/zh-Hant/phone.webp" width="220" alt="手機版面中的互動式選項卡片">
</p>

> 詳細步驟（Tailscale 設定、Caddy 範例、無視窗伺服器 SSH 通道與權限邊界）請見 **[遠端存取指南](../remote.md)**。

## 從原始碼建置

需要穩定版 Rust（見 [rust-toolchain.toml](../../rust-toolchain.toml)）、Node.js 24 與 pnpm 10（Linux 系統套件需求見 [docs/desktop.md](../desktop.md)）。

```sh
# 1. 建置 Web 介面（編譯時會自動嵌入 Rust 核心）
pnpm --dir apps/web install --frozen-lockfile
pnpm --dir apps/web build

# 2. 打包桌面安裝程式（或僅建置下方的無視窗 CLI）
cd apps/desktop
pnpm dlx @tauri-apps/cli build

# 僅建置無視窗 CLI
cargo build --release -p verre-cli --features claude,codex,acp,antigravity-store
./target/release/verre serve --open
```

提交 PR 前請確認下列檢查全部通過：

```sh
pnpm --dir apps/web check:i18n
pnpm --dir apps/web typecheck
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## 文件

- [遠端存取指南](../remote.md) — Tailscale Serve、HTTPS 反向代理、區域網路與配對權限邊界
- [架構文件](../ARCHITECTURE.md) — 核心設計、資料儲存結構與可驗證測試（英文）
- [WebSocket / RPC 協定](../API.md) — 前後端通訊契約（英文）
- [桌面殼層文件](../desktop.md) — Tauri 2 建置、各平台打包與圖示產生（英文）
- [安全性政策](../../SECURITY.md) — 資料邊界、遮罩規則與漏洞回報（英文）
- [Antigravity 說明](../agents/antigravity.md) & [驗收清單](../ACCEPTANCE.md)（英文）

## 致謝

- [T3 Code](https://github.com/pingdotgg/t3code) — 介面與互動設計基準；依其 MIT 授權移植之展示層元件清單列於 [THIRD_PARTY_NOTICES.md](../../apps/web/THIRD_PARTY_NOTICES.md)。
- [Agent Client Protocol](https://agentclientprotocol.com) — 讓單一客戶端能一致連接各類程式設計代理。

## 授權條款

[MIT](../../LICENSE)
