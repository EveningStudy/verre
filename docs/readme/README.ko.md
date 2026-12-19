<p align="center">
  <img src="../../apps/desktop/icon.svg" width="80" height="80" alt="Verre 아이콘">
</p>

<h1 align="center">Verre</h1>

<p align="center">
  내 컴퓨터에 이미 설치된 코딩 에이전트를 하나의 가볍고 깔끔한 창에서.
</p>

<p align="center">
  <a href="https://github.com/EveningStudy/verre/releases"><strong>다운로드</strong></a> ·
  <a href="../remote.md">원격 액세스</a> ·
  <a href="../ARCHITECTURE.md">아키텍처</a> ·
  <a href="../../CONTRIBUTING.md">기여하기</a>
</p>

<p align="center">
  <a href="../../README.md">English</a> ·
  <a href="README.zh-CN.md">简体中文</a> ·
  <a href="README.zh-Hant.md">繁體中文</a> ·
  <a href="README.ja.md">日本語</a> ·
  <strong>한국어</strong> ·
  <a href="README.es.md">Español</a> ·
  <a href="README.de.md">Deutsch</a> ·
  <a href="README.fr.md">Français</a>
</p>

<p align="center">
  <img src="../images/ko/hero.webp" width="100%" alt="T3 Chat 다크 테마에서 Codex 스레드를 표시하는 Verre">
</p>

