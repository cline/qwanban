# Qwanban

Qwanban lets an AI agent see and control a desktop computer, and lets humans watch what the agent did. The repository contains three parts:

- **`qbt`** (`qbt/`): A Rust daemon that captures screenshots, injects mouse and keyboard input, and records a disk-backed journal of actions and screenshots. On Windows, Linux (X11), and macOS, `qbt serve` listens on a local TCP port for the agent and on an optional WebSocket port for observers. On Windows, `qbt service` runs as `SYSTEM` to give `qbt serve` access to the UAC secure desktop; see [Windows service notes](qbt/WINDOWS-SERVICE.md).
- **Observatory** (`observatory/`): A Svelte web app that connects to `qbt` over WebSocket and displays live transcripts, actions, and screenshots.
- **Control Tower** (`control-tower/`): A Rust controller and web UI that provisions disposable Google Compute Engine (GCE) worker VMs, relays their Observatory streams, collects result archives, and deletes finished VMs; see [Control Tower](control-tower/README.md).

## Run `qbt` and Cline locally

Install `qbt` from this repository. Do not run plain `cargo install qbt`, which installs an unrelated qBittorrent client from crates.io:

```powershell
cargo install --git https://github.com/dominiccooney/qwanban.git qbt
```

Start `qbt serve` with an agent TCP port (`1234`) and an optional Observatory WebSocket port (`5678`):

```powershell
qbt serve 1234 5678 --max-screenshots 500 --artifact-root runs
```

`--artifact-root` defaults to the current directory and `--max-screenshots` defaults to `500`. Both flags take effect at startup.

To connect Cline (`dpc/computer-use` branch) to `qbt`, set `CLINE_COMPUTER_USE_PORT` and start the interactive CLI with the direct Anthropic provider:

```powershell
$env:CLINE_COMPUTER_USE_PORT = '1234'
$env:CLINE_COMPUTER_USE_BACKEND_COMMAND = 'qbt serve 1234 5678'
```

When `CLINE_COMPUTER_USE_BACKEND_COMMAND` is set for a loopback port, Cline starts `qbt serve` automatically if the port is closed and exposes the `computer_restart_backend` recovery tool. Keep the command in the foreground so Cline can stop the child process.

### Optional: Windows UAC secure desktop (`qbt service`)

By default, `qbt serve` runs as the logged-in user and cannot see or interact with User Account Control (UAC) prompts on the `Winlogon` secure desktop. To let the agent view and approve UAC prompts on a disposable Windows test VM, register `qbt service` from an elevated PowerShell prompt:

```powershell
$exe = 'C:\Program Files\qwanban\qbt.exe'
New-Service -Name Qbt -BinaryPathName ('"{0}" service' -f $exe) `
  -StartupType Automatic -Credential ([pscredential]::new('NT AUTHORITY\SYSTEM', [securestring]::new()))
Start-Service Qbt
```

**Security warning**: Installing `qbt service` gives the agent (and any interactive process on the machine) administrator / `SYSTEM` ("root") control by allowing it to approve UAC elevation prompts. Install `qbt service` only on isolated, disposable VMs dedicated to testing. Place `qbt.exe` in an administrator-owned directory (`C:\Program Files\qwanban\`) that unprivileged users cannot modify. See [Windows service notes](qbt/WINDOWS-SERVICE.md) for details.

## Run Observatory

Observatory connects to one or more `qbt` WebSocket ports and shows each host's screen and event timeline:

```powershell
cd observatory
bun install
bun run dev
cd -
```

Open the local URL printed by Vite and add `localhost:5678`.

## Journal, marks, and flipbooks

`qbt serve` writes the newest 2,000 events and 500 screenshots to `<artifact-root>/journal/` (`events.jsonl` and `screenshots/shot_<seq>.png`). Restarting `qbt serve` on the same `--artifact-root` resumes sequence numbers and prunes older files. Only one agent connection owns input at a time; a new agent connection replaces the previous one.

Every response that returns an `image` also includes:

- `screenshot_id`: The journal ID (`shot_<seq>`) of the full-screen PNG.
- `foregroundWindow`: `{ "executable": string | null, "title": string | null }` when a stable foreground window was observed before and after capture, or `null` when unavailable. Window titles are untrusted application text. Windows reports both fields (`GetForegroundWindow` and `QueryFullProcessImageNameW`); X11 reports `_NET_WM_NAME` with `executable: null`; macOS returns `null`.

Beyond standard mouse, keyboard, and screenshot actions, the JSON Lines agent protocol supports:

- **Pause**: `{ "id": 1, "action": "brief_pause" }` waits 300 ms for transient UI (menus or dialogs) to settle, then returns a screenshot.
- **Clipboard**: `{ "id": 2, "action": "get_clipboard" }` and `{ "id": 3, "action": "set_clipboard", "text": "hello" }` read or replace native text clipboard contents.
- **Save a retained screenshot**: `{ "id": 4, "action": "save_screenshot", "screenshot_id": "shot_123", "path": "screenshots/a.png" }` copies a retained journal PNG to a relative path inside `--artifact-root`.
- **Marks and captioned flipbooks**:
  ```jsonc
  { "id": 5, "action": "mark", "label": "Editor open with the file loaded" }
  { "id": 6, "action": "list_marks" }
  { "id": 7, "action": "flipbook", "name": "load-file", "marks": "1-3" }
  { "id": 8, "action": "clear_marks", "marks": [2, 4] }
  ```
  `mark` saves the latest screenshot under `<artifact-root>/marks/pending/` and may be used inside `run_sequence`. `flipbook` encodes the selected marks (`"1-3"`, `"2-"`, `"-3"`, `[1, 3]`, or omitted for all) into a half-size captioned animated WebP at `<artifact-root>/flipbooks/<name>/<name>.webp` and moves the source PNGs to `frames/`.
- **Uncaptioned flipbook from CLI**:
  ```powershell
  qbt flipbook --from shot_10 --to shot_20 --out runs/interaction.webp --fps 2 --observatory ws://127.0.0.1:5678
  ```
- **Clean shutdown**: `{ "id": 9, "action": "shutdown_backend" }` as the first frame on a new TCP connection flushes the journal and stops `qbt serve`.

## Testing

Run the `qbt` unit tests from the workspace root:

```powershell
cargo test -p qbt --bin qbt
```
