//! Command-line interface.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;

use crate::config::WiaConfig;
use crate::diff::{DiffOptions, StructureOptions};
use crate::drivers::web::ChromeHost;
use crate::drivers::{android, Discovery};
use crate::launcher::{LaunchOptions, Launcher};
use crate::logs::{format_entry, LogFilter};
use crate::mcp::McpServer;
use crate::model::{Action, LogLevel, LogSource, PaneKind, Scenario};
use crate::orchestrator::{Orchestrator, PaneOutcome};
use crate::session::Session;

#[derive(Debug, Parser)]
#[command(name = "wia", version, about = "Drive Web, iOS Simulator, Android Emulator and Flutter panes side by side")]
pub struct Cli {
    /// Config file (default: ./wia.toml if present, else the built-in three panes).
    #[arg(long, short = 'c', global = true)]
    pub config: Option<PathBuf>,
    /// Built-in preset instead of a config file: `default` or `fast`.
    #[arg(long, global = true, conflicts_with = "config")]
    pub preset: Option<String>,
    /// Only these panes (comma separated).
    #[arg(long, short = 'p', global = true, value_delimiter = ',')]
    pub panes: Vec<String>,
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,
    /// More logging on stderr (repeat for more).
    #[arg(long, short = 'v', global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List browsers, simulators, Android devices and AVDs.
    Devices,
    /// Android emulator helpers.
    Emulator {
        #[command(subcommand)]
        command: EmulatorCommand,
    },
    /// Persistent browser helpers (used by the `fast` preset).
    Chrome {
        #[command(subcommand)]
        command: ChromeCommand,
    },
    /// Open a URL or path on every pane.
    Open { url_or_path: String },
    /// Tap an element by selector / id / text, or a position with --at.
    Tap {
        /// CSS selector, accessibility / resource id, or visible text.
        target: Option<String>,
        /// Position in percent of the screen: `X,Y` (0–100).
        #[arg(long, value_parser = parse_pct_pair, conflicts_with = "target")]
        at: Option<(f64, f64)>,
        #[command(flatten)]
        nav: NavArgs,
    },
    /// Type text into the focused element.
    Type {
        text: String,
        #[command(flatten)]
        nav: NavArgs,
    },
    /// Scroll by a delta (CSS px / points / device px).
    Scroll {
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        dx: f64,
        #[arg(long, default_value_t = 400.0, allow_hyphen_values = true)]
        dy: f64,
        #[command(flatten)]
        nav: NavArgs,
    },
    /// Reload every pane (or hot reload Flutter with --hot).
    Reload {
        #[arg(long)]
        hot: bool,
    },
    /// Screenshot every pane.
    Capture {
        #[arg(long, default_value = "capture")]
        name: String,
        #[command(flatten)]
        nav: NavArgs,
    },
    /// Compare two panes (pixels, or --structure for a render-free diff), or a baseline.
    Diff {
        left: Option<String>,
        right: Option<String>,
        /// Compare UI trees (text / labels) instead of pixels.
        #[arg(long)]
        structure: bool,
        /// Include normalised roles in the structural comparison.
        #[arg(long, requires = "structure")]
        roles: bool,
        #[arg(long)]
        tolerance: Option<u8>,
        #[arg(long)]
        crop_top: Option<f64>,
        #[arg(long)]
        crop_bottom: Option<f64>,
        /// Compare at native sizes (overhang counts as different).
        #[arg(long)]
        no_normalize: bool,
        /// Save every pane's screenshot and UI tree as baseline NAME.
        #[arg(long, value_name = "NAME", conflicts_with_all = ["baseline", "left", "right", "structure"])]
        save_baseline: Option<String>,
        /// Compare every pane against baseline NAME.
        #[arg(long, value_name = "NAME", conflicts_with_all = ["left", "right", "structure"])]
        baseline: Option<String>,
        #[command(flatten)]
        nav: NavArgs,
    },
    /// Render-free snapshot of every pane: URL, condensed UI tree, recent errors.
    Inspect {
        #[arg(long, default_value_t = 60)]
        max_lines: usize,
        /// Print the full UI trees as JSON instead.
        #[arg(long)]
        tree: bool,
        #[command(flatten)]
        nav: NavArgs,
    },
    /// Collect logs from every pane.
    Logs {
        /// Seconds to collect (ignored with --follow).
        #[arg(long, default_value_t = 5)]
        duration: u64,
        /// Stream until Ctrl-C.
        #[arg(long, short = 'f')]
        follow: bool,
        /// Minimum level: debug, info, warn, error.
        #[arg(long)]
        level: Option<LogLevel>,
        /// Regex on the message.
        #[arg(long)]
        grep: Option<String>,
        /// Only these sources (console, network, simctl, logcat, flutter, proc).
        #[arg(long, value_delimiter = ',', value_parser = parse_source)]
        source: Vec<LogSource>,
        /// Print the buffered entries newer than N seconds at the end instead of streaming.
        #[arg(long)]
        since: Option<u64>,
        #[command(flatten)]
        nav: NavArgs,
    },
    /// Run a scenario file (TOML or JSON).
    Scenario { file: PathBuf },
    /// Three-pane web dashboard: live screenshots, synced taps, diffs and logs.
    Serve {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// 0 picks a free port.
        #[arg(long, default_value_t = 7777)]
        port: u16,
    },
    /// MCP server for agents on stdin / stdout (logs go to stderr).
    Mcp,
    /// Start everything: boot devices, run each pane's `start_cmd`, attach to the
    /// Flutter VM service it prints, then serve the dashboard (or MCP). Ctrl-C stops it all.
    #[command(alias = "dev")]
    Up(UpArgs),
}

