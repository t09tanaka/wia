//! `wia up`: boot the simulator / emulator a pane needs, run each pane's
//! `start_cmd`, pick the Flutter VM Service URI out of its output, wait until
//! it is ready, and stop every process again.
//!
//! Every `start_cmd` runs through `sh -c` in its own process group, so
//! shutdown reaches the whole tree (`npm` → `node`, `flutter` → `dart`, …).

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::future::join_all;
use regex::Regex;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, watch, Notify};

use crate::config::{expand_start_cmd, PaneConfig, WiaConfig};
use crate::drivers::flutter::normalize_vm_uri;
use crate::drivers::process::run_text;
use crate::drivers::{android, ios};
use crate::logs::LogManager;
use crate::model::{LogEntry, LogLevel, LogSource, PaneKind};

pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(60);
const DEVICE_BOOT_TIMEOUT: Duration = Duration::from_secs(240);
const TERM_GRACE: Duration = Duration::from_secs(3);
const KILL_GRACE: Duration = Duration::from_secs(2);
const READY_POLL: Duration = Duration::from_millis(250);

// ---------------------------------------------------------------------------
// Output parsing.

fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap())
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)\b(?:https?|wss?)://[^\s"'<>`]+"#).unwrap())
}

/// Remove terminal colour / cursor escapes.
pub fn strip_ansi(s: &str) -> Cow<'_, str> {
    if s.contains('\x1b') {
        ansi_re().replace_all(s, "")
    } else {
        Cow::Borrowed(s)
    }
}

fn trim_url(u: &str) -> &str {
    u.trim_end_matches(['.', ',', ';', ')', ']', '}', '"', '\''])
}

/// `u` if it is something [`normalize_vm_uri`] can connect to.
fn accept_vm_uri(u: &str) -> Option<String> {
    let u = trim_url(u.trim());
    normalize_vm_uri(u).ok().map(|_| u.to_string())
}

/// Find the Dart VM Service URI in one line of `flutter run` / `dart` output.
///
/// Recognised forms (with or without ANSI colours):
/// * `A Dart VM Service on <device> is available at: http://127.0.0.1:50300/abc=/`
/// * `The Dart VM service is listening on http://127.0.0.1:8181/abc=/`
/// * `An Observatory debugger and profiler on <device> is available at: http://…/` (older Flutter)
/// * `Observatory listening on http://127.0.0.1:8181/` (older Dart)
/// * `Debug service listening on ws://127.0.0.1:50300/abc=/ws`
/// * DevTools links: `…DevTools… available at: http://127.0.0.1:9100?uri=http://127.0.0.1:50300/abc=/`
/// * `flutter run --machine`: `[{"event":"app.debugPort","params":{"wsUri":"ws://…/ws",…}}]`
///
/// Other URLs (a dev server's `http://localhost:3000`, a bare DevTools page) are ignored.
pub fn extract_vm_service_uri(line: &str) -> Option<String> {
    let clean = strip_ansi(line);
    let lower = clean.to_ascii_lowercase();
    if let Some(i) = lower.find("\"wsuri\"") {
        return url_re().find(&clean[i..]).and_then(|m| accept_vm_uri(m.as_str()));
    }
    let names_service = ["vm service", "vmservice", "observatory", "debug service"].iter().any(|k| lower.contains(k));
    let names_devtools = lower.contains("devtools");
    if !names_service && !names_devtools {
        return None;
    }
    for m in url_re().find_iter(&clean) {
        let raw = trim_url(m.as_str());
        if let Ok(u) = url::Url::parse(raw) {
            if let Some((_, inner)) = u.query_pairs().find(|(k, _)| k == "uri") {
                if let Some(found) = accept_vm_uri(&inner) {
                    return Some(found);
                }
                continue;
            }
        }
        // A DevTools page without `uri=` is not the VM service.
        if names_service {
            if let Some(found) = accept_vm_uri(raw) {
                return Some(found);
            }
        }
    }
    None
}

fn error_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(error|exception|fatal|panic|panicked|failed)\b").unwrap())
}

fn warn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(warn|warning)\b").unwrap())
}

/// Level of a `start_cmd` output line, from its wording.
pub fn classify_line(line: &str) -> LogLevel {
    if error_re().is_match(line) {
        LogLevel::Error
    } else if warn_re().is_match(line) {
        LogLevel::Warn
    } else {
        LogLevel::Info
    }
}

