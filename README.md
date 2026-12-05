# pido

A native desktop client for the [Pi coding agent](https://github.com/earendil-works/pi) — Rust + [GPUI](https://github.com/zed-industries/zed) + [Ely GPUI Components](https://github.com/ELY-Open-Source/Ely-GPUI-Components).

Pick a project, stream replies with live thinking and tool cards, steer mid-run, run sessions in parallel, switch models and thinking levels, and resume past sessions. Windows, macOS, and Linux; English and 中文; light and dark.

![status](https://img.shields.io/badge/status-early-orange) ![platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-blue) ![license](https://img.shields.io/badge/license-MIT-green)

English | [简体中文](README.zh-CN.md)

## Features

### Chat

- **Streaming chat loop** — pick a project directory to start a session; replies, thinking, and tool-call cards stream in live
- **Turn status** — a clock above the reply while it works ("Working · 1m 4s"), frozen to "Done in X" on completion; tool calls and thinking fold away when the turn ends, click the status line to re-open — and a reopened session remembers which turns you had open
- **Message actions** — hover a prompt to fork (a new session without it, its text back in the composer for re-editing) or copy; hover a reply for copy, token usage, and time
- **Rich results** — images a tool returns (screenshot reads) render under the card; results copy in one click; code blocks in answers carry their own copy button and folding
- **Stats** — tokens, cost, and context usage (with a gauge bar that shifts color as the window fills) refresh after every run

### Steering & run control

- **Steering** — typing while the agent runs steers it, or switches to queueing it as a follow-up; queued messages show as chips over the composer, clear in one click, and click back into the composer one by one for re-editing; Esc or the stop button clears the queue and aborts
- **Queue delivery** — all-at-once or one-per-turn
- **Auto-retry control** — the switch lives in the settings window's "pi behavior" section and persists into pi's own global settings; retries name their attempt and delay ("attempt 2/3 in 2s: details"), and a waiting retry stops from its banner
- **Shell runner** — type `!cmd` to run a shell command (`!!` sends literally); output streams into a transcript row with a stop button and joins the model's context; the palette carries a run-a-command entry
- **State sync** — renames and thinking-level picks made in pi reach the sidebar and picker live; compaction start announces itself; a banner above the transcript warns when the pi CLI is older than the minimum pido expects

### Sessions

- **Session sidebar** — past sessions grouped by project, with forked/cloned children nested under the session they came from (foldable); the "Projects" header folds everything at once and a "+" button adds any folder as a project (it stays listed even with no sessions); the width drags between 200–480px. The right-click menu pins, renames, forks, copies the session ID, reveals the file, archives (archived sessions collect under an "Archived" fold at the bottom), and deletes (with a confirm; the slot holding it closes first). A search box filters by title or content, with a snippet on content hits
- **Parallel sessions** — the sidebar doubles as the task manager: a session you switch away from keeps running in the background (each with its own pi process), rows carry a running spinner and an after-settle unread dot, the session menu stops a background run or closes its slot, at most four processes live at once with the oldest idle one giving way, and the fleet that was open at quit comes back on the next start
- **Branch tree** — the right panel's "Session tree" tab draws the open session's fork structure: the active branch highlighted, abandoned ones marked with their summaries (`branch_summary`); a user prompt on the active branch forks from its node in one click; with no live pi the tree is built from the session file itself
- **Compaction** — compact now, or toggle pi's auto-compaction, in the settings window; the finished banner reports the before/after token counts, and restored sessions keep a summary marker at each compaction seam

### Models & settings

- **Model & thinking switching** — the model pill at the composer's right opens two levels: provider model and thinking level
- **Settings window** — the header gear opens General (appearance dark/light/system, language, pi's auto-compaction and auto-retry, queue delivery default, update checks, thinking level), Models, and Skills & Extensions
- **Providers** — the models page is a manager: the left column lists what is set up, the right shows the selected provider (connection status, subscription sign-in/out, defaults). Adding a provider takes two routes — subscription OAuth (an in-app card; the browser opens by itself, no terminal; a few flows paste a code in the card) or a self-filled API key: built-in providers (41) need just an ID and the key, while a custom provider also fills Base URL / protocol / model ID and registers itself into models.json. Any provider — or one of its models — can become pi's default, with a thinking level per model
- **Skills & extensions** — toggle each skill on or off and reveal its folder; disable builtin extensions, remove configured extensions and packages, and add an npm:/git:/https source or a local path at user or project scope. These edits land in pi's config files; running sessions pick them up after pi restarts, new sessions immediately

### Panels & tools

- **Command palette** — Ctrl+K: jump to sessions, switch models and thinking levels, run pi's slash commands, new chat / export / compact / theme — arrows and Enter
- **Search** — Ctrl+F filters the transcript and cycles through matches (the current row tints and the matched words mark themselves); the sidebar and palette use subsequence fuzzy matching (`xs` finds 新会话), and the find bar names the matched row's kind and excerpt
- **Change review** — files the agent edited or wrote, in a resizable, hideable right panel with unified/split diffs; restored sessions rebuild them too
- **Built-in terminal** — the right panel's terminal tab runs a real shell (PowerShell on Windows, `$SHELL` on Linux/macOS) via ConPTY/PTY; spawn a fresh one any time, and it respawns in the new directory when the session switches
- **HTML export** — one click exports the open session to HTML and reveals the file

### Look & feel

- **Dark/light/system** appearance, one-click toggle; preferences persist along with window size and last project

## Installation

### Download

A `v*` tag publishes a GitHub Release. **Linux AppImage only for now** — the Windows installer and the macOS bundle return once signing certificates are in place; Windows and macOS users should build from source meanwhile.

- `pido-x.y.z-linux-x64.AppImage` — `chmod +x` and run

Every artifact ships with a `.sha256` sibling, which the in-app update (AppImage only) verifies after download.

### pi CLI is bundled

The AppImage ships pi (its self-contained bundle) and a node runtime — no install needed, and the bundled pi updates with pido releases.

To use your own pi instead (a source build, or a newer version), point `PIDO_PI_PATH=/full/path/to/pi` at it; that always wins. When building from source you need a local pi CLI (`irm https://pi.dev/install.ps1 | iex` or `curl -fsSL https://pi.dev/install.sh | sh`, which wants Node.js 22.19+); a desktop launch that cannot find pi falls back to `PATH` and the well-known install directories.

### Authentication (optional)

Sign in once before first use: run `pi auth login <provider>` in the built-in terminal, or click "Sign in" on the models settings page (the browser opens by itself). pido never touches credentials; pi reads `~/.pi/agent/auth.json` itself.

## Usage

1. **Start a session** — pick a project directory in the sidebar (or add any folder with the "+")
2. **Chat** — type in the composer; replies, thinking, and tool cards stream into the transcript
3. **Steer or queue** — typing while the agent runs steers it; the composer toggle switches to follow-up queueing; Esc or the stop button clears the queue and aborts
4. **Run shell commands** — `!cmd` runs and streams output into the transcript (`!!` sends the line literally)
5. **Jump around** — Ctrl+K opens the command palette, Ctrl+F searches the transcript, the sidebar searches sessions
6. **Review changes** — the right panel lists files the agent edited with unified/split diffs; the terminal and session-tree tabs live in the same panel
7. **Switch models** — the pill at the composer's right picks the provider model and thinking level; the settings window manages providers, skills, and extensions

For testing, `PIDO_AUTOCONNECT=/path/to/project cargo run -p pido` connects to a project on launch.

## Development

### Prerequisites

- **Rust 1.100+**
- **A local pi CLI** (source builds only — see [pi CLI is bundled](#pi-cli-is-bundled))
- **Linux**: wayland/x11 dev libraries, e.g. on Ubuntu:

  ```bash
  sudo apt install libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev \
    libxrandr-dev libxi-dev libxinerama-dev libxcursor-dev libegl1-mesa-dev libfontconfig1-dev
  ```

  (On newer Debian/Ubuntu the fontconfig dev package may be named `libfontconfig-dev`.)

### Build & run

```bash
cargo run --release -p pido
```

### Tests

```bash
cargo test --workspace     # unit + mock-pi end-to-end protocol tests
cargo run -p pi-rpc --example real_pi -- /tmp   # smoke: get_state against a real pi
PI_SMOKE_PROMPT="hi" cargo run -p pi-rpc --example real_pi -- /tmp   # full streaming round-trip
```

### Architecture

```
crates/
├── pi-rpc/    Pi RPC protocol client library (no UI deps)
│   ├── protocol.rs   serde types for commands/responses/events/extension UI (forward-compatible with unknown types)
│   ├── client.rs     child-process management, strict JSONL framing, request correlation by id, subscriber dispatch
│   ├── sessions.rs   scans ~/.pi/agent/sessions (grouped by project, names, previews)
│   └── tests/        end-to-end protocol tests against the bundled mock-pi binary
└── pido/      the GPUI app
    ├── state.rs      AppState: folds RPC events into the session transcript; blocking work all runs on background executors
    ├── ui/           app (root view) / sidebar / chat (transcript + header) / composer / welcome
    ├── i18n.rs       EN/中文 strings (Ely I18n)
    └── settings.rs   persisted to %APPDATA%/pido/settings.json
```

**Protocol notes**: pido integrates by spawning `pi --mode rpc` and exchanging JSONL over stdio (see pi's `rpc.md`). Responses correlate by `id`; a successful `prompt` only means *accepted* — completion is the `agent_settled` event; stdout is drained continuously to avoid pipe backpressure; closing stdin shuts pi down gracefully. On Windows the npm-installed `pi.cmd` is resolved explicitly (std does no PATHEXT lookup).

**Vendored dependencies**: `ely-gpui-component` is pinned to rev `5bd1d999` (the local vendor copy carries a code-block text-selection patch, see [docs/patches](docs/patches)), and `gpui-pre =0.3.15` (Rust ≥ 1.100). Upgrades are explicit changes: the vendor patches are ported from the upstream CHANGELOG.

## Contributing

Issues and pull requests are welcome.

1. Fork the repo and branch off `main`
2. Before pushing, run `cargo fmt` and `cargo test --workspace` — CI builds and tests all three platforms and must be green
3. Commit messages use conventional prefixes with a plain lowercase summary (`feat:`, `fix:`, `chore:`, `style:`)
4. Larger changes: open an issue first to discuss the approach

### Releases (maintainers)

A `v*` tag triggers the release workflow. Before tagging, set `version` in **both** crates' `Cargo.toml` to the tag's number — the app reads it to know what it is — then `git tag vX.Y.Z && git push origin vX.Y.Z`.

## Status

The MVP core chat client is done. Also shipped: extension-UI native dialogs (permission-approval extensions), queue visualization, session rename, change review (right-panel diffs), the built-in terminal, the session branch tree, and parallel sessions (one pi process per session). Checkpoint rewind is not feasible yet (pi's RPC cannot move the leaf).

The parallel-session model shipped as "the sidebar is the task manager" — no tab strip; sessions you switch away from keep running in the background. The earlier tab-strip design doc is kept as a decision record in [docs/multi-tab.md](docs/multi-tab.md).

## License

[MIT](LICENSE)