#[derive(Debug, Args, Clone)]
pub struct UpArgs {
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// 0 picks a free port.
    #[arg(long, default_value_t = 7777)]
    pub port: u16,
    /// Serve MCP on stdin / stdout instead of the dashboard (output goes to stderr; EOF stops everything).
    #[arg(long, conflicts_with = "no_serve")]
    pub mcp: bool,
    /// Neither dashboard nor MCP: start the commands, stream their output, wait for Ctrl-C.
    #[arg(long)]
    pub no_serve: bool,
    /// Do not boot simulators / emulators that are not running.
    #[arg(long)]
    pub no_boot: bool,
    /// Show the Android emulator window when booting one (default: headless).
    #[arg(long)]
    pub window: bool,
    /// Seconds to wait for every `start_cmd` to be ready before carrying on.
    #[arg(long, value_name = "SECS", default_value_t = 60)]
    pub ready_timeout: u64,
}

#[derive(Debug, Args, Clone, Default)]
pub struct NavArgs {
    /// Navigate every pane here first.
    #[arg(long)]
    pub url: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum EmulatorCommand {
    /// Boot an AVD with fast-start flags.
    Start {
        avd: String,
        /// No window, software GL.
        #[arg(long)]
        headless: bool,
        /// Wait until Android reports boot completed.
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 240)]
        timeout: u64,
    },
}

#[derive(Debug, Subcommand)]
pub enum ChromeCommand {
    /// Stop the persistent browser.
    Stop,
}

fn parse_pct_pair(s: &str) -> std::result::Result<(f64, f64), String> {
    let (x, y) = s.split_once(',').ok_or("expected X,Y")?;
    let x: f64 = x.trim().parse().map_err(|_| "X is not a number")?;
    let y: f64 = y.trim().parse().map_err(|_| "Y is not a number")?;
    if !(0.0..=100.0).contains(&x) || !(0.0..=100.0).contains(&y) {
        return Err("X and Y are percentages in 0–100".into());
    }
    Ok((x, y))
}

fn parse_source(s: &str) -> std::result::Result<LogSource, String> {
    serde_json::from_value(serde_json::Value::String(s.to_ascii_lowercase())).map_err(|_| format!("unknown source {s}"))
}

impl Cli {
    pub fn load_config(&self) -> Result<WiaConfig> {
        let mut cfg = match &self.preset {
            Some(p) => WiaConfig::preset(p)?,
            None => WiaConfig::load_or_default(self.config.as_deref())?,
        };
        cfg.retain_panes(&self.panes)?;
        Ok(cfg)
    }

