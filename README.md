<p align="center">
  <img src="apps/desktop/icon.svg" width="80" height="80" alt="Verre icon">
</p>

<h1 align="center">Verre</h1>

<p align="center">
  One fast, clean window for every coding agent on your machine.
</p>

<p align="center">
  <a href="https://github.com/EveningStudy/verre/releases"><strong>Download</strong></a> ·
  <a href="docs/remote.md">Remote access</a> ·
  <a href="docs/ARCHITECTURE.md">Architecture</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

<p align="center">
  <strong>English</strong> ·
  <a href="docs/readme/README.zh-CN.md">简体中文</a> ·
  <a href="docs/readme/README.zh-Hant.md">繁體中文</a> ·
  <a href="docs/readme/README.ja.md">日本語</a> ·
  <a href="docs/readme/README.ko.md">한국어</a> ·
  <a href="docs/readme/README.es.md">Español</a> ·
  <a href="docs/readme/README.de.md">Deutsch</a> ·
  <a href="docs/readme/README.fr.md">Français</a>
</p>

<p align="center">
  <img src="docs/images/en/hero.webp" width="100%" alt="Verre with T3 Chat dark theme showing a Codex thread">
</p>

**Verre** (French for "glass") is a lightweight native UI for **24 built-in coding agents** — including **Claude Code**, **Codex**, **Cursor**, **Antigravity**, **Gemini CLI**, **DeepSeek Harness**, **Grok**, **GitHub Copilot**, **OpenCode**, **Cline**, **CodeBuddy / WorkBuddy**, **Kiro**, **Devin**, **Pi**, **TRAE CLI**, and **Rovo CLI** — plus any [Agent Client Protocol](https://agentclientprotocol.com) (ACP) tool, styled after [T3 Code](https://github.com/pingdotgg/t3code).

## Why Verre

- **Transparent like glass.** Prompts go straight to the official agent binary untouched — no injected system instructions, wrappers, tools, or MCP servers. `CLAUDE.md`, `config.toml`, hooks, skills, custom gateways, and rate limits work just like the terminal, and any thread's raw wire log lets you inspect every frame. The only request Verre writes itself is the optional automatic title, off by default.
- **Light native stack.** One Rust core (~14 MB binary) and OS WebView (~40 MB idle RAM, zero Electron or Node), with read-only Git diffs, 10 built-in & custom themes, optional offline voice input, and 8 UI languages.
- **Zero footprint, clean exit.** Verre writes only inside `~/.verre` (`VERRE_HOME` overrides) and the folders you choose in **Settings → Storage**, reads other tools' stores read-only, leaves projects untouched, and terminates its managed child tree on exit. Renaming or deleting a conversation runs the agent's own command, as if you did it there, and Verre cleans up its own data and itemizes it in **Settings → Storage**. Remove the app and those folders to uninstall completely; if **Start at sign-in** is on, turn it off first.
- **One sidebar across tools.** Browse local sessions from Verre, vendor desktop apps, and CLIs, search full transcripts across English and CJK, and jump straight into linked child sessions (such as Claude Code calling `codex exec`).
- **Private remote access.** Control your agents from a phone, tablet, or another computer over local Wi-Fi, Tailscale Serve, or your own HTTPS reverse proxy — with mobile app install, push notifications, remote approvals, and mid-turn steering (see [Connect from a phone or another device](#connect-from-a-phone-or-another-device)).

## Screenshots

**10 built-in & custom themes**

![Appearance settings showing all 10 built-in themes](docs/images/en/themes.webp)

<details>
<summary>More screenshots — raw wire log, approvals, and linked child sessions</summary>

#### Raw wire log & command line

![Raw wire log drawer next to a Codex thread](docs/images/en/raw-log.webp)

#### Approval card & Warm Paper theme

![Devin permission prompt in Warm Paper light theme](docs/images/en/permission.webp)

#### Linked child session

![Claude Code thread inspecting a child Codex session](docs/images/en/linked-child.webp)

</details>

## Supported agents

Verre launches each agent's official CLI interface directly with your existing configuration and sign-in:

| Agent | Protocol | What keeps working |
|---|---|---|
| **Claude Code** | `claude -p` (`stream-json`) | `CLAUDE.md`, hooks, skills, plugins, MCP, sign-in |
| **Codex** | `codex app-server` | `~/.codex/config.toml`, ChatGPT / API login, custom providers, MCP |
| **22 built-in ACP agents**<br>Cursor, Antigravity, Gemini CLI, GitHub Copilot, DeepSeek Harness, Grok, OpenCode, Cline, CodeBuddy / WorkBuddy, Qwen Code, Kimi Code, Kiro, Devin, Pi, TRAE CLI, Rovo CLI, Goose, Factory Droid, Amp, Auggie, Mistral Vibe, Kilo | Official ACP (`acp` / `--acp` / `acp serve` / `--profile acp`) and community ACP adapters (`amp-acp`, `pi-acp`) | Each agent's native tools, settings, and auth |
| **Custom ACP** | Any stdio ACP command | Added in **Settings → Agents** |

## Install

Download desktop installers or the headless `verre` CLI from [Releases](https://github.com/EveningStudy/verre/releases):

- **Windows:** NSIS installer (`*-setup.exe`) and portable `verre` CLI.
- **macOS:** Apple Silicon & Intel `.dmg` / `.app`, plus `verre` CLI.
- **Linux:** `.deb` and `.AppImage` (x86_64), plus a static `verre` CLI for x86_64 and ARM64 that also runs on Alpine and other musl systems.

Verre keeps its data in `~/.verre`. Quick chats and voice models can move to another drive in **Settings → Storage**. To move the rest, or to remove it when uninstalling on Windows, see [Data folder](docs/desktop.md#data-folder).

Builds are signed for Verre's built-in updater, not yet with commercial OS code-signing certificates:

- **Windows SmartScreen:** click **More info** → **Run anyway**.
- **macOS Gatekeeper:** if blocked as unverified, run `xattr -cr /Applications/Verre.app`.

### Headless server

Run the same core without a window and open the UI in any browser:

```sh
verre serve --open
```

CLI utilities: `verre agents`, `verre threads`, `verre show <thread-id>`, and `verre probe`. Make sure at least one supported agent is installed and signed in on your machine.

## Connect from a phone or another device

Verre and your coding agents run on the host computer (or server) — **no separate mobile app download is needed**. On the host, open **Settings → Remote access**, pick a connection mode, and connect your other device via QR code or pairing code:

| Scenario | Mode in Verre | What you get |
|---|---|---|
| **Same Wi-Fi (fastest, zero setup)** | **Local network** | Scan the QR code in your phone browser on a trusted Wi-Fi network (no push notifications) |
| **Away from home / mobile data (recommended)** | **Tailscale Serve** | Encrypted HTTPS over your private tailnet; works anywhere and supports **Home Screen app install, push notifications, and voice input** |
| **Your own domain / Linux server** | **HTTPS reverse proxy** | Proxy your domain to `127.0.0.1:47600` (headless servers: `verre serve --remote-url https://your-domain`, then `verre pair`) |

- **Phone or tablet (iOS / Android):** Scan the QR code (or open the URL and enter the pairing code). Over **Tailscale or an HTTPS proxy**, you can install Verre as a full-screen app with push notifications:
  - **iPhone / iPad (Safari):** Tap **Share → Add to Home Screen**, open it from the icon (pair once more if prompted), then enable **Settings → Notifications → Notifications on this device**.
  - **Android (Chrome):** Tap **⋮ → Install app** (or **Add to Home screen**), then enable **Notifications on this device**.
- **Another computer (Windows / macOS / Linux):** Open the host URL in any browser, or add the host in the Verre desktop app under **Settings → Remote access → Other hosts** and switch to it at the top of the sidebar, in the same window. Over HTTPS, the host can also issue an optional **Host management** pairing code so a trusted device can add projects and toggle agents.

<p align="center">
  <img src="docs/images/en/phone.webp" width="220" alt="Mobile layout showing interactive question choices">
</p>

> Full setup checklist (Tailscale DNS/HTTPS, Caddy config, headless SSH tunneling, and permission boundaries): **[Remote access guide](docs/remote.md)**.

## Build from source

Requires stable Rust ([rust-toolchain.toml](rust-toolchain.toml)), Node.js 24, and pnpm 10 (see [docs/desktop.md](docs/desktop.md) for Linux packages).

```sh
# 1. Web UI (embedded into Rust core at build time)
pnpm --dir apps/web install --frozen-lockfile
pnpm --dir apps/web build

# 2. Desktop installers (or headless CLI below)
cd apps/desktop
pnpm dlx @tauri-apps/cli build

# Headless CLI only
cargo build --release -p verre-cli --features claude,codex,acp,antigravity-store
./target/release/verre serve --open
```

Checks before opening a PR:

```sh
pnpm --dir apps/web check:i18n
pnpm --dir apps/web typecheck
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Documentation

- [Remote access](docs/remote.md) — Tailscale Serve, custom HTTPS reverse proxy, local network, device pairing boundaries
- [Architecture](docs/ARCHITECTURE.md) — Core design, storage layout, verifiable cleanliness tests
- [WebSocket / RPC API](docs/API.md) — UI wire contract
- [Desktop shell](docs/desktop.md) — Tauri 2 build, platform packaging, icons
- [Security policy](SECURITY.md) — Data boundaries, redaction rules, reporting vulnerabilities
- [Antigravity notes](docs/agents/antigravity.md) & [Acceptance checklist](docs/ACCEPTANCE.md)

## Acknowledgements

- [T3 Code](https://github.com/pingdotgg/t3code) — UI/UX baseline and MIT-licensed presentational components listed in [apps/web/THIRD_PARTY_NOTICES.md](apps/web/THIRD_PARTY_NOTICES.md).
- [Agent Client Protocol](https://agentclientprotocol.com) — unified stdio client protocol across coding agents.

## License

[MIT](LICENSE)