fn looks_like_flutter(cmd: &str) -> bool {
    cmd.split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '/'))
        .any(|w| matches!(w, "flutter" | "fvm" | "dart"))
}

// ---------------------------------------------------------------------------
// Process groups.

/// Whether any process of group `pgid` is still alive (zombies included).
#[cfg(unix)]
pub fn process_group_alive(pgid: u32) -> bool {
    signal_group(pgid, 0)
}

#[cfg(unix)]
fn signal_group(pgid: u32, sig: libc::c_int) -> bool {
    // Never 0 or 1: killpg(0) is our own group.
    if pgid <= 1 {
        return false;
    }
    // SAFETY: killpg only takes plain integers.
    unsafe { libc::killpg(pgid as libc::pid_t, sig) == 0 }
}

struct Managed {
    name: String,
    pgid: u32,
    /// Asks the reaper to kill the child itself (the only way off Unix).
    stop: Arc<Notify>,
}

/// Wait for `child` (so it never lingers as a zombie), or kill it when `stop` fires.
async fn reap(mut child: Child, stop: Arc<Notify>) -> Option<ExitStatus> {
    tokio::select! {
        st = child.wait() => st.ok(),
        _ = stop.notified() => {
            let _ = child.start_kill();
            child.wait().await.ok()
        }
    }
}

// ---------------------------------------------------------------------------
// The launcher.

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// Directory `cwd` is relative to (the config file's directory).
    pub base_dir: PathBuf,
    /// How long to wait for every pane to become ready.
    pub ready_timeout: Duration,
    /// Boot simulators / emulators that are not running.
    pub boot: bool,
    /// Show the Android emulator window even when the pane says `headless`.
    pub window: bool,
    /// Copy every output line to stderr as `[pane] line`.
    pub echo: bool,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            base_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            ready_timeout: DEFAULT_READY_TIMEOUT,
            boot: true,
            window: false,
            echo: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Readiness {
    Waiting,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReadyOutcome {
    pub pane_id: String,
    pub ready: bool,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A VM Service URI seen in a pane's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmServiceFound {
    pub pane_id: String,
    pub uri: String,
}

struct ReadyEntry {
    pane_id: String,
    started: Instant,
    rx: watch::Receiver<Readiness>,
}

/// Everything the output readers of one pane need.
struct PaneIo {
    pane_id: String,
    source: LogSource,
    logs: Arc<LogManager>,
    echo: bool,
    ready_re: Option<Regex>,
    ready_on_vm: bool,
    ready: watch::Sender<Readiness>,
    vm_uris: Arc<StdMutex<HashMap<String, String>>>,
    vm_tx: broadcast::Sender<VmServiceFound>,
}

impl PaneIo {
    fn log(&self, level: LogLevel, source: LogSource, msg: impl Into<String>) {
        let msg = msg.into();
        if self.echo {
            eprintln!("[{}] {msg}", self.pane_id);
        }
        self.logs.push(LogEntry::now(&self.pane_id, level, source, msg));
    }

    fn line(&self, raw: &str) {
        let clean = strip_ansi(raw);
        let line = clean.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            return;
        }
        self.log(classify_line(line), self.source, line);
        if let Some(uri) = extract_vm_service_uri(line) {
            let fresh =
                self.vm_uris.lock().unwrap_or_else(|e| e.into_inner()).insert(self.pane_id.clone(), uri.clone())
                    != Some(uri.clone());
            if fresh {
                self.log(LogLevel::Info, LogSource::Flutter, format!("wia: attaching to Flutter VM service {uri}"));
                let _ = self.vm_tx.send(VmServiceFound { pane_id: self.pane_id.clone(), uri });
            }
            if self.ready_on_vm {
                self.mark_ready();
            }
        }
        if self.ready_re.as_ref().is_some_and(|re| re.is_match(line)) {
            self.mark_ready();
        }
    }

    fn mark_ready(&self) {
        self.ready.send_if_modified(|s| {
            let changed = *s == Readiness::Waiting;
            if changed {
                *s = Readiness::Ready;
            }
            changed
        });
    }

    fn fail(&self, why: String) {
        self.ready.send_if_modified(|s| {
            let changed = *s == Readiness::Waiting;
            if changed {
                *s = Readiness::Failed(why);
            }
            changed
        });
    }

    fn waiting(&self) -> bool {
        *self.ready.borrow() == Readiness::Waiting
    }
}