    /// The config file in use: `--config`, else `./wia.toml` if present. None for presets.
    pub fn config_path(&self) -> Option<PathBuf> {
        if self.preset.is_some() {
            return None;
        }
        self.config.clone().or_else(|| {
            let p = std::path::Path::new(crate::config::DEFAULT_CONFIG_FILE);
            p.exists().then(|| p.to_path_buf())
        })
    }

    /// Directory a pane's `cwd` is relative to: the config file's, else the current one.
    pub fn config_base_dir(&self) -> Result<PathBuf> {
        let cwd = std::env::current_dir().context("current directory")?;
        Ok(match self.config_path().as_deref().and_then(std::path::Path::parent) {
            Some(dir) if !dir.as_os_str().is_empty() => cwd.join(dir),
            _ => cwd,
        })
    }

    fn session_label(&self) -> String {
        match (&self.preset, self.config_path()) {
            (Some(p), _) => p.clone(),
            (None, Some(_)) => "config".to_string(),
            (None, None) => "default".to_string(),
        }
    }
}

fn print_json<T: Serialize>(v: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

fn print_outcomes(json: bool, what: &str, outcomes: &[PaneOutcome]) -> Result<bool> {
    if json {
        print_json(&outcomes)?;
    } else {
        for o in outcomes {
            let mark = if o.ok { "ok  " } else { "FAIL" };
            let detail = o.detail.as_deref().map(|d| format!("  {d}")).unwrap_or_default();
            println!("{mark} {:<12} {what} {:>6} ms{detail}", o.pane_id, o.elapsed_ms);
        }
    }
    Ok(outcomes.iter().all(|o| o.ok))
}

/// Run the CLI. Returns the process exit code.
pub async fn run(cli: Cli) -> Result<i32> {
    match &cli.command {
        Command::Devices => return devices(cli.json).await,
        Command::Emulator { command: EmulatorCommand::Start { avd, headless, wait, timeout } } => {
            let (pid, log) = android::start_emulator(avd, *headless)?;
            eprintln!("emulator `{avd}` started (pid {pid}, log {})", log.display());
            if *wait {
                let adb = android::resolve_adb()?;
                let serial = android::wait_for_boot(&adb, Duration::from_secs(*timeout)).await?;
                println!("{serial}");
            }
            return Ok(0);
        }
        Command::Chrome { command: ChromeCommand::Stop } => {
            let cfg = cli.load_config()?;
            let stopped = ChromeHost::stop_persistent(cfg.chrome.persistent_port).await?;
            println!("{}", if stopped { "stopped" } else { "not running" });
            return Ok(0);
        }
        Command::Serve { host, port } => return serve(&cli, host, *port).await,
        Command::Mcp => return mcp(&cli).await,
        Command::Up(args) => return up(&cli, args).await,
        _ => {}
    }

    let cfg = cli.load_config()?;
    if cfg.panes.is_empty() {
        bail!("no panes selected");
    }
    let orch = Orchestrator::start(cfg).await?;
    for h in orch.panes().iter().filter(|h| h.driver.is_none()) {
        eprintln!("warn: pane `{}` unavailable: {}", h.config.id, h.error.as_deref().unwrap_or("?"));
    }
    let result = tokio::select! {
        r = run_with(&cli, &orch) => r,
        _ = tokio::signal::ctrl_c() => Ok(130),
    };
    orch.shutdown().await;
    result
}

async fn navigate_first(orch: &Orchestrator, nav: &NavArgs, json: bool) -> Result<bool> {
    match &nav.url {
        Some(url) => {
            let out = orch.navigate_all(url, &[]).await?;
            if !json {
                print_outcomes(false, "open", &out)?;
            }
            Ok(out.iter().all(|o| o.ok))
        }
        None => Ok(true),
    }
}

async fn run_with(cli: &Cli, orch: &Orchestrator) -> Result<i32> {
    let json = cli.json;
    let code = |ok: bool| if ok { 0 } else { 1 };
    match &cli.command {
        Command::Open { url_or_path } => {
            let out = orch.navigate_all(url_or_path, &[]).await?;
            Ok(code(print_outcomes(json, "open", &out)?))
        }
        Command::Tap { target, at, nav } => {
            let nav_ok = navigate_first(orch, nav, json).await?;
            let action = match (target, at) {
                (Some(t), _) => Action::TapTarget { selector_or_text: t.clone() },
                (None, Some((x, y))) => Action::TapRatio { x_pct: *x, y_pct: *y },
                (None, None) => bail!("give a target or --at X,Y"),
            };
            let out = orch.act_all(&action, &[]).await?;
            Ok(code(print_outcomes(json, "tap", &out)? && nav_ok))
        }
        Command::Type { text, nav } => {
            let nav_ok = navigate_first(orch, nav, json).await?;
            let out = orch.act_all(&Action::TypeText { text: text.clone() }, &[]).await?;
            Ok(code(print_outcomes(json, "type", &out)? && nav_ok))
        }
        Command::Scroll { dx, dy, nav } => {
            let nav_ok = navigate_first(orch, nav, json).await?;
            let out = orch.act_all(&Action::Scroll { dx: *dx, dy: *dy }, &[]).await?;
            Ok(code(print_outcomes(json, "scroll", &out)? && nav_ok))
        }
        Command::Reload { hot } => {
            let action = if *hot { Action::HotReload } else { Action::Reload };
            let out = orch.act_all(&action, &[]).await?;
            Ok(code(print_outcomes(json, action.name(), &out)?))
        }
        Command::Capture { name, nav } => {
            let nav_ok = navigate_first(orch, nav, json).await?;
            let shots = orch.capture_all(name, &[]).await?;
            let mut ok = nav_ok;
            let rows: Vec<serde_json::Value> = shots
                .iter()
                .map(|(id, r)| match r {
                    Ok(p) => serde_json::json!({ "pane_id": id, "ok": true, "path": p }),
                    Err(e) => {
                        ok = false;
                        serde_json::json!({ "pane_id": id, "ok": false, "error": format!("{e:#}") })
                    }
                })
                .collect();
            if json {
                print_json(&rows)?;
            } else {
                for (id, r) in &shots {
                    match r {
                        Ok(p) => println!("ok   {id:<12} {}", p.display()),
                        Err(e) => println!("FAIL {id:<12} {e:#}"),
                    }
                }
            }
            Ok(code(ok))
        }
        Command::Diff {
            left,
            right,
            structure,
            roles,
            tolerance,
            crop_top,
            crop_bottom,
            no_normalize,
            save_baseline,
            baseline,
            nav,
        } => {
            let nav_ok = navigate_first(orch, nav, json).await?;
            let mut opts: DiffOptions = orch.config().diff.into();
            if let Some(t) = tolerance {
                opts.tolerance = *t;
            }
            if let Some(c) = crop_top {
                opts.crop_top_pct = *c;
            }
            if let Some(c) = crop_bottom {
                opts.crop_bottom_pct = *c;
            }
            if *no_normalize {
                opts.normalize_size = false;
            }
            if let Some(name) = save_baseline {
                let (dir, out) = orch.save_baseline(name, &[]).await?;
                let ok = print_outcomes(json, "baseline", &out)?;
                if !json {
                    println!("saved to {}", dir.display());
                }
                return Ok(code(ok && nav_ok));
            }
            if let Some(name) = baseline {
                let cmp = orch.compare_baseline(name, &[], &opts).await?;
                if json {
                    print_json(&cmp)?;
                } else {
                    for c in &cmp {
                        let px = c.pixel.as_ref().map(|p| format!("{:.2}% px", p.diff_pct)).unwrap_or("-".into());
                        let st = c
                            .structure
                            .as_ref()
                            .map(|s| format!("{:.3} similar", s.similarity_ratio))
                            .unwrap_or("-".into());
                        let hl = c.highlight_png.as_ref().map(|p| format!("  {}", p.display())).unwrap_or_default();
                        let err = c.error.as_ref().map(|e| format!("  ({e})")).unwrap_or_default();
                        println!("{:<12} {px:>10} {st:>14}{hl}{err}", c.pane_id);
                    }
                }
                return Ok(code(cmp.iter().all(|c| c.error.is_none()) && nav_ok));
            }
            let ids: Vec<String> = orch.panes().iter().map(|h| h.config.id.clone()).collect();
            let l = left.clone().or_else(|| ids.first().cloned()).context("no panes")?;
            let r = right.clone().or_else(|| ids.get(1).cloned()).context("diff needs two panes")?;
            if *structure {
                let d = orch.diff_structure(&l, &r, &StructureOptions { include_roles: *roles }).await?;
                if json {
                    print_json(&d)?;
                } else {
                    println!(
                        "{l} vs {r}: similarity {:.3} ({} common, {} only in {l}, {} only in {r})",
                        d.similarity_ratio,
                        d.common_count,
                        d.only_in_left.len(),
                        d.only_in_right.len()
                    );
                    for s in d.only_in_left.iter().take(30) {
                        println!("  - {s}");
                    }
                    for s in d.only_in_right.iter().take(30) {
                        println!("  + {s}");
                    }
                }
            } else {
                let d = orch.diff_panes(&l, &r, &opts).await?;
                if json {
                    print_json(&d)?;
                } else {
                    println!(
                        "{l} vs {r}: {:.2}% differ ({} of {} px, {}x{})\n  highlight: {}",
                        d.pixel.diff_pct,
                        d.pixel.diff_pixels,
                        d.pixel.total_pixels,
                        d.pixel.width,
                        d.pixel.height,
                        d.highlight_png.display()
                    );
                }
            }
            Ok(code(nav_ok))
        }
        Command::Inspect { max_lines, tree, nav } => {
            let nav_ok = navigate_first(orch, nav, json).await?;
            if *tree {
                let trees = orch.ui_tree_all(&[]).await?;
                let out: serde_json::Map<String, serde_json::Value> = trees
                    .into_iter()
                    .map(|(id, r)| {
                        let v = match r {
                            Ok(t) => serde_json::to_value(t).unwrap_or_default(),
                            Err(e) => serde_json::json!({ "error": format!("{e:#}") }),
                        };
                        (id, v)
                    })
                    .collect();
                print_json(&out)?;
                return Ok(code(nav_ok));
            }
            let snaps = orch.inspect_fast(&[], *max_lines).await?;
            if json {
                print_json(&snaps)?;
            } else {
                for s in &snaps {
                    println!(
                        "== {} [{:?}] {} ({} ms)",
                        s.pane_id,
                        s.status,
                        s.current_url.as_deref().unwrap_or("-"),
                        s.elapsed_ms
                    );
                    for l in &s.ui_summary_lines {
                        println!("  {l}");
                    }
                    for e in &s.recent_errors {
                        println!("  ! {e}");
                    }
                }
            }
            Ok(code(nav_ok && snaps.iter().all(|s| s.status == crate::model::PaneStatus::Ready)))
        }
        Command::Logs { duration, follow, level, grep, source, since, nav } => {
            let mut filter = LogFilter { min_level: *level, sources: source.clone(), ..Default::default() };
            if let Some(g) = grep {
                filter = filter.with_pattern(g).context("--grep")?;
            }
            let mut rx = orch.logs().subscribe();
            // Entries buffered while the panes started.
            let early = orch.logs().query(&filter, chrono::Utc::now());
            let stream = since.is_none();
            if stream {
                for e in &early {
                    print_log(json, e)?;
                }
            }
            navigate_first(orch, nav, json).await?;
            let deadline = (!follow).then(|| tokio::time::Instant::now() + Duration::from_secs(*duration));
            loop {
                let next = async {
                    match deadline {
                        Some(d) => tokio::time::timeout_at(d, rx.recv()).await.ok(),
                        None => Some(rx.recv().await),
                    }
                };
                match next.await {
                    None => break,
                    Some(Ok(e)) => {
                        if stream && filter.matches(&e, chrono::Utc::now()) {
                            print_log(json, &e)?;
                        }
                    }
                    Some(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                    Some(Err(_)) => break,
                }
            }
            if let Some(secs) = since {
                let f = LogFilter { since_secs: Some(*secs), ..filter };
                for e in orch.logs().query(&f, chrono::Utc::now()) {
                    print_log(json, &e)?;
                }
            }
            Ok(0)
        }
        Command::Scenario { file } => {
            let src = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
            let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("toml");
            let scenario =
                Scenario::from_str_with_ext(&src, ext).with_context(|| format!("parsing {}", file.display()))?;
            let report = orch.run_scenario(&scenario).await?;
            if json {
                print_json(&report)?;
            } else {
                for s in &report.steps {
                    let mark = if s.ok { "ok  " } else { "FAIL" };
                    println!("{mark} #{:<3} {:<16} {:>6} ms  {}", s.index, s.kind, s.elapsed_ms, s.detail);
                }
                for (pane, c) in &report.log_counts {
                    println!("logs {pane:<12} error {} warn {} info {} debug {}", c.error, c.warn, c.info, c.debug);
                }
                println!(
                    "{} `{}` in {} ms (artifacts: {})",
                    if report.passed { "PASSED" } else { "FAILED" },
                    report.name,
                    report.elapsed_ms,
                    report.artifacts_dir
                );
            }
            Ok(code(report.passed))
        }
        Command::Devices
        | Command::Emulator { .. }
        | Command::Chrome { .. }
        | Command::Serve { .. }
        | Command::Mcp
        | Command::Up(_) => {
            unreachable!("handled before the panes start")
        }
    }
}

/// Resolves on Ctrl-C or SIGTERM.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

/// A session for `serve` / `mcp`, started in the background so the first request is quick.
fn start_session(cli: &Cli) -> Result<Arc<Session>> {
    let cfg = cli.load_config()?;
    if cfg.panes.is_empty() {
        bail!("no panes selected");
    }
    let session = Session::new(cfg, &cli.session_label());
    let warm = session.clone();
    tokio::spawn(async move {
        match warm.warm_up().await {
            Ok(()) => {
                if let Ok(state) = warm.state().await {
                    for p in state.panes.iter().filter(|p| p.error.is_some()) {
                        tracing::warn!(pane = %p.id, "unavailable: {}", p.error.as_deref().unwrap_or("?"));
                    }
                }
            }
            Err(e) => tracing::error!("starting panes: {e:#}"),
        }
    });
    Ok(session)
}

async fn serve(cli: &Cli, host: &str, port: u16) -> Result<i32> {
    let (listener, addr) = crate::server::bind(host, port).await?;
    if !addr.ip().is_loopback() {
        eprintln!("warn: the dashboard has no authentication and is reachable on {addr}");
    }
    let session = start_session(cli)?;
    println!("wia dashboard: http://{addr}/");
    crate::server::serve(session, listener, stop_signal()).await?;
    Ok(0)
}

async fn mcp(cli: &Cli) -> Result<i32> {
    // stdout belongs to JSON-RPC: nothing else may print there.
    let session = start_session(cli)?;
    let server = Arc::new(McpServer::new(session.clone()));
    tokio::select! {
        r = crate::mcp::serve(server, tokio::io::stdin(), tokio::io::stdout()) => r?,
        _ = stop_signal() => session.shutdown().await,
    }
    Ok(0)
}

/// Like [`stop_signal`], but the handlers are installed when this is called,
/// not on first poll: `wia up` must never die of a signal with children left
/// behind (they run in their own process groups, so the terminal's Ctrl-C does
/// not reach them). SIGHUP (terminal closed) counts too.
fn stop_signal_now() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let int = signal(SignalKind::interrupt()).ok();
        let term = signal(SignalKind::terminate()).ok();
        let hup = signal(SignalKind::hangup()).ok();
        async move {
            async fn recv(s: Option<tokio::signal::unix::Signal>) {
                match s {
                    Some(mut s) => {
                        s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            }
            tokio::select! {
                _ = recv(int) => {}
                _ = recv(term) => {}
                _ = recv(hup) => {}
            }
        }
    }
    #[cfg(not(unix))]
    stop_signal()
}

/// `wia up`: see [`Command::Up`].
async fn up(cli: &Cli, args: &UpArgs) -> Result<i32> {
    let stop = stop_signal_now();
    let cfg = cli.load_config()?;
    if cfg.panes.is_empty() {
        bail!("no panes selected");
    }
    let base_dir = cli.config_base_dir()?;
    // Bind first so a busy port fails before anything starts.
    let listener =
        if args.mcp || args.no_serve { None } else { Some(crate::server::bind(&args.host, args.port).await?) };

    let session = Session::new(cfg.clone(), &cli.session_label());
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    session.set_start_gate(gate_rx);
    let web: Vec<String> =
        cfg.panes.iter().filter(|p| p.kind == PaneKind::Web && p.url_base.is_some()).map(|p| p.id.clone()).collect();
    if !web.is_empty() {
        session.set_initial_navigation("/", web);
    }
    let launcher = Arc::new(Launcher::new(
        session.logs().clone(),
        LaunchOptions {
            base_dir,
            ready_timeout: Duration::from_secs(args.ready_timeout),
            boot: !args.no_boot,
            window: args.window,
            echo: true,
        },
    ));

    // VM Service URIs printed by `flutter run` (also after a restart) re-attach the pane.
    let forward = {
        let mut found = launcher.subscribe_vm_uris();
        let session = session.clone();
        tokio::spawn(async move {
            loop {
                match found.recv().await {
                    Ok(f) => {
                        if let Err(e) = session.attach_flutter_vm(&f.pane_id, &f.uri).await {
                            tracing::warn!(pane = %f.pane_id, "attaching to {}: {e:#}", f.uri);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    };

    // Devices → start_cmds → ready, then let the panes start. Requests that need
    // the panes wait for this; the MCP handshake and the dashboard page do not.
    let warm = !args.no_serve;
    let pipeline = {
        let launcher = launcher.clone();
        let session = session.clone();
        let mut cfg = cfg;
        tokio::spawn(async move {
            launcher.ensure_devices(&mut cfg).await;
            for p in &cfg.panes {
                if let Some(d) = &p.device_id {
                    let _ = session.set_device_id(&p.id, d).await;
                }
            }
            if let Err(e) = launcher.spawn_all(&cfg) {
                tracing::warn!("start_cmd: {e:#}");
            }
            let outcomes = launcher.wait_ready().await;
            let ready = outcomes.iter().filter(|o| o.ready).count();
            for o in outcomes.iter().filter(|o| o.ready) {
                eprintln!("wia up: {} ready in {} ms", o.pane_id, o.elapsed_ms);
            }
            eprintln!("wia up: {ready}/{} start_cmd(s) ready", outcomes.len());
            let _ = gate_tx.send(true);
            if warm {
                if let Err(e) = session.warm_up().await {
                    tracing::error!("starting panes: {e:#}");
                }
            }
        })
    };

    let result: Result<()> = if args.mcp {
        // stdout belongs to JSON-RPC: start_cmd output is echoed to stderr only.
        let server = Arc::new(McpServer::new(session.clone()));
        tokio::select! {
            r = crate::mcp::serve(server, tokio::io::stdin(), tokio::io::stdout()) => r,
            _ = stop => Ok(()),
        }
    } else if let Some((listener, addr)) = listener {
        if !addr.ip().is_loopback() {
            eprintln!("warn: the dashboard has no authentication and is reachable on {addr}");
        }
        println!("wia dashboard: http://{addr}/");
        crate::server::serve(session.clone(), listener, stop).await
    } else {
        stop.await;
        Ok(())
    };

    pipeline.abort();
    forward.abort();
    session.shutdown().await;
    launcher.shutdown().await;
    result.map(|()| 0)
}

fn print_log(json: bool, e: &crate::model::LogEntry) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(e)?);
    } else {
        println!("{}", format_entry(e));
    }
    Ok(())
}

async fn devices(json: bool) -> Result<i32> {
    let found = Discovery::probe().await;
    if json {
        print_json(&found)?;
        return Ok(0);
    }
    let Discovery { chrome, ios_simulators: sims, idb, android_devices: adb_devices, android_avds: avds } = found;
    match &chrome {
        Ok(p) => println!("chrome:   {p}"),
        Err(e) => println!("chrome:   (none) {e}"),
    }
    match &sims {
        Ok(list) => {
            let booted: Vec<_> = list.iter().filter(|d| d.is_booted()).collect();
            let available = list.iter().filter(|d| d.is_available).count();
            println!("ios:      {} booted, {available} available", booted.len());
            for d in booted {
                println!("          {}  {} ({})", d.udid, d.name, d.runtime);
            }
        }
        Err(e) => println!("ios:      unavailable: {e}"),
    }
    println!("idb:      {}", idb.as_deref().unwrap_or("(not installed: taps / typing on iOS are unavailable)"));
    match &adb_devices {
        Ok(list) if list.is_empty() => println!("android:  no devices"),
        Ok(list) => {
            println!("android:  {} device(s)", list.len());
            for d in list {
                println!("          {}  {} {}", d.serial, d.state, d.model.as_deref().unwrap_or(""));
            }
        }
        Err(e) => println!("android:  unavailable: {e}"),
    }
    match &avds {
        Ok(list) if list.is_empty() => println!("avds:     none"),
        Ok(list) => println!("avds:     {}", list.join(", ")),
        Err(e) => println!("avds:     unavailable: {e}"),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_common_invocations() {
        let c = Cli::try_parse_from(["wia", "--preset", "fast", "-p", "iphone,pixel", "tap", "--at", "50,25"]).unwrap();
        assert_eq!(c.panes, ["iphone", "pixel"]);
        assert!(matches!(c.command, Command::Tap { at: Some((x, y)), .. } if x == 50.0 && y == 25.0));
        assert!(Cli::try_parse_from(["wia", "tap", "--at", "150,2"]).is_err());
        let c = Cli::try_parse_from(["wia", "diff", "web", "ios", "--structure", "--json"]).unwrap();
        assert!(c.json && matches!(c.command, Command::Diff { structure: true, .. }));
        let c = Cli::try_parse_from(["wia", "logs", "--level", "warn", "--source", "console,network"]).unwrap();
        assert!(
            matches!(c.command, Command::Logs { level: Some(LogLevel::Warn), ref source, .. } if source.len() == 2)
        );
        assert!(Cli::try_parse_from(["wia", "diff", "--baseline", "a", "--save-baseline", "b"]).is_err());
        assert!(Cli::try_parse_from(["wia", "scroll", "--dy", "-300"]).is_ok());
        let c = Cli::try_parse_from(["wia", "emulator", "start", "Pixel_9", "--headless"]).unwrap();
        assert!(matches!(c.command, Command::Emulator { command: EmulatorCommand::Start { headless: true, .. } }));
    }

    #[test]
    fn parses_up_and_its_dev_alias() {
        let c = Cli::try_parse_from(["wia", "up"]).unwrap();
        let Command::Up(a) = c.command else { panic!("not up") };
        assert_eq!((a.host.as_str(), a.port, a.ready_timeout), ("127.0.0.1", 7777, 60));
        assert!(!a.mcp && !a.no_serve && !a.no_boot && !a.window);
        let c = Cli::try_parse_from(["wia", "-c", "x/wia.toml", "dev", "--mcp", "--no-boot", "--ready-timeout", "5"])
            .unwrap();
        let Command::Up(a) = c.command else { panic!("dev is up") };
        assert!(a.mcp && a.no_boot && a.ready_timeout == 5);
        assert!(Cli::try_parse_from(["wia", "up", "--mcp", "--no-serve"]).is_err());
        assert!(Cli::try_parse_from(["wia", "up", "--window", "--port", "0"]).is_ok());
    }

    #[test]
    fn config_base_dir_follows_the_config_file() {
        let cwd = std::env::current_dir().unwrap();
        let c = Cli::try_parse_from(["wia", "-c", "sub/dir/wia.toml", "up"]).unwrap();
        assert_eq!(c.config_base_dir().unwrap(), cwd.join("sub/dir"));
        let c = Cli::try_parse_from(["wia", "-c", "/abs/wia.toml", "up"]).unwrap();
        assert_eq!(c.config_base_dir().unwrap(), PathBuf::from("/abs"));
        let c = Cli::try_parse_from(["wia", "--preset", "fast", "up"]).unwrap();
        assert_eq!(c.config_base_dir().unwrap(), cwd);
    }

    #[test]
    fn preset_and_pane_filter() {
        let c = Cli::try_parse_from(["wia", "--preset", "fast", "-p", "desktop", "inspect"]).unwrap();
        let cfg = c.load_config().unwrap();
        assert_eq!(cfg.panes.len(), 1);
        let c = Cli::try_parse_from(["wia", "--preset", "fast", "-p", "zzz", "inspect"]).unwrap();
        assert!(c.load_config().is_err());
    }
}
