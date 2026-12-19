<p align="center">
  <img src="../../apps/desktop/icon.svg" width="80" height="80" alt="Verre-Icon">
</p>

<h1 align="center">Verre</h1>

<p align="center">
  Ein schnelles, aufgeräumtes Fenster für alle Coding-Agenten auf deinem Rechner.
</p>

<p align="center">
  <a href="https://github.com/EveningStudy/verre/releases"><strong>Download</strong></a> ·
  <a href="../remote.md">Fernzugriff</a> ·
  <a href="../ARCHITECTURE.md">Architektur</a> ·
  <a href="../../CONTRIBUTING.md">Mitwirken</a>
</p>

<p align="center">
  <a href="../../README.md">English</a> ·
  <a href="README.zh-CN.md">简体中文</a> ·
  <a href="README.zh-Hant.md">繁體中文</a> ·
  <a href="README.ja.md">日本語</a> ·
  <a href="README.ko.md">한국어</a> ·
  <a href="README.es.md">Español</a> ·
  <strong>Deutsch</strong> ·
  <a href="README.fr.md">Français</a>
</p>

<p align="center">
  <img src="../images/de/hero.webp" width="100%" alt="Verre im dunklen T3-Chat-Theme mit einem Codex-Thread">
</p>

**Verre** (französisch für „Glas“, ausgesprochen „vair“) ist eine schlanke native Oberfläche für **24 integrierte Coding-Agenten** – darunter **Claude Code**, **Codex**, **Cursor**, **Antigravity**, **Gemini CLI**, **DeepSeek Harness**, **Grok**, **GitHub Copilot**, **OpenCode**, **Cline**, **CodeBuddy / WorkBuddy**, **Kiro**, **Devin**, **Pi**, **TRAE CLI** und **Rovo CLI** – sowie jedes [Agent Client Protocol](https://agentclientprotocol.com) (ACP)-Tool, angelehnt an [T3 Code](https://github.com/pingdotgg/t3code).

## Warum Verre

- **Durchsichtig wie Glas.** Eingaben gehen unverändert an das offizielle Binary – keine System-Prompts, keine Wrapper, keine extra MCP-Server. `CLAUDE.md`, `config.toml`, Hooks, Skills, eigene Gateways und Limits verhalten sich exakt wie im Terminal, und jedes Rohprotokoll zeigt jeden Frame live. Die einzige Anfrage, die Verre selbst formuliert, ist der optionale automatische Titel, standardmäßig aus.
- **Leichtes natives Fundament.** Ein Rust-Prozess (~14 MB Binary) plus System-WebView (~40 MB Ruhe-RAM, kein Electron oder Node), mit schreibgeschützten Git-Diffs, 10 integrierten & eigenen Themes, optionaler Offline-Spracheingabe und 8 UI-Sprachen.
- **Keine Spuren, sauberes Ende.** Verre schreibt nur nach `~/.verre` (`VERRE_HOME` überschreibt den Pfad) und in die Ordner, die Sie unter **Einstellungen → Speicher** wählen, liest fremde Stores strikt schreibgeschützt, lässt Projekte unberührt und beendet beim Schließen seine komplette Kindprozess-Hierarchie. Umbenennen oder Löschen einer Unterhaltung nutzt den eigenen Befehl des Agenten, als hätten Sie es dort getan, und Verre räumt seine eigenen Daten auf und schlüsselt sie unter **Einstellungen → Speicher** auf. App und diese Ordner löschen genügt zum Deinstallieren; ist **Bei der Anmeldung starten** aktiv, vorher ausschalten.
- **Eine Seitenleiste für alle Tools.** Durchsuche lokale Sitzungen aus Verre, offiziellen Desktop-Apps und CLIs in Englisch und CJK und springe direkt in verknüpfte Subsitzungen (etwa wenn Claude Code `codex exec` startet).
- **Privater Fernzugriff.** Steuere deine Agenten von Smartphone, Tablet oder einem anderen Rechner über lokales WLAN, Tailscale Serve oder deinen eigenen HTTPS-Reverse-Proxy – mit mobiler App-Installation, Push-Benachrichtigungen, Fernfreigaben und Nachsteuern laufender Züge (siehe [Von Smartphone oder anderem Gerät verbinden](#von-smartphone-oder-anderem-gerät-verbinden)).

## Screenshots

**10 integrierte & eigene Themes**

![Darstellungseinstellungen mit allen 10 integrierten Themes](../images/de/themes.webp)

<details>
<summary>Weitere Screenshots — Rohprotokoll, Freigaben und Subsitzungen</summary>

#### Rohprotokoll & Startbefehl

![Rohprotokoll-Panel neben einem Codex-Thread](../images/de/raw-log.webp)

#### Freigabekarte & Warmes-Papier-Theme

![Devin-Berechtigungsabfrage im hellen Theme Warmes Papier](../images/de/permission.webp)

#### Verknüpfte Subsitzung

![Claude-Code-Thread mit geöffneter Codex-Subsitzung](../images/de/linked-child.webp)

</details>

## Unterstützte Agenten

Verre startet direkt das offizielle CLI-Protokoll des jeweiligen Agenten mit deiner vorhandenen Konfiguration und Anmeldung:

| Agent | Protokoll | Was erhalten bleibt |
|---|---|---|
| **Claude Code** | `claude -p` (`stream-json`) | `CLAUDE.md`, Hooks, Skills, Plugins, MCP, Anmeldung |
| **Codex** | `codex app-server` | `~/.codex/config.toml`, ChatGPT-/API-Login, eigene Provider, MCP |
| **22 integrierte ACP-Agenten**<br>Cursor, Antigravity, Gemini CLI, GitHub Copilot, DeepSeek Harness, Grok, OpenCode, Cline, CodeBuddy / WorkBuddy, Qwen Code, Kimi Code, Kiro, Devin, Pi, TRAE CLI, Rovo CLI, Goose, Factory Droid, Amp, Auggie, Mistral Vibe, Kilo | Offizielles ACP (`acp` / `--acp` / `acp serve` / `--profile acp`) und Community-ACP-Adapter (`amp-acp`, `pi-acp`) | Eigene Tools, Einstellungen und Anmeldung des Agenten |
| **Eigenes ACP** | Beliebiger stdio-ACP-Befehl | Unter **Einstellungen → Agenten** hinzufügen |

## Installation

Desktop-Installer oder das fensterlose `verre`-CLI gibt es unter [Releases](https://github.com/EveningStudy/verre/releases):

- **Windows:** NSIS-Installer (`*-setup.exe`) und portables `verre`-CLI.
- **macOS:** `.dmg` / `.app` für Apple Silicon & Intel sowie `verre`-CLI.
- **Linux:** `.deb` und `.AppImage` (x86_64) sowie eine statische `verre`-CLI für x86_64 und ARM64, die auch auf Alpine und anderen musl-Systemen läuft.

Verre speichert seine Daten in `~/.verre`. Schnellchats und Sprachmodelle lassen sich unter **Einstellungen → Speicher** auf ein anderes Laufwerk verlegen. Wie Sie auch den Rest verlegen oder beim Deinstallieren unter Windows mitlöschen, steht unter [Datenordner](../desktop.md#data-folder).

Die Builds sind für den integrierten Updater signiert, tragen aber noch keine kommerziellen OS-Code-Signing-Zertifikate:

- **Windows SmartScreen:** **Weitere Informationen** → **Trotzdem ausführen** wählen.
- **macOS Gatekeeper:** Falls macOS die App blockiert, `xattr -cr /Applications/Verre.app` ausführen.

### Server ohne Fenster (Headless)

Denselben Core ohne Desktop-Fenster starten und im Browser öffnen:

```sh
verre serve --open
```

Nützliche Befehle: `verre agents`, `verre threads`, `verre show <thread-id>` und `verre probe`. Vorher sicherstellen, dass mindestens ein unterstützter Agent installiert und angemeldet ist.

## Von Smartphone oder anderem Gerät verbinden

Verre und deine Coding-Agenten laufen auf dem Host-Rechner (oder Server) – **eine separate mobile App ist nicht nötig**. Öffne auf dem Host **Einstellungen → Fernzugriff**, wähle eine Verbindungsart und kopple dein anderes Gerät per QR-Code oder Kopplungscode:

| Szenario | Modus in Verre | Was du bekommst |
|---|---|---|
| **Gleiches WLAN (am schnellsten, null Einrichtung)** | **Lokales Netzwerk** | QR-Code im Smartphone-Browser in einem vertrauenswürdigen WLAN scannen (ohne Push-Benachrichtigungen) |
| **Unterwegs / Mobilfunk (empfohlen)** | **Tailscale Serve** | Verschlüsseltes HTTPS über dein privates Tailnet; funktioniert überall und unterstützt **Home-Bildschirm-App, Push-Benachrichtigungen und Spracheingabe** |
| **Eigene Domain / Linux-Server** | **HTTPS-Reverse-Proxy** | Domain an `127.0.0.1:47600` weiterleiten (Headless-Server: `verre serve --remote-url https://deine-domain`) |

- **Smartphone oder Tablet (iOS / Android):** QR-Code scannen (oder URL öffnen und Code eingeben). Über **Tailscale oder einen HTTPS-Proxy** lässt sich Verre als Vollbild-App mit Push-Benachrichtigungen installieren:
  - **iPhone / iPad (Safari):** **Teilen → Zum Home-Bildschirm** tippen, über das Symbol öffnen (falls gefragt erneut koppeln) und **Einstellungen → Benachrichtigungen → Benachrichtigungen auf diesem Gerät** aktivieren.
  - **Android (Chrome):** `⋮` → **App installieren** (oder **Zum Startbildschirm hinzufügen**) wählen und **Benachrichtigungen auf diesem Gerät** aktivieren.
- **Anderer Rechner (Windows / macOS / Linux):** Host-URL im Browser öffnen oder in der Verre-Desktop-App unter **Einstellungen → Fernzugriff → Mit anderem Verre-Host verbinden** die HTTPS-Adresse eingeben, um den Remote-Host im eigenen Fenster zu öffnen. Über HTTPS kann der Host zudem optional einen **Hostverwaltung**-Code ausstellen, damit ein vertrauenswürdiges Gerät Projekte hinzufügen und Agenten umschalten darf.

<p align="center">
  <img src="../images/de/phone.webp" width="220" alt="Mobile Ansicht mit interaktiven Auswahloptionen">
</p>

> Ausführliche Anleitung (Tailscale-Einrichtung, Caddy-Beispiel, SSH-Tunnel für Headless-Server und Berechtigungsgrenzen): **[Fernzugriff-Anleitung](../remote.md)**.

## Aus dem Quellcode bauen

Erfordert stabiles Rust ([rust-toolchain.toml](../../rust-toolchain.toml)), Node.js 24 und pnpm 10 (Linux-Systempakete siehe [docs/desktop.md](../desktop.md)).

```sh
# 1. Web-UI bauen (wird in den Rust-Core eingebettet)
pnpm --dir apps/web install --frozen-lockfile
pnpm --dir apps/web build

# 2. Desktop-Pakete bauen (oder unten nur das Headless-CLI)
cd apps/desktop
pnpm dlx @tauri-apps/cli build

# Nur Headless-CLI
cargo build --release -p verre-cli --features claude,codex,acp,antigravity-store
./target/release/verre serve --open
```

Prüfungen vor einem PR:

```sh
pnpm --dir apps/web check:i18n
pnpm --dir apps/web typecheck
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Dokumentation

- [Fernzugriff](../remote.md) — Tailscale Serve, eigener HTTPS-Reverse-Proxy, lokales Netzwerk, Geräte-Kopplung
- [Architektur](../ARCHITECTURE.md) — Core-Design, Speicherstruktur, Tests (Englisch)
- [WebSocket- / RPC-API](../API.md) — UI-Protokollvertrag (Englisch)
- [Desktop-Shell](../desktop.md) — Tauri-2-Build, Plattformpakete, Icons (Englisch)
- [Sicherheitsrichtlinie](../../SECURITY.md) — Datengrenzen, Maskierung, Schwachstellen melden (Englisch)
- [Hinweise zu Antigravity](../agents/antigravity.md) & [Abnahme-Checkliste](../ACCEPTANCE.md) (Englisch)

## Danksagung

- [T3 Code](https://github.com/pingdotgg/t3code) — UI/UX-Referenz; unter der MIT-Lizenz übernommene Präsentationskomponenten sind in [THIRD_PARTY_NOTICES.md](../../apps/web/THIRD_PARTY_NOTICES.md) aufgeführt.
- [Agent Client Protocol](https://agentclientprotocol.com) — einheitliches stdio-Client-Protokoll für Coding-Agenten.

## Lizenz

[MIT](../../LICENSE)
