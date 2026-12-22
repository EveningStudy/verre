<p align="center">
  <img src="../../apps/desktop/icon.svg" width="80" height="80" alt="Icône de Verre">
</p>

<h1 align="center">Verre</h1>

<p align="center">
  Une fenêtre rapide et épurée pour tous les agents de code sur votre machine.
</p>

<p align="center">
  <a href="https://github.com/EveningStudy/verre/releases"><strong>Télécharger</strong></a> ·
  <a href="../remote.md">Accès distant</a> ·
  <a href="../ARCHITECTURE.md">Architecture</a> ·
  <a href="../../CONTRIBUTING.md">Contribuer</a>
</p>

<p align="center">
  <a href="../../README.md">English</a> ·
  <a href="README.zh-CN.md">简体中文</a> ·
  <a href="README.zh-Hant.md">繁體中文</a> ·
  <a href="README.ja.md">日本語</a> ·
  <a href="README.ko.md">한국어</a> ·
  <a href="README.es.md">Español</a> ·
  <a href="README.de.md">Deutsch</a> ·
  <strong>Français</strong>
</p>

<p align="center">
  <img src="../images/fr/hero.webp" width="100%" alt="Verre avec le thème sombre T3 Chat affichant un fil Codex">
</p>

**Verre** est une interface native légère pour **24 agents de code intégrés** — dont **Claude Code**, **Codex**, **Cursor**, **Antigravity**, **Gemini CLI**, **DeepSeek Harness**, **Grok**, **GitHub Copilot**, **OpenCode**, **Cline**, **CodeBuddy / WorkBuddy**, **Kiro**, **Devin**, **Pi**, **TRAE CLI** et **Rovo CLI** — ainsi que tout outil compatible avec le [Agent Client Protocol](https://agentclientprotocol.com) (ACP), dans une interface inspirée de [T3 Code](https://github.com/pingdotgg/t3code).

## Pourquoi « Verre »

- **Transparent comme le verre.** Vos messages arrivent intacts au binaire officiel : aucune instruction système ajoutée, aucun enrobage, aucun serveur MCP injecté. Vos fichiers `CLAUDE.md`, `config.toml`, hooks, skills, passerelles et quotas fonctionnent comme dans le terminal, et le journal brut montre chaque trame échangée. La seule requête que Verre rédige lui-même est le titre automatique facultatif, désactivé par défaut.
- **Socle natif léger.** Un seul cœur Rust (~14 Mo) et la WebView du système (~40 Mo de RAM au repos, sans Electron ni Node), avec diffs Git en lecture seule, 10 thèmes intégrés et personnalisés, dictée vocale hors ligne optionnelle et 8 langues d’interface.
- **Zéro trace, sortie propre.** Verre écrit uniquement dans `~/.verre` (`VERRE_HOME` permet de changer ce dossier) et dans les dossiers choisis dans **Paramètres → Stockage**, lit les autres bases en lecture seule, laisse vos projets intacts et ferme toute son arborescence de sous-processus à la sortie. Renommer ou supprimer une conversation passe par la commande de l’agent lui-même, comme si vous le faisiez chez lui, et Verre nettoie ses propres données et les détaille dans **Paramètres → Stockage**. Supprimer l’app et ces dossiers suffit pour tout désinstaller ; si **Démarrer à l’ouverture de session** est activé, désactivez-le d’abord.
- **Une barre latérale unifiée.** Parcourez les sessions locales issues de Verre, des apps officielles et des CLI, recherchez en anglais et CJC, et ouvrez directement les sous-sessions liées (par exemple quand Claude Code lance `codex exec`).
- **Accès distant privé.** Pilotez vos agents depuis un téléphone, une tablette ou un autre ordinateur via le Wi-Fi local, Tailscale Serve ou votre propre proxy inverse HTTPS — avec installation mobile, notifications push, approbations à distance et intervention en cours de tour (voir [Se connecter depuis un téléphone ou un autre appareil](#se-connecter-depuis-un-téléphone-ou-un-autre-appareil)).

## Captures d’écran

**10 thèmes intégrés et personnalisés**

![Réglages d’apparence présentant les 10 thèmes intégrés](../images/fr/themes.webp)

<details>
<summary>Plus de captures — journal brut, autorisations et sous-sessions liées</summary>

#### Journal brut et ligne de commande

![Panneau de journal brut à côté d’un fil Codex](../images/fr/raw-log.webp)

#### Demande d’autorisation et thème Papier chaud

![Demande d’autorisation Devin avec le thème clair Papier chaud](../images/fr/permission.webp)

#### Sous-session liée

![Fil Claude Code inspectant une sous-session Codex](../images/fr/linked-child.webp)

</details>

## Agents pris en charge

Verre lance directement l’interface CLI officielle de chaque agent tout en conservant votre configuration et votre session :

| Agent | Protocole | Ce qui reste actif |
|---|---|---|
| **Claude Code** | `claude -p` (`stream-json`) | `CLAUDE.md`, hooks, skills, extensions, MCP, connexion |
| **Codex** | `codex app-server` | `~/.codex/config.toml`, compte ChatGPT / API, fournisseurs personnalisés, MCP |
| **22 agents ACP intégrés**<br>Cursor, Antigravity, Gemini CLI, GitHub Copilot, DeepSeek Harness, Grok, OpenCode, Cline, CodeBuddy / WorkBuddy, Qwen Code, Kimi Code, Kiro, Devin, Pi, TRAE CLI, Rovo CLI, Goose, Factory Droid, Amp, Auggie, Mistral Vibe, Kilo | ACP officiel (`acp` / `--acp` / `acp serve` / `--profile acp`) et adaptateurs ACP communautaires (`amp-acp`, `pi-acp`) | Outils, réglages et authentification propres à chaque agent |
| **ACP personnalisé** | Toute commande ACP stdio | Ajoutée dans **Paramètres → Agents** |

## Installation

Téléchargez les installeurs de bureau ou le binaire `verre` CLI depuis [Releases](https://github.com/EveningStudy/verre/releases) :

- **Windows :** installeur NSIS (`*-setup.exe`) et CLI portable `verre`.
- **macOS :** `.dmg` / `.app` Apple Silicon et Intel, plus CLI `verre`.
- **Linux :** `.deb` et `.AppImage` (x86_64), plus une CLI `verre` statique pour x86_64 et ARM64 qui fonctionne aussi sur Alpine et les autres systèmes musl.

Verre stocke ses données dans `~/.verre`. Les chats rapides et les modèles vocaux peuvent aller sur un autre disque depuis **Paramètres → Stockage**. Pour déplacer le reste ou le supprimer lors de la désinstallation sous Windows, voir [Dossier de données](../desktop.md#data-folder).

Les exécutables sont signés pour la mise à jour intégrée de Verre, sans certificat commercial de signature OS pour l’instant :

- **Windows SmartScreen :** cliquez sur **Informations complémentaires** → **Exécuter quand même**.
- **macOS Gatekeeper :** si macOS bloque l’ouverture, exécutez `xattr -cr /Applications/Verre.app`.

### Serveur sans interface

Lancez le même cœur sans fenêtre bureau et ouvrez l’UI dans votre navigateur :

```sh
verre serve --open
```

Commandes utiles : `verre agents`, `verre threads`, `verre show <thread-id>` et `verre probe`. Assurez-vous qu’au moins un agent compatible est installé et connecté sur votre machine.

## Se connecter depuis un téléphone ou un autre appareil

Verre et vos agents de code tournent sur la machine hôte (ordinateur ou serveur) — **aucune application mobile dédiée n’est à télécharger**. Sur l’hôte, ouvrez **Paramètres → Accès distant**, choisissez un mode de connexion puis associez votre autre appareil par QR code ou code d’association :

| Cas d’usage | Mode dans Verre | Ce que vous obtenez |
|---|---|---|
| **Même Wi-Fi (le plus rapide, zéro configuration)** | **Réseau local** | Scannez le QR code dans le navigateur du téléphone sur un Wi-Fi de confiance (sans notifications push) |
| **En déplacement / données mobiles (recommandé)** | **Tailscale Serve** | HTTPS chiffré sur votre réseau privé tailnet ; fonctionne partout avec **ajout à l’écran d’accueil, notifications push et dictée vocale** |
| **Votre domaine / serveur Linux** | **Proxy inverse HTTPS** | Transférez votre domaine vers `127.0.0.1:47600` (serveur sans interface : `verre serve --remote-url https://votre-domaine`) |

- **Téléphone ou tablette (iOS / Android) :** Scannez le QR code (ou ouvrez l’URL et saisissez le code). Via **Tailscale ou un proxy HTTPS**, vous pouvez installer Verre en plein écran et recevoir des notifications :
  - **iPhone / iPad (Safari) :** Touchez **Partager → Sur l’écran d’accueil**, ouvrez depuis l’icône (réassociez si demandé), puis activez **Paramètres → Notifications → Notifications sur cet appareil**.
  - **Android (Chrome) :** Touchez `⋮` → **Installer l’application** (ou **Ajouter à l’écran d’accueil**), puis activez **Notifications sur cet appareil**.
- **Autre ordinateur (Windows / macOS / Linux) :** Ouvrez l’URL de l’hôte dans un navigateur, ou ajoutez-le dans l’application bureau via **Paramètres → Accès distant → Autres hôtes**, puis passez-y en haut de la barre latérale, dans la même fenêtre. En HTTPS, l’hôte peut aussi générer un code optionnel **Gestion de l’hôte** permettant à un appareil de confiance d’ajouter des projets et d’activer/désactiver des agents.

<p align="center">
  <img src="../images/fr/phone.webp" width="220" alt="Interface mobile affichant des choix interactifs">
</p>

> Guide complet (configuration Tailscale, exemple Caddy, tunnel SSH pour serveur sans interface et limites de permissions) : **[Guide d’accès distant](../remote.md)**.

## Compiler depuis les sources

Nécessite Rust stable ([rust-toolchain.toml](../../rust-toolchain.toml)), Node.js 24 et pnpm 10 (paquets système Linux listés dans [docs/desktop.md](../desktop.md)).

```sh
# 1. Compiler l’interface Web (intégrée au cœur Rust à la compilation)
pnpm --dir apps/web install --frozen-lockfile
pnpm --dir apps/web build

# 2. Générer les paquets bureau (ou compiler uniquement le CLI ci-dessous)
cd apps/desktop
pnpm dlx @tauri-apps/cli build

# CLI sans interface uniquement
cargo build --release -p verre-cli --features claude,codex,acp,antigravity-store
./target/release/verre serve --open
```

Vérifications avant d’ouvrir une PR :

```sh
pnpm --dir apps/web check:i18n
pnpm --dir apps/web typecheck
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Documentation

- [Accès distant](../remote.md) — Tailscale Serve, proxy inverse HTTPS personnel, réseau local et règles d’association
- [Architecture](../ARCHITECTURE.md) — Conception du cœur, stockage et tests de propreté (en anglais)
- [API WebSocket / RPC](../API.md) — Contrat d’interface (en anglais)
- [Application bureau](../desktop.md) — Compilation Tauri 2, empaquetage et icônes (en anglais)
- [Politique de sécurité](../../SECURITY.md) — Frontières des données, masquage et signalement de failles (en anglais)
- [Notes Antigravity](../agents/antigravity.md) & [liste de validation](../ACCEPTANCE.md) (en anglais)

## Remerciements

- [T3 Code](https://github.com/pingdotgg/t3code) — référence UI/UX et composants de présentation sous licence MIT listés dans [THIRD_PARTY_NOTICES.md](../../apps/web/THIRD_PARTY_NOTICES.md).
- [Agent Client Protocol](https://agentclientprotocol.com) — protocole client unifié sur stdio entre agents de code.

## Licence

[MIT](../../LICENSE)