async fn pump<R: AsyncRead + Unpin>(reader: R, io: Arc<PaneIo>) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => io.line(&String::from_utf8_lossy(&buf)),
        }
    }
}

/// Whether `url` answers: any HTTP status below 500 for `http://`; a TCP
/// connection for other schemes (this build has no TLS client).
async fn probe_ready_url(client: &reqwest::Client, url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    if u.scheme() == "http" {
        return client.get(u).send().await.map(|r| r.status().as_u16() < 500).unwrap_or(false);
    }
    let (Some(host), Some(port)) = (u.host_str(), u.port_or_known_default()) else { return false };
    let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
    matches!(
        tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect((host.as_str(), port))).await,
        Ok(Ok(_))
    )
}

/// Runs `start_cmd`s and the emulators `wia up` boots, and stops them again.
pub struct Launcher {
    logs: Arc<LogManager>,
    opts: LaunchOptions,
    procs: StdMutex<Vec<Managed>>,
    closed: Arc<AtomicBool>,
    ready: StdMutex<Vec<ReadyEntry>>,
    vm_uris: Arc<StdMutex<HashMap<String, String>>>,
    vm_tx: broadcast::Sender<VmServiceFound>,
}

impl Launcher {
    pub fn new(logs: Arc<LogManager>, opts: LaunchOptions) -> Self {
        let (vm_tx, _) = broadcast::channel(64);
        Self {
            logs,
            opts,
            procs: StdMutex::new(Vec::new()),
            closed: Arc::new(AtomicBool::new(false)),
            ready: StdMutex::new(Vec::new()),
            vm_uris: Arc::new(StdMutex::new(HashMap::new())),
            vm_tx,
        }
    }

    /// Boot devices, start every `start_cmd` and wait until they are ready
    /// (or [`LaunchOptions::ready_timeout`] passes). `config` gets the device ids
    /// that were resolved, so drivers attach to the device `{device_id}` named.
    pub async fn start(config: &mut WiaConfig, logs: Arc<LogManager>, opts: LaunchOptions) -> Result<Arc<Self>> {
        let launcher = Arc::new(Self::new(logs, opts));
        launcher.run(config).await?;
        Ok(launcher)
    }

    /// [`Launcher::ensure_devices`], [`Launcher::spawn_all`] and [`Launcher::wait_ready`].
    pub async fn run(&self, config: &mut WiaConfig) -> Result<Vec<ReadyOutcome>> {
        self.ensure_devices(config).await;
        self.spawn_all(config)?;
        Ok(self.wait_ready().await)
    }

    /// VM Service URIs found so far, by pane.
    pub fn vm_uris(&self) -> HashMap<String, String> {
        self.vm_uris.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Every VM Service URI found from now on (a new one after each `flutter run` restart).
    pub fn subscribe_vm_uris(&self) -> broadcast::Receiver<VmServiceFound> {
        self.vm_tx.subscribe()
    }

    /// Process group ids of everything still running.
    pub fn process_groups(&self) -> Vec<u32> {
        self.procs.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|p| p.pgid).collect()
    }

    fn log(&self, pane: &str, level: LogLevel, msg: impl Into<String>) {
        let msg = msg.into();
        if self.opts.echo {
            eprintln!("[{pane}] {msg}");
        }
        match level {
            LogLevel::Error | LogLevel::Warn => tracing::warn!(pane, "{msg}"),
            _ => tracing::info!(pane, "{msg}"),
        }
        self.logs.push(LogEntry::now(pane, level, LogSource::Proc, msg));
    }

    // -- devices ------------------------------------------------------------

    /// Resolve (and unless `boot` is off, boot) the simulator / emulator of
    /// every `ios_sim` / `android_emu` pane, writing its id into `device_id`.
    /// Failures are logged and leave the pane as it was.
    pub async fn ensure_devices(&self, config: &mut WiaConfig) {
        let of_kind =
            |kind: PaneKind| -> Vec<PaneConfig> { config.panes.iter().filter(|p| p.kind == kind).cloned().collect() };
        let (ios_panes, android_panes) = (of_kind(PaneKind::IosSim), of_kind(PaneKind::AndroidEmu));
        // One kind after another inside a group, so two panes do not boot two devices.
        let ios = async {
            let mut out = Vec::new();
            for p in ios_panes {
                let r = self.ensure_ios(&p).await;
                out.push((p.id, r));
            }
            out
        };
        let android = async {
            let mut out = Vec::new();
            for p in android_panes {
                let r = self.ensure_android(&p).await;
                out.push((p.id, r));
            }
            out
        };
        let (a, b) = tokio::join!(ios, android);
        for (id, r) in a.into_iter().chain(b) {
            match r {
                Ok(device) => {
                    if let Some(p) = config.panes.iter_mut().find(|p| p.id == id) {
                        p.device_id = Some(device);
                    }
                }
                Err(e) => self.log(&id, LogLevel::Warn, format!("wia: no device: {e:#}")),
            }
        }
    }

