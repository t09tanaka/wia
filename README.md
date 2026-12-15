# wia

Drive a web page, an iOS Simulator and an Android emulator (plus a Flutter VM
Service) side by side from one binary: open the same screen everywhere, tap and
type on every pane at once, diff them by pixels or by structure, and tail all
their logs together.

The `no_render` mode is built for agents. It blocks images, media and fonts,
turns off animations, and reads pages through a light UI tree instead of
screenshots, so a full observe–act loop takes a few milliseconds to a few
hundred.

Four ways in:

- **CLI**: one command per step (`wia open`, `wia tap`, `wia diff`, …).
- **`wia serve`**: a local three-pane dashboard in the browser.
- **`wia mcp`**: an MCP server so an AI agent can drive every pane itself.
- **`wia up`**: start your dev servers, simulators and `flutter run` too, then
  the dashboard (or MCP). One command up, Ctrl-C down.

## Install

```sh
cargo install --path .
```

Requirements per pane kind:

| Pane | Needs |
|---|---|
| `web` | Chrome or Chromium (`WIA_CHROME_BIN`, `chrome.bin`, or auto-detected) |
| `ios_sim` | Xcode command line tools (`xcrun simctl`); [idb](https://fbidb.io) for taps, typing and UI trees |
| `android_emu` | Android platform-tools (`adb` on `PATH`, `~/Library/Android/sdk`, or `$ANDROID_HOME`) |
| `flutter_vm` | A running `flutter run` (its VM Service URI), or a `start_cmd` that runs one under `wia up` |

Panes whose target is missing are reported as unavailable; the rest keep working.

## Quick start

```sh
wia devices                                   # what is available on this machine
wia --preset fast open http://localhost:3000  # desktop + iPhone + Pixel viewports, render-free
wia --preset fast inspect                     # URL, condensed UI tree and recent errors per pane
wia --preset fast tap "Sign in"               # tap by visible text / selector / id on every pane
wia --preset fast diff desktop iphone --structure
wia --preset fast chrome stop                 # stop the persistent browser
```

With a `wia.toml` (see [examples/wia.toml](examples/wia.toml)) or the built-in
default panes (`web`, `ios`, `android`):

```sh
wia open /login                 # paths are joined onto each pane's url_base
wia capture --url /login        # screenshots into .wia-artifacts/<run>/
wia diff web android --crop-top 5 --crop-bottom 5
wia diff --save-baseline login  # then later: wia diff --baseline login
wia logs --url /login --level warn --duration 10
wia reload --hot                # Flutter hot reload through flutter_vm_uri
wia scenario examples/scenario.toml
wia emulator start Pixel_9 --headless --wait
```

Add `--json` to any command for machine-readable output and `-p a,b` to limit panes.

## How state carries between commands

Each `wia` command starts its panes, does its work and stops. Simulators and
emulators keep their own state, so `open` followed by `tap` works there as is.
For web panes, either:

- pass `--url` to the command that needs a page (`wia inspect --url /`), or
- set `chrome.persistent = true` (the `fast` preset does). One headless browser
  then stays on a fixed port, and each pane keeps its tab between commands.
  Stop it with `wia chrome stop`.
- or point `chrome.cdp_url` at a browser you started yourself.

## Dashboard: `wia serve`

```sh
wia serve                                  # http://127.0.0.1:7777/ with the default three panes
wia --preset fast serve --port 7788        # three render-free Chrome viewports
wia -c wia.toml serve --host 127.0.0.1     # your own panes
```

One page, embedded in the binary (no Node or npm needed):

- **Header**: switch presets (`Fast 3-Pane` / `Native W/I/A`), toggle
  `No-Render`, open a URL or path on every pane, and capture, inspect,
  reload or hot reload them all at once.
- **Panes**: one column per pane with its latest screenshot. Click a
  screenshot to tap the same relative spot (`x%`, `y%`) on every pane, then
  re-capture if you ask for it.
- **Compare**: `3-Pane Live`, `Overlay Slider` (two panes on top of each other
  with a draggable divider), `Pixel Diff` (difference percentage and a red
  highlight image) and `Structure Diff` (texts only on one side, without
  rendering).
- **Logs**: every pane's console, network, simulator, logcat and Flutter lines,
  live over a WebSocket. Split into columns or merged into one timeline, with
  a keyword or regex filter, level toggles, clear and auto-scroll.

The dashboard has no authentication. It listens on `127.0.0.1` by default;
bind another address only on a network you trust.

The JSON API behind it is usable on its own:

| Method | Path | Body / query |
|---|---|---|
| GET | `/api/health`, `/api/panes`, `/api/devices` | |
| POST | `/api/configure` | `{"preset":"fast"}`, `{"panes":[…]}`, `{"no_render":false}` |
| POST | `/api/navigate` | `{"url_or_path":"/login","pane_ids":["web"],"capture":true}` |
| POST | `/api/act` | `{"action":{"type":"tap_ratio","x_pct":50,"y_pct":30},"capture":true}` |
| POST | `/api/reload`, `/api/hot-reload` | `{"pane_ids":[…]}` (optional) |
| POST | `/api/inspect`, `/api/ui-tree` | `{"pane_ids":[…],"max_lines":80}` (optional) |
| POST | `/api/capture` | `{"pane_ids":[…]}` (optional); images at `/api/captures/<id>.png` |
| POST | `/api/diff` | `{"left":"web","right":"ios","crop_top_pct":5,"tolerance":12}` (pixel + structure) |
| GET / DELETE | `/api/logs` | `?pane_ids=a,b&levels=error,warn&query=regex&since_secs=60&limit=200` |
| GET | `/ws` | WebSocket: `log`, `state`, `action`, `capture`, `logs_cleared` events |

## Everything at once: `wia up`

Give panes a `start_cmd` and `wia up` (alias `wia dev`) runs the whole setup:

1. boots the simulator / emulator of each `ios_sim` / `android_emu` pane that
   is not running (`device_id`, else the first iPhone / the pane's `avd`, else
   the first AVD; the emulator boots headless unless `--window`),
2. runs every `start_cmd` through `sh -c` in parallel, in its own process
   group, with `{device_id}` replaced by the pane's UDID / serial,
3. streams their output into the pane logs (source `proc`, or `flutter`),
4. finds the Dart VM Service URI that `flutter run` prints and attaches the
   pane to it (hot reload, semantics trees and Flutter logs work at once; a new
   URI after a restart re-attaches),
5. waits until each command is ready, then serves the dashboard with the web
   panes already on their `url_base`.

```toml
[[panes]]
id = "web"
kind = "web"
url_base = "http://localhost:3000"
start_cmd = "npm run dev"          # ready once url_base answers
cwd = "frontend"                   # relative to wia.toml

[[panes]]
id = "android"
kind = "android_emu"
url_base = "http://10.0.2.2:3000"
start_cmd = "flutter run -d {device_id}"   # ready once the VM Service URI appears
cwd = "app"
# avd = "Pixel_9"                  # booted when no device is connected
```

A pane is ready when its `ready_regex` matches a line of output, when its
`ready_url` (default for web panes: `url_base`) answers, or, for device panes,
when the VM Service URI shows up. Panes without `start_cmd` attach to whatever
is already running. A pane that is not ready after `--ready-timeout` seconds
(default 60) is logged as a warning and the rest carry on.

```sh
wia up                       # dashboard on http://127.0.0.1:7777/
wia up --mcp                 # MCP on stdio instead; command output goes to stderr
wia up --no-serve            # just start everything and stream the output
wia up --no-boot --port 0    # do not boot devices; any free port
```

Ctrl-C, SIGTERM, a closed terminal or (with `--mcp`) EOF on stdin stops the
panes and every process `wia up` started: each process group gets SIGTERM,
then SIGKILL if it is still there a few seconds later. Simulators it booted
stay booted; emulators it started are stopped. `start_cmd` is only ever read
from the config file `wia up` started with, never from `configure_panes`.

With `--mcp`, register it like `wia mcp` (`"args": ["-c", "/path/to/wia.toml", "up", "--mcp"]`).
`initialize` answers at once; tool calls that need the panes wait until the
commands are ready.

## Agents: `wia mcp`

`wia mcp` speaks the Model Context Protocol over stdio (one JSON-RPC message
per line; protocol versions `2024-11-05`, `2025-03-26` and `2025-06-18`).
stdout carries only protocol messages; logs go to stderr. The panes, the
browser and the log streams stay up between tool calls, so each call costs
only the work it does.

| Tool | What it does |
|---|---|
| `list_targets` | Local browsers, simulators, Android devices and AVDs, plus the panes and their status |
| `configure_panes` | Switch to `fast` / `default`, set custom panes, or force `no_render` on or off |
| `inspect_fast` | URL, condensed UI tree and recent errors per pane, without rendering |
| `diff_structure` | Texts only on the left / right, common count and similarity of two panes |
| `navigate_all` | Open a URL or path on every pane; returns results and new error logs |
| `act_all` | `tap_ratio`, `tap_target`, `type_text`, `scroll`, `reload`, `hot_reload`, `wait_ms` on every pane |
| `capture_all` | Screenshot every pane at once (paths and sizes; inline images with `include_base64`) |
| `diff_panes` | Pixel diff of two panes: percentage, pixel count and a highlight PNG |
| `get_logs` / `clear_logs` | Read (by pane, level, regex, age, count) or empty the log buffers |
| `ui_tree` | Full UI trees with ids and bounds |
| `run_scenario` | Run a list of steps (act, capture, diffs, expectations) and return a report |

Agents should start render-free (`navigate_all` → `inspect_fast` →
`diff_structure`) and use `capture_all` / `diff_panes` only when the pixels
matter.

**Claude Code**:

```sh
claude mcp add wia -- wia --preset fast mcp
```

or in `.mcp.json` at the project root:

```json
{
  "mcpServers": {
    "wia": {
      "command": "wia",
      "args": ["--preset", "fast", "mcp"]
    }
  }
}
```

**Claude Desktop** (`claude_desktop_config.json`) and **Antigravity**
(`mcp_config.json`, from the agent panel's MCP server settings) use the same
shape. Give the full path to the binary when the app does not see your
shell's `PATH`, and pass a config file to use your own panes:

```json
{
  "mcpServers": {
    "wia": {
      "command": "/absolute/path/to/wia",
      "args": ["--config", "/absolute/path/to/project/wia.toml", "mcp"],
      "env": { "WIA_LOG": "warn" }
    }
  }
}
```

## No-Render mode

`no_render = true` on a web pane (the `fast` preset turns it on for all three;
the dashboard's toggle and `configure_panes` set it for every pane) makes the
browser skip work an agent does not need:

- images, media and web fonts are blocked, so pages finish loading without
  waiting for them;
- CSS animations and transitions are off, so the page settles at once;
- observation goes through the UI tree (`inspect_fast`, `diff_structure`,
  `ui_tree`) instead of screenshots.

Text, layout, scripts, network requests and console logs behave as usual, so
navigation, taps, typing and structural diffs stay meaningful. Screenshots
still work but show the page without images; turn it off to compare pixels
for visual regressions. Toggling restarts the panes and reopens the last URL.

`wia serve` and `wia mcp` own their browser while they run: they start a
private headless Chrome even under the `fast` preset (whose `persistent`
browser is meant for one-shot CLI commands) and close it on exit.

## Configuration

```toml
[[panes]]
id = "web"
kind = "web"                 # web | ios_sim | android_emu | flutter_vm
url_base = "http://localhost:3000"
no_render = true             # block images/media/fonts, disable animations
viewport = { width = 393, height = 852, device_scale_factor = 3.0, mobile = true }

[[panes]]
id = "android"
kind = "android_emu"
url_base = "http://10.0.2.2:3000"   # full URLs on the first pane's base are re-rooted here
device_id = "emulator-5554"         # default: first ready device
app_id = "com.example.app"          # `wia reload` relaunches it
flutter_vm_uri = "http://127.0.0.1:50300/xxxx=/"
# For `wia up`, all optional:
start_cmd = "flutter run -d {device_id}"
cwd = "app"                         # relative to this file (default: its directory)
ready_regex = "Syncing files"       # or ready_url = "http://…"
avd = "Pixel_9"                     # booted when no device is connected
headless = true                     # boot the AVD without a window (default)
```

## Diffs

- **Pixel** (`wia diff a b`): per-channel tolerance (default 12), top / bottom
  crop in percent, size normalisation for different densities, and a
  highlight PNG with the differing pixels in red.
- **Structure** (`wia diff a b --structure`): compares the multiset of visible
  texts and labels of both UI trees (DOM / uiautomator / accessibility /
  Flutter semantics). It reports what is only on each side and a similarity
  ratio. It needs no screenshots, and the comparison itself takes
  milliseconds.

## Library

`wia` is also a library: `Orchestrator` runs actions, captures, diffs,
`inspect_fast` and scenarios across panes; each pane kind implements
`drivers::TargetDriver`.

## Development

```sh
cargo test                     # unit tests + real-Chrome end-to-end tests (skipped without Chrome)
cargo clippy --all-targets -- -D warnings
```

The dashboard is `assets/index.html`, embedded at build time. While editing
it, `WIA_UI_FILE=assets/index.html wia serve` serves the file from disk on
every reload instead.

## License

MIT
