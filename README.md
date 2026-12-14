# wia

Drive a web page, an iOS Simulator and an Android emulator (plus a Flutter VM
Service) side by side from one binary: open the same screen everywhere, tap and
type on every pane at once, diff them by pixels or by structure, and tail all
their logs together.

The `no_render` mode is built for agents. It blocks images, media and fonts,
turns off animations, and reads pages through a light UI tree instead of
screenshots, so a full observe–act loop takes a few milliseconds to a few
hundred.

> Status: Phase 1 (core, drivers, diff, logs, CLI). The three-pane web UI
> (`wia serve`) and the MCP server (`wia mcp`) come in Phase 2.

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
| `flutter_vm` | A running `flutter run` (its VM Service URI) |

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
cargo test                     # unit tests + a real-Chrome end-to-end test (skipped without Chrome)
cargo clippy --all-targets -- -D warnings
```

## License

MIT