    async fn ensure_ios(&self, pane: &PaneConfig) -> Result<String> {
        let devices = ios::list_devices().await.context("simctl unavailable")?;
        let pick = match pane.device_id.as_deref() {
            Some(w) => devices
                .iter()
                .filter(|d| d.udid == w || d.name == w)
                .min_by_key(|d| (!d.is_booted(), !d.is_available))
                .ok_or_else(|| anyhow!("simulator {w} not found"))?,
            None => match devices.iter().find(|d| d.is_booted()) {
                Some(d) => d,
                None if self.opts.boot => devices
                    .iter()
                    .find(|d| d.is_available && d.name.starts_with("iPhone"))
                    .ok_or_else(|| anyhow!("no available iPhone simulator"))?,
                None => bail!("no booted simulator (--no-boot)"),
            },
        };
        let udid = pick.udid.clone();
        if pick.is_booted() {
            return Ok(udid);
        }
        if !self.opts.boot {
            bail!("simulator {} is not booted (--no-boot)", pick.name);
        }
        self.log(&pane.id, LogLevel::Info, format!("wia: booting simulator {} ({udid})", pick.name));
        let xcrun = ios::xcrun();
        // `boot` fails if the device is booting already; `bootstatus -b` is the real check.
        let _ = run_text(&xcrun, ["simctl", "boot", udid.as_str()], Duration::from_secs(60)).await;
        run_text(&xcrun, ["simctl", "bootstatus", udid.as_str(), "-b"], DEVICE_BOOT_TIMEOUT)
            .await
            .with_context(|| format!("waiting for simulator {udid} to boot"))?;
        self.log(&pane.id, LogLevel::Info, format!("wia: simulator {udid} booted"));
        Ok(udid)
    }