**Verre**(프랑스어로 ‘유리’, 발음 vair)는 **Claude Code**, **Codex**, **Cursor**, **Antigravity**, **Gemini CLI**, **DeepSeek Harness**, **Grok**, **GitHub Copilot**, **OpenCode**, **Cline**, **CodeBuddy / WorkBuddy**, **Kiro**, **Devin**, **Pi**, **TRAE CLI**, **Rovo CLI** 등 **24개 기본 내장 코딩 에이전트**와 모든 [Agent Client Protocol](https://agentclientprotocol.com)(ACP) 도구를 위한 가벼운 네이티브 UI입니다. 인터페이스는 [T3 Code](https://github.com/pingdotgg/t3code)를 참고했습니다.

## 왜 이름이 ‘유리(Verre)’인가요?

- **유리처럼 투명한 전달.** 입력한 프롬프트가 공식 에이전트 바이너리에 그대로 전달됩니다. 시스템 프롬프트나 래퍼, 추가 MCP 서버를 주입하지 않으므로 `CLAUDE.md`, `config.toml`, hooks, skills, 사용자 지정 게이트웨이와 사용량 한도가 터미널과 똑같이 동작하며 원본 로그 패널에서 모든 프레임을 직접 확인할 수 있습니다. Verre가 직접 작성하는 요청은 기본으로 꺼져 있는 자동 제목 하나뿐입니다.
- **가벼운 네이티브 스택.** 단일 Rust 코어(약 14 MB)와 OS 기본 WebView(유휴 RAM 약 40 MB, Electron/Node 없음) 위에 읽기 전용 Git diff, 10가지 기본/사용자 지정 테마, 선택적 오프라인 음성 입력, 8개 언어 UI를 담았습니다.
- **흔적 없이, 깔끔한 종료.** Verre는 `~/.verre`(`VERRE_HOME`으로 변경 가능)와 **설정 → 저장 공간**에서 고른 폴더에만 기록하고 다른 도구의 저장소는 읽기 전용으로만 엽니다. 작업 폴더를 건드리지 않으며 종료 시 자식 프로세스 트리까지 모두 정리합니다. 대화 이름 변경과 삭제는 해당 에이전트 자체 명령으로 처리되어 그 도구에서 직접 한 것과 같고, Verre 자체 데이터는 자동으로 정리되며 **설정 → 저장 공간**에서 항목별로 확인할 수 있습니다. 앱과 이 폴더들만 삭제하면 완전히 제거됩니다. **로그인 시 백그라운드에서 시작**을 켰다면 먼저 끄세요.
- **도구를 아우르는 하나의 사이드바.** Verre, 공식 데스크톱 앱, CLI의 로컬 기록을 한곳에서 탐색하고 영어·한중일 전체 검색과 에이전트 간 하위 세션(예: Claude Code가 실행한 `codex exec`) 이동을 지원합니다.
- **비공개 원격 액세스.** 같은 Wi-Fi 로컬 네트워크, Tailscale Serve 또는 직접 구성한 HTTPS 리버스 프록시로 스마트폰·태블릿·다른 PC에서 세션 확인, 권한 승인, 실행 중 개입이 가능하며 HTTPS에서는 홈 화면 앱 설치와 푸시 알림도 지원합니다([스마트폰 및 다른 기기에서 연결하기](#스마트폰-및-다른-기기에서-연결하기) 참고).

## 스크린샷

**10가지 기본 및 사용자 지정 테마**

![10가지 기본 테마 전체를 보여 주는 화면 스타일 설정](../images/ko/themes.webp)

<details>
<summary>더 많은 스크린샷 보기 — 원본 로그, 권한 승인, 연결된 하위 세션</summary>

#### 원본 통신 로그 및 실행 명령

![Codex 스레드 옆에 열린 원본 로그 패널](../images/ko/raw-log.webp)

#### 승인 카드 및 웜 페이퍼 테마

![웜 페이퍼 라이트 테마의 Devin 권한 요청 카드](../images/ko/permission.webp)

#### 연결된 하위 세션

![Claude Code 스레드에서 확인하는 Codex 하위 세션](../images/ko/linked-child.webp)

</details>

## 지원 에이전트

Verre는 각 에이전트의 공식 CLI 인터페이스를 기존 설정과 로그인 상태 그대로 직접 실행합니다:

| 에이전트 | 프로토콜 | 유지되는 로컬 설정 |
|---|---|---|
| **Claude Code** | `claude -p` (양방향 `stream-json`) | `CLAUDE.md`, hooks, skills, 플러그인, MCP, 로그인 상태 |
| **Codex** | `codex app-server` | `~/.codex/config.toml`, ChatGPT / API 로그인, 사용자 지정 공급자, MCP |
| **22개 기본 내장 ACP 에이전트**<br>Cursor, Antigravity, Gemini CLI, GitHub Copilot, DeepSeek Harness, Grok, OpenCode, Cline, CodeBuddy / WorkBuddy, Qwen Code, Kimi Code, Kiro, Devin, Pi, TRAE CLI, Rovo CLI, Goose, Factory Droid, Amp, Auggie, Mistral Vibe, Kilo | 공식 ACP (`acp` / `--acp` / `acp serve` / `--profile acp`) 및 커뮤니티 ACP 어댑터 (`amp-acp`, `pi-acp`) | 각 에이전트 고유의 도구·설정·인증 |
| **사용자 지정 ACP** | 모든 stdio ACP 명령 | **설정 → 에이전트**에서 추가 |

## 설치

[Releases](https://github.com/EveningStudy/verre/releases)에서 데스크톱 설치 파일이나 헤드리스 `verre` CLI를 받을 수 있습니다:

- **Windows:** NSIS 설치 프로그램(`*-setup.exe`) 및 포터블 `verre` CLI.
- **macOS:** Apple Silicon·Intel용 `.dmg` / `.app` 및 `verre` CLI.
- **Linux:** `.deb` 및 `.AppImage`(x86_64), 그리고 정적 링크된 `verre` CLI(x86_64·ARM64, Alpine 등 musl 시스템에서도 실행).

Verre의 데이터는 `~/.verre`에 있습니다. 빠른 대화와 음성 모델은 **설정 → 저장 공간**에서 다른 드라이브로 옮길 수 있습니다. 나머지도 옮기거나 Windows에서 제거할 때 함께 삭제하려면 [데이터 폴더](../desktop.md#data-folder)를 참고하세요.

앱 내 자동 업데이트 서명은 적용되어 있으나, 상용 OS 코드 서명 인증서는 아직 적용되지 않았습니다:

- **Windows SmartScreen:** **추가 정보** → **실행**을 클릭하세요.
- **macOS Gatekeeper:** 확인되지 않은 개발자로 차단되면 `xattr -cr /Applications/Verre.app`을 실행하세요.

### 헤드리스 서버

데스크톱 창 없이 동일한 코어를 실행하고 브라우저에서 UI를 엽니다:

```sh
verre serve --open
```

주요 명령: `verre agents`, `verre threads`, `verre show <thread-id>`, `verre probe`. 실행 전 컴퓨터에 지원하는 에이전트가 하나 이상 설치되고 로그인되어 있어야 합니다.

## 스마트폰 및 다른 기기에서 연결하기

Verre와 코딩 에이전트는 호스트 컴퓨터(또는 서버)에서 실행되므로 **별도의 모바일 앱을 설치할 필요가 없습니다**. 호스트에서 **설정 → 원격 액세스**를 열고 연결 방식을 선택한 뒤 QR 코드나 페어링 코드로 다른 기기를 연결하세요:

| 상황 | Verre에서 선택 | 특징 |
|---|---|---|
| **같은 Wi-Fi (가장 빠름, 별도 설정 없음)** | **로컬 네트워크** | 신뢰할 수 있는 Wi-Fi에서 스마트폰 브라우저로 QR 스캔(푸시 알림 미지원) |
| **외출 / 모바일 데이터 (권장)** | **Tailscale Serve** | 개인 암호화 네트워크(HTTPS)로 어디서나 접속하며 **홈 화면 앱 설치, 푸시 알림, 음성 입력** 지원 |
| **자체 도메인 / Linux 서버** | **HTTPS 리버스 프록시** | Caddy / Nginx로 `127.0.0.1:47600` 전달(헤드리스 서버: `verre serve --remote-url https://your-domain`) |

- **스마트폰 / 태블릿 (iOS · Android):** QR 코드를 스캔하거나 링크를 열어 페어링 코드를 입력하세요. **Tailscale 또는 HTTPS 프록시** 연결 시 전체 화면 앱으로 설치하고 푸시 알림을 받을 수 있습니다:
  - **iPhone / iPad (Safari):** **공유 → 홈 화면에 추가** 후 아이콘으로 열어 필요 시 한 번 더 페어링하고, **설정 → 알림 → 이 기기에서 알림 받기**를 켜세요.
  - **Android (Chrome):** 우측 상단 `⋮` → **앱 설치**(또는 홈 화면에 추가) 후 **이 기기에서 알림 받기**를 켜세요.
- **다른 컴퓨터 (Windows / macOS / Linux):** 브라우저에서 호스트 주소를 열거나, Verre 데스크톱 앱의 **설정 → 원격 액세스 → 다른 Verre 호스트에 연결**에 HTTPS 주소를 입력해 독립 창으로 연결할 수 있습니다(HTTPS에서는 호스트가 선택적으로 **호스트 관리** 페어링 코드를 발급해 신뢰하는 기기에서 프로젝트 추가 및 에이전트 전환을 허용할 수 있습니다).

<p align="center">
  <img src="../images/ko/phone.webp" width="220" alt="모바일 레이아웃의 대화형 질문 선택지">
</p>

> 자세한 설정(Tailscale 초기 구성, Caddy 예시, 헤드리스 서버 SSH 터널링, 권한 경계)은 **[원격 액세스 가이드](../remote.md)**를 참고하세요.

## 소스에서 빌드

안정 버전 Rust([rust-toolchain.toml](../../rust-toolchain.toml)), Node.js 24, pnpm 10이 필요합니다(Linux 시스템 패키지는 [docs/desktop.md](../desktop.md) 참고).

```sh
# 1. 웹 UI 빌드 (컴파일 시 Rust 코어에 내장됨)
pnpm --dir apps/web install --frozen-lockfile
pnpm --dir apps/web build

# 2. 데스크톱 설치 패키지 빌드 (헤드리스 CLI만 빌드할 경우 아래 명령 사용)
cd apps/desktop
pnpm dlx @tauri-apps/cli build

# 헤드리스 CLI 전용 빌드
cargo build --release -p verre-cli --features claude,codex,acp,antigravity-store
./target/release/verre serve --open
```

PR 전 검증 명령:

```sh
pnpm --dir apps/web check:i18n
pnpm --dir apps/web typecheck
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## 문서

- [원격 액세스](../remote.md) — Tailscale Serve, 사용자 지정 HTTPS 리버스 프록시, 로컬 네트워크, 기기 페어링 경계
- [아키텍처](../ARCHITECTURE.md) — 코어 구조, 저장소 구성, 클린니스 검증 테스트(영문)
- [WebSocket / RPC API](../API.md) — UI 유선 계약(영문)
- [데스크톱 셸](../desktop.md) — Tauri 2 빌드, 플랫폼별 패키징, 아이콘(영문)
- [보안 정책](../../SECURITY.md) — 데이터 경계, 마스킹 규칙, 취약점 제보(영문)
- [Antigravity 참고](../agents/antigravity.md) 및 [인수 체크리스트](../ACCEPTANCE.md)(영문)

## 감사의 말

- [T3 Code](https://github.com/pingdotgg/t3code) — UI/UX 기준 모델이며 MIT 라이선스로 이식한 프레젠테이션 컴포넌트 목록은 [THIRD_PARTY_NOTICES.md](../../apps/web/THIRD_PARTY_NOTICES.md)에 있습니다.
- [Agent Client Protocol](https://agentclientprotocol.com) — 하나의 클라이언트가 여러 코딩 에이전트와 통신하는 표준 프로토콜을 제공합니다.

## 라이선스

[MIT](../../LICENSE)
