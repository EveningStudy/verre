# Portable copies

Windows and Linux get an installer; macOS already ships a relocatable `.app`. A portable
copy is the alternative for the other two platforms: one folder that holds the executable
and its data, so moving the folder is the whole migration and deleting it is the whole
uninstall.

## What makes a copy portable

A copy is portable when either of these sits next to the executable:

- `data/` — the folder Verre keeps everything in.
- `verre.portable` — an empty marker file, for a copy whose `data` folder does not exist yet.

Verre then points `VERRE_HOME` at that `data` folder before the core resolves a path, so
the core lock, `config.json`, `state.json`, `index.db`, `logs/`, `raw/` and the WebView
profile (`webview/`) all stay inside it. Nothing is written under `~/.verre`, `%APPDATA%`
or `%LOCALAPPDATA%`.

`VERRE_HOME` exported in the environment still wins; an explicit path is never overridden,
and neither is a plain installed copy, which has no `data` folder beside it.

## What a portable copy does differently

- **Updates.** Update checks keep working, but the button opens the release page instead of
  running the installer — running the NSIS installer would put the app back into the
  install directory. Replace the executable, or the whole folder, to update.
- **Start at sign-in.** Unavailable: a login entry records the current folder path, which a
  portable copy is expected to change. The switch stays off.
- **Window and tray labels** read `Verre (portable)`, and the WebView profile lives in
  `data/webview-instances/portable` so it never shares a profile with an installed copy.
- **Single instance.** An installed copy and a portable copy can run at the same time, and
  so can two portable copies in different folders. Two launches of the *same* folder are
  still stopped by the data-directory lock (`core.lock`), which reports the folder that is
  already in use.

## Building a portable folder

```sh
pnpm --dir apps/web install --frozen-lockfile
pnpm --dir apps/web build
cd apps/desktop
pnpm dlx @tauri-apps/cli build --no-bundle
```

Take `target/release/verre-desktop.exe` (Windows) or `target/release/verre-desktop`
(Linux), put it in a folder of your choice, and create an empty `data` folder beside it:

```
Verre/
  verre-desktop.exe
  data/
```

The first launch creates `config.json`, `state.json` and `index.db` inside `data`.

## Upgrading and uninstalling

Replace the executable. To remove the app, delete the folder; a portable copy writes
nothing outside it, so there is nothing else to clean up.

Copying the folder while Verre is running copies an open SQLite index (`index.db` with its
`-wal` and `-shm` files). Close the app first, or copy all three files together.