    async fn ensure_android(&self, pane: &PaneConfig) -> Result<String> {
        let adb = android::resolve_adb()?;
        let devices = android::list_devices(&adb).await.unwrap_or_default();
        match &pane.device_id {
            Some(id) if devices.iter().any(|d| &d.serial == id && d.is_ready()) => return Ok(id.clone()),
            None => {
                if let Some(d) = devices.iter().find(|d| d.is_ready()) {
                    return Ok(d.serial.clone());
                }
            }
            Some(_) => {}
        }
        if !self.opts.boot {
            bail!("no Android device connected (--no-boot)");
        }
        let avd = match &pane.avd {
            Some(a) => a.clone(),
            None => android::list_avds()
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("no AVD to boot (create one in Android Studio or set `avd`)"))?,
        };
        let headless = pane.headless.unwrap_or(true) && !self.opts.window;
        let running: Vec<String> = devices.iter().filter(|d| d.is_emulator()).map(|d| d.serial.clone()).collect();
        self.log(&pane.id, LogLevel::Info, format!("wia: booting emulator {avd} (headless: {headless})"));
        self.spawn_emulator(&avd, headless)?;
        let serial = android::wait_for_boot_excluding(&adb, &running, DEVICE_BOOT_TIMEOUT).await?;
        self.log(&pane.id, LogLevel::Info, format!("wia: emulator {serial} booted"));
        Ok(serial)
    }

    fn spawn_emulator(&self, avd: &str, headless: bool) -> Result<()> {
        let emulator = android::resolve_emulator()?;
        let log_dir = dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("wia");
        std::fs::create_dir_all(&log_dir)?;
        let log = std::fs::File::create(log_dir.join(format!("emulator-{avd}.log")))?;
        let mut cmd = Command::new(&emulator);
        cmd.args(android::emulator_launch_args(avd, headless))
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        let (_, child, stop) = self.spawn_managed(&format!("emulator {avd}"), cmd)?;
        tokio::spawn(reap(child, stop));
        Ok(())
    }

    /// Spawn `cmd` in its own process group and record it for [`Launcher::shutdown`].
    /// The caller must hand the child to [`reap`].
    fn spawn_managed(&self, name: &str, mut cmd: Command) -> Result<(u32, Child, Arc<Notify>)> {
        #[cfg(unix)]
        cmd.process_group(0);
        cmd.kill_on_drop(true);
        let mut procs = self.procs.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            bail!("shutting down");
        }
        let child = cmd.spawn().with_context(|| format!("starting {name}"))?;
        let pgid = child.id().unwrap_or(0);
        let stop = Arc::new(Notify::new());
        procs.push(Managed { name: name.to_string(), pgid, stop: stop.clone() });
        Ok((pgid, child, stop))
    }

    // -- start_cmd ----------------------------------------------------------

    /// Start the `start_cmd` of every pane that has one. A pane that cannot be
    /// started is logged and reported by [`Launcher::wait_ready`]; the others still run.
    pub fn spawn_all(&self, config: &WiaConfig) -> Result<()> {
        for pane in config.panes.iter().filter(|p| p.start_cmd.is_some()) {
            if self.closed.load(Ordering::SeqCst) {
                bail!("shutting down");
            }
            if let Err(e) = self.spawn_pane(pane) {
                self.log(&pane.id, LogLevel::Error, format!("wia: start_cmd not started: {e:#}"));
                let (_tx, rx) = watch::channel(Readiness::Failed(format!("{e:#}")));
                self.ready.lock().unwrap_or_else(|e| e.into_inner()).push(ReadyEntry {
                    pane_id: pane.id.clone(),
                    started: Instant::now(),
                    rx,
                });
            }
        }
        Ok(())
    }

    fn spawn_pane(&self, pane: &PaneConfig) -> Result<()> {
        let Some(raw) = &pane.start_cmd else { return Ok(()) };
        let cmd = expand_start_cmd(raw, pane.device_id.as_deref())?;
        let cwd = pane.resolve_cwd(&self.opts.base_dir);
        if !cwd.is_dir() {
            bail!("cwd {} is not a directory", cwd.display());
        }
        let ready_url = pane.effective_ready_url();
        let ready_re = pane.ready_regex.as_deref().map(Regex::new).transpose().context("ready_regex")?;
        // A device pane without an explicit condition is ready once its VM service shows up.
        let ready_on_vm = ready_url.is_none() && ready_re.is_none() && pane.kind != PaneKind::Web;
        let initial = if ready_url.is_none() && ready_re.is_none() && !ready_on_vm {
            Readiness::Ready
        } else {
            Readiness::Waiting
        };
        let (tx, rx) = watch::channel(initial);
        let source = if pane.kind == PaneKind::FlutterVm || looks_like_flutter(&cmd) {
            LogSource::Flutter
        } else {
            LogSource::Proc
        };
        let io = Arc::new(PaneIo {
            pane_id: pane.id.clone(),
            source,
            logs: self.logs.clone(),
            echo: self.opts.echo,
            ready_re,
            ready_on_vm,
            ready: tx,
            vm_uris: self.vm_uris.clone(),
            vm_tx: self.vm_tx.clone(),
        });
        io.log(LogLevel::Info, LogSource::Proc, format!("wia: $ {cmd}  (in {})", cwd.display()));

        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(&cmd)
            .current_dir(&cwd)
            .env("WIA_PANE_ID", &pane.id)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(d) = &pane.device_id {
            command.env("WIA_DEVICE_ID", d);
        }
        let (_, mut child, stop) = self.spawn_managed(&format!("pane `{}`", pane.id), command)?;
        let started = Instant::now();
        let readers: Vec<_> = [
            child.stdout.take().map(|o| tokio::spawn(pump(o, io.clone()))),
            child.stderr.take().map(|e| tokio::spawn(pump(e, io.clone()))),
        ]
        .into_iter()
        .flatten()
        .collect();
        {
            let io = io.clone();
            // A command that exits 0 may have started a daemon: keep polling `ready_url`.
            let polls_url = ready_url.is_some();
            let closed = self.closed.clone();
            tokio::spawn(async move {
                let status = reap(child, stop).await;
                // Let the readers drain what was printed last (a ready line, an error).
                let _ = tokio::time::timeout(Duration::from_millis(500), join_all(readers)).await;
                let ok = status.is_some_and(|s| s.success());
                let desc = status.map(|s| s.to_string()).unwrap_or_else(|| "unknown status".into());
                if closed.load(Ordering::SeqCst) {
                    return;
                }
                if io.waiting() && !(ok && polls_url) {
                    io.fail(format!("start_cmd exited ({desc}) before it was ready"));
                }
                let level = if ok { LogLevel::Info } else { LogLevel::Error };
                io.log(level, LogSource::Proc, format!("wia: start_cmd exited ({desc})"));
            });
        }
        if let Some(url) = ready_url {
            let io = io.clone();
            let closed = self.closed.clone();
            tokio::spawn(async move {
                let client = match reqwest::Client::builder().timeout(Duration::from_secs(2)).build() {
                    Ok(c) => c,
                    Err(e) => return io.fail(format!("http client: {e}")),
                };
                while io.waiting() && !closed.load(Ordering::SeqCst) {
                    if probe_ready_url(&client, &url).await {
                        io.log(LogLevel::Info, LogSource::Proc, format!("wia: {url} is up"));
                        io.mark_ready();
                        break;
                    }
                    tokio::time::sleep(READY_POLL).await;
                }
            });
        }
        self.ready.lock().unwrap_or_else(|e| e.into_inner()).push(ReadyEntry { pane_id: pane.id.clone(), started, rx });
        Ok(())
    }

    /// Wait (up to the ready timeout) for every started pane. Late or failed
    /// panes are logged as warnings; `wia up` carries on without them.
    pub async fn wait_ready(&self) -> Vec<ReadyOutcome> {
        let entries: Vec<(String, Instant, watch::Receiver<Readiness>)> = self
            .ready
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|e| (e.pane_id.clone(), e.started, e.rx.clone()))
            .collect();
        let deadline = tokio::time::Instant::now() + self.opts.ready_timeout;
        let timeout = self.opts.ready_timeout;
        let waits = entries.into_iter().map(|(pane_id, started, mut rx)| async move {
            let _ = tokio::time::timeout_at(deadline, rx.wait_for(|s| *s != Readiness::Waiting)).await;
            let state = rx.borrow().clone();
            let elapsed_ms = started.elapsed().as_millis() as u64;
            match state {
                Readiness::Ready => ReadyOutcome { pane_id, ready: true, elapsed_ms, detail: None },
                Readiness::Failed(why) => ReadyOutcome { pane_id, ready: false, elapsed_ms, detail: Some(why) },
                Readiness::Waiting => ReadyOutcome {
                    pane_id,
                    ready: false,
                    elapsed_ms,
                    detail: Some(format!("not ready after {}s; continuing", timeout.as_secs())),
                },
            }
        });
        let outcomes = join_all(waits).await;
        for o in outcomes.iter().filter(|o| !o.ready) {
            self.log(&o.pane_id, LogLevel::Warn, format!("wia: {}", o.detail.as_deref().unwrap_or("not ready")));
        }
        outcomes
    }

    // -- shutdown -----------------------------------------------------------

    fn take_procs(&self) -> Vec<Managed> {
        let mut procs = self.procs.lock().unwrap_or_else(|e| e.into_inner());
        self.closed.store(true, Ordering::SeqCst);
        std::mem::take(&mut *procs)
    }

    /// SIGTERM every process group started here, SIGKILL what is left after a
    /// short grace period, and wait until the groups are gone.
    pub async fn shutdown(&self) {
        let procs = self.take_procs();
        if procs.is_empty() {
            return;
        }
        #[cfg(unix)]
        {
            for p in &procs {
                tracing::info!("stopping {} (pgid {})", p.name, p.pgid);
                signal_group(p.pgid, libc::SIGTERM);
            }
            let wait_gone = |procs: &[Managed], grace: Duration| {
                let pgids: Vec<u32> = procs.iter().map(|p| p.pgid).collect();
                async move {
                    let deadline = Instant::now() + grace;
                    while pgids.iter().any(|g| process_group_alive(*g)) && Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            };
            wait_gone(&procs, TERM_GRACE).await;
            let stubborn: Vec<&Managed> = procs.iter().filter(|p| process_group_alive(p.pgid)).collect();
            for p in &stubborn {
                tracing::warn!("{} ignored SIGTERM; sending SIGKILL", p.name);
                signal_group(p.pgid, libc::SIGKILL);
            }
            if !stubborn.is_empty() {
                wait_gone(&procs, KILL_GRACE).await;
            }
        }
        #[cfg(not(unix))]
        {
            for p in &procs {
                p.stop.notify_one();
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

impl Drop for Launcher {
    /// Last resort when [`Launcher::shutdown`] was not awaited (a panic, an early return).
    fn drop(&mut self) {
        let procs = self.take_procs();
        if procs.is_empty() {
            return;
        }
        #[cfg(unix)]
        {
            for p in &procs {
                signal_group(p.pgid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            while procs.iter().any(|p| process_group_alive(p.pgid)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            for p in &procs {
                signal_group(p.pgid, libc::SIGKILL);
            }
        }
        for p in &procs {
            p.stop.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_vm_service_in_flutter_output() {
        let cases = [
            (
                "A Dart VM Service on iPhone 16 is available at: http://127.0.0.1:50300/AbC_dEf=/",
                "http://127.0.0.1:50300/AbC_dEf=/",
            ),
            (
                "flutter: The Dart VM service is listening on http://127.0.0.1:8181/xyz=/",
                "http://127.0.0.1:8181/xyz=/",
            ),
            (
                "An Observatory debugger and profiler on Pixel 9 is available at: http://127.0.0.1:41234/tok=/.",
                "http://127.0.0.1:41234/tok=/",
            ),
            ("Observatory listening on http://127.0.0.1:8181/", "http://127.0.0.1:8181/"),
            ("Debug service listening on ws://127.0.0.1:50300/abc=/ws", "ws://127.0.0.1:50300/abc=/ws"),
            (
                "The Flutter DevTools debugger and profiler on iPhone 16 is available at: http://127.0.0.1:9100?uri=http://127.0.0.1:50300/abc=/",
                "http://127.0.0.1:50300/abc=/",
            ),
            (
                "DevTools: http://127.0.0.1:9100/?uri=ws%3A%2F%2F127.0.0.1%3A50300%2Fabc%3D%2Fws",
                "ws://127.0.0.1:50300/abc=/ws",
            ),
            (
                r#"[{"event":"app.debugPort","params":{"appId":"a1","port":50300,"wsUri":"ws://127.0.0.1:50300/abc=/ws","baseUri":"file:///x/"}}]"#,
                "ws://127.0.0.1:50300/abc=/ws",
            ),
            (
                "\x1b[1m\x1b[32mA Dart VM Service on macOS is available at: \x1b[0mhttp://127.0.0.1:50300/c0l0r=/\x1b[0m",
                "http://127.0.0.1:50300/c0l0r=/",
            ),
            ("  vmservice: (http://[::1]:50300/v6=/)", "http://[::1]:50300/v6=/"),
        ];
        for (line, want) in cases {
            assert_eq!(extract_vm_service_uri(line).as_deref(), Some(want), "{line:?}");
            normalize_vm_uri(want).unwrap();
        }
    }

    #[test]
    fn ignores_other_urls() {
        for line in [
            "  ➜  Local:   http://localhost:5173/",
            "ready - started server on 0.0.0.0:3000, url: http://localhost:3000",
            "Serving HTTP on 127.0.0.1 port 8000 (http://127.0.0.1:8000/) ...",
            "Download the React DevTools for a better development experience: https://reactjs.org/link/react-devtools",
            "The Flutter DevTools debugger and profiler is available at: http://127.0.0.1:9100",
            "A Dart VM Service on iPhone 16 is available at:",
            "Syncing files to device iPhone 16...",
            "",
        ] {
            assert_eq!(extract_vm_service_uri(line), None, "{line:?}");
        }
    }

    #[test]
    fn line_levels_and_flutter_commands() {
        assert_eq!(classify_line("Error: Cannot find module 'x'"), LogLevel::Error);
        assert_eq!(classify_line("Unhandled exception:"), LogLevel::Error);
        assert_eq!(classify_line("warning: unused import"), LogLevel::Warn);
        assert_eq!(classify_line("compiled with 0 errors"), LogLevel::Info);
        assert_eq!(classify_line("Syncing files to device"), LogLevel::Info);
        assert!(looks_like_flutter("flutter run -d emulator-5554"));
        assert!(looks_like_flutter("cd app && fvm flutter run"));
        assert!(looks_like_flutter("/opt/sdk/bin/flutter run"));
        assert!(!looks_like_flutter("npm run dev"));
        assert!(!looks_like_flutter("python3 -m http.server"));
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m plain"), "red plain");
    }
}
