//! `wia.toml` loading, defaults and presets.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::model::{PaneKind, Viewport};

pub const DEFAULT_CONFIG_FILE: &str = "wia.toml";
pub const DEFAULT_ARTIFACTS_DIR: &str = ".wia-artifacts";
pub const DEFAULT_LOG_BUFFER: usize = 2000;

const IPHONE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
const PIXEL_UA: &str = "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WiaConfig {
    #[serde(default = "default_artifacts_dir")]
    pub artifacts_dir: PathBuf,
    #[serde(default = "default_log_buffer")]
    pub log_buffer: usize,
    #[serde(default)]
    pub chrome: ChromeConfig,
    #[serde(default)]
    pub diff: DiffDefaults,
    #[serde(default)]
    pub panes: Vec<PaneConfig>,
}

fn default_artifacts_dir() -> PathBuf {
    PathBuf::from(DEFAULT_ARTIFACTS_DIR)
}

fn default_log_buffer() -> usize {
    DEFAULT_LOG_BUFFER
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChromeConfig {
    /// Explicit browser binary. `WIA_CHROME_BIN` and auto-detection apply otherwise.
    #[serde(default)]
    pub bin: Option<PathBuf>,
    /// Attach to an already running browser (`http://127.0.0.1:9222`) instead of launching one.
    #[serde(default)]
    pub cdp_url: Option<String>,
    #[serde(default = "yes")]
    pub headless: bool,
    /// Keep one browser alive across `wia` invocations (fixed port, cached profile).
    #[serde(default)]
    pub persistent: bool,
    /// Port used by `persistent` mode.
    #[serde(default = "default_persistent_port")]
    pub persistent_port: u16,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

fn yes() -> bool {
    true
}

fn default_persistent_port() -> u16 {
    9333
}

impl Default for ChromeConfig {
    fn default() -> Self {
        Self {
            bin: None,
            cdp_url: None,
            headless: true,
            persistent: false,
            persistent_port: default_persistent_port(),
            extra_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DiffDefaults {
    #[serde(default = "default_tolerance")]
    pub tolerance: u8,
    #[serde(default)]
    pub crop_top_pct: f64,
    #[serde(default)]
    pub crop_bottom_pct: f64,
    #[serde(default = "yes")]
    pub normalize_size: bool,
}

fn default_tolerance() -> u8 {
    12
}

impl Default for DiffDefaults {
    fn default() -> Self {
        Self { tolerance: 12, crop_top_pct: 0.0, crop_bottom_pct: 0.0, normalize_size: true }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneConfig {
    pub id: String,
    #[serde(default)]
    pub label: String,
    pub kind: PaneKind,
    /// Prefix joined onto paths given to `navigate` (`/login` -> `<url_base>/login`).
    #[serde(default)]
    pub url_base: Option<String>,
    #[serde(default)]
    pub viewport: Option<Viewport>,
    /// Block images / media / fonts and disable animations (web panes).
    #[serde(default)]
    pub no_render: bool,
    /// iOS UDID or Android serial. Auto-detected when omitted.
    #[serde(default)]
    pub device_id: Option<String>,
    /// Flutter VM Service URI (`ws://…/ws` or the `http://…/` printed by `flutter run`).
    #[serde(default)]
    pub flutter_vm_uri: Option<String>,
    /// Bundle id / package name, used to relaunch the app on `reload`.
    #[serde(default)]
    pub app_id: Option<String>,
    /// Command `wia up` runs for this pane through `sh -c` (`{device_id}` is expanded).
    /// Omit it to attach to something that is already running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_cmd: Option<String>,
    /// Working directory of `start_cmd`, relative to the config file's directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// URL polled until it answers before `start_cmd` counts as ready.
    /// Web panes with a `start_cmd` default to their `url_base`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_url: Option<String>,
    /// Regular expression on `start_cmd` output that marks it ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_regex: Option<String>,
    /// AVD `wia up` boots when no Android device is connected (default: the first AVD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avd: Option<String>,
    /// Boot that AVD without a window (default true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headless: Option<bool>,
}

/// Placeholder in `start_cmd` replaced by the pane's iOS UDID / Android serial.
pub const DEVICE_ID_PLACEHOLDER: &str = "{device_id}";

/// Expand `{device_id}` in a `start_cmd`. Ids with shell metacharacters (a
/// simulator name such as `iPhone 16`) are single-quoted.
pub fn expand_start_cmd(cmd: &str, device_id: Option<&str>) -> Result<String> {
    if !cmd.contains(DEVICE_ID_PLACEHOLDER) {
        return Ok(cmd.to_string());
    }
    let Some(id) = device_id.filter(|d| !d.trim().is_empty()) else {
        bail!("start_cmd uses {DEVICE_ID_PLACEHOLDER} but the pane has no device (boot one or set device_id)");
    };
    let safe = id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/' | '@'));
    let value = if safe { id.to_string() } else { format!("'{}'", id.replace('\'', r"'\''")) };
    Ok(cmd.replace(DEVICE_ID_PLACEHOLDER, &value))
}

impl PaneConfig {
    pub fn new(id: &str, kind: PaneKind) -> Self {
        Self {
            id: id.to_string(),
            label: id.to_string(),
            kind,
            url_base: None,
            viewport: None,
            no_render: false,
            device_id: None,
            flutter_vm_uri: None,
            app_id: None,
            start_cmd: None,
            cwd: None,
            ready_url: None,
            ready_regex: None,
            avd: None,
            headless: None,
        }
    }

    /// Where `start_cmd` runs: `cwd` (relative to `base_dir`), else `base_dir`.
    pub fn resolve_cwd(&self, base_dir: &Path) -> PathBuf {
        match &self.cwd {
            Some(c) if c.is_absolute() => c.clone(),
            Some(c) => base_dir.join(c),
            None => base_dir.to_path_buf(),
        }
    }

    /// The URL `wia up` waits for: `ready_url`, else the `url_base` of a web
    /// pane that has a `start_cmd`.
    pub fn effective_ready_url(&self) -> Option<String> {
        if let Some(u) = &self.ready_url {
            return Some(u.clone());
        }
        if self.kind == PaneKind::Web && self.start_cmd.is_some() {
            let base = self.url_base.as_deref()?;
            if base.starts_with("http://") || base.starts_with("https://") {
                return Some(base.to_string());
            }
        }
        None
    }

    pub fn display_label(&self) -> &str {
        if self.label.is_empty() {
            &self.id
        } else {
            &self.label
        }
    }

    /// Resolve what `navigate` should open on this pane.
    ///
    /// * A path (`/a`, `a?b`) is joined onto `url_base`.
    /// * A full URL starting with `primary_base` (the first pane's base) is
    ///   re-rooted onto this pane's `url_base`, so one URL drives every pane
    ///   (e.g. `localhost` on the desktop vs `10.0.2.2` in the Android emulator).
    /// * Anything else is used as-is.
    pub fn resolve_target(&self, url_or_path: &str, primary_base: Option<&str>) -> String {
        let input = url_or_path.trim();
        let base = self.url_base.as_deref().map(|b| b.trim_end_matches('/'));
        if !has_scheme(input) {
            return match base {
                Some(b) => {
                    let rest = input.trim_start_matches('/');
                    if rest.is_empty() {
                        format!("{b}/")
                    } else {
                        format!("{b}/{rest}")
                    }
                }
                None => input.to_string(),
            };
        }
        if let (Some(primary), Some(b)) = (primary_base.map(|p| p.trim_end_matches('/')), base) {
            if !primary.is_empty() {
                if let Some(rest) = input.strip_prefix(primary) {
                    if rest.is_empty() || rest.starts_with(['/', '?', '#']) {
                        return format!("{b}{rest}");
                    }
                }
            }
        }
        input.to_string()
    }
}

fn has_scheme(s: &str) -> bool {
    match s.find(':') {
        Some(i) if i > 0 => {
            let scheme = &s[..i];
            scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        }
        _ => false,
    }
}

impl Default for WiaConfig {
    fn default() -> Self {
        Self::default_three_panes()
    }
}

impl WiaConfig {
    fn base(panes: Vec<PaneConfig>) -> Self {
        Self {
            artifacts_dir: default_artifacts_dir(),
            log_buffer: DEFAULT_LOG_BUFFER,
            chrome: ChromeConfig::default(),
            diff: DiffDefaults::default(),
            panes,
        }
    }

    /// `web` (headless Chrome) + `ios` (booted simulator) + `android` (first adb device).
    pub fn default_three_panes() -> Self {
        let mut web = PaneConfig::new("web", PaneKind::Web);
        web.label = "Web".into();
        web.url_base = Some("http://localhost:3000".into());
        web.viewport =
            Some(Viewport { width: 1280, height: 800, device_scale_factor: 1.0, mobile: false, user_agent: None });
        let mut ios = PaneConfig::new("ios", PaneKind::IosSim);
        ios.label = "iOS Simulator".into();
        ios.url_base = Some("http://localhost:3000".into());
        let mut android = PaneConfig::new("android", PaneKind::AndroidEmu);
        android.label = "Android Emulator".into();
        // The emulator reaches the host's localhost through 10.0.2.2.
        android.url_base = Some("http://10.0.2.2:3000".into());
        Self::base(vec![web, ios, android])
    }

    /// Three render-free Chrome panes sharing one persistent browser:
    /// desktop, iPhone-sized and Pixel-sized viewports.
    pub fn fast_preset() -> Self {
        let mk = |id: &str, label: &str, vp: Viewport| {
            let mut p = PaneConfig::new(id, PaneKind::Web);
            p.label = label.into();
            p.url_base = Some("http://localhost:3000".into());
            p.viewport = Some(vp);
            p.no_render = true;
            p
        };
        let mut cfg = Self::base(vec![
            mk(
                "desktop",
                "Desktop Web",
                Viewport { width: 1440, height: 900, device_scale_factor: 1.0, mobile: false, user_agent: None },
            ),
            mk(
                "iphone",
                "iPhone viewport",
                Viewport {
                    width: 393,
                    height: 852,
                    device_scale_factor: 3.0,
                    mobile: true,
                    user_agent: Some(IPHONE_UA.into()),
                },
            ),
            mk(
                "pixel",
                "Pixel viewport",
                Viewport {
                    width: 412,
                    height: 915,
                    device_scale_factor: 2.625,
                    mobile: true,
                    user_agent: Some(PIXEL_UA.into()),
                },
            ),
        ]);
        cfg.chrome.persistent = true;
        cfg
    }

    pub fn preset(name: &str) -> Result<Self> {
        match name {
            "default" => Ok(Self::default_three_panes()),
            "fast" => Ok(Self::fast_preset()),
            other => bail!("unknown preset `{other}` (expected `default` or `fast`)"),
        }
    }

    pub fn parse(src: &str) -> Result<Self> {
        let mut cfg: WiaConfig = toml::from_str(src).context("invalid wia config")?;
        if cfg.panes.is_empty() {
            cfg.panes = Self::default_three_panes().panes;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let src = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&src).with_context(|| format!("in {}", path.display()))
    }

    /// `explicit` path if given, else `./wia.toml` if present, else the default three panes.
    pub fn load_or_default(explicit: Option<&Path>) -> Result<Self> {
        match explicit {
            Some(p) => Self::load(p),
            None => {
                let p = Path::new(DEFAULT_CONFIG_FILE);
                if p.exists() {
                    Self::load(p)
                } else {
                    Ok(Self::default())
                }
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for p in &self.panes {
            if p.id.trim().is_empty() {
                bail!("pane id must not be empty");
            }
            if !seen.insert(p.id.as_str()) {
                bail!("duplicate pane id `{}`", p.id);
            }
            if p.kind == PaneKind::FlutterVm && p.flutter_vm_uri.is_none() && p.start_cmd.is_none() {
                bail!("pane `{}` is flutter_vm but has neither flutter_vm_uri nor start_cmd", p.id);
            }
            if let Some(re) = &p.ready_regex {
                regex::Regex::new(re).with_context(|| format!("pane `{}`: invalid ready_regex", p.id))?;
            }
        }
        if self.log_buffer == 0 {
            bail!("log_buffer must be at least 1");
        }
        Ok(())
    }

    pub fn pane(&self, id: &str) -> Option<&PaneConfig> {
        self.panes.iter().find(|p| p.id == id)
    }

    /// Keep only the listed panes (in config order). Unknown ids are an error.
    pub fn retain_panes(&mut self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        for id in ids {
            if self.pane(id).is_none() {
                bail!(crate::error::WiaError::UnknownPane(id.clone()));
            }
        }
        self.panes.retain(|p| ids.contains(&p.id));
        Ok(())
    }

    /// The base used to re-root full URLs onto other panes.
    pub fn primary_base(&self) -> Option<&str> {
        self.panes.iter().find_map(|p| p.url_base.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_has_three_panes() {
        let cfg = WiaConfig::default();
        let ids: Vec<_> = cfg.panes.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["web", "ios", "android"]);
        assert_eq!(cfg.panes[0].kind, PaneKind::Web);
        assert_eq!(cfg.panes[1].kind, PaneKind::IosSim);
        assert_eq!(cfg.panes[2].kind, PaneKind::AndroidEmu);
        assert_eq!(cfg.log_buffer, 2000);
        assert_eq!(cfg.diff.tolerance, 12);
        assert!(!cfg.chrome.persistent);
        cfg.validate().unwrap();
    }

    #[test]
    fn fast_preset_is_three_render_free_web_panes() {
        let cfg = WiaConfig::preset("fast").unwrap();
        assert_eq!(cfg.panes.len(), 3);
        assert!(cfg.panes.iter().all(|p| p.kind == PaneKind::Web && p.no_render));
        assert!(cfg.chrome.persistent);
        let iphone = cfg.pane("iphone").unwrap().viewport.clone().unwrap();
        assert_eq!((iphone.width, iphone.height), (393, 852));
        assert!(iphone.mobile && iphone.user_agent.is_some());
        let pixel = cfg.pane("pixel").unwrap().viewport.clone().unwrap();
        assert_eq!((pixel.width, pixel.height), (412, 915));
        assert!(WiaConfig::preset("nope").is_err());
    }

    #[test]
    fn path_is_joined_onto_base() {
        let mut p = PaneConfig::new("w", PaneKind::Web);
        p.url_base = Some("http://localhost:3000/".into());
        assert_eq!(p.resolve_target("/login", None), "http://localhost:3000/login");
        assert_eq!(p.resolve_target("login?x=1", None), "http://localhost:3000/login?x=1");
        assert_eq!(p.resolve_target("/", None), "http://localhost:3000/");
        assert_eq!(p.resolve_target("", None), "http://localhost:3000/");
    }

    #[test]
    fn full_url_is_rerooted_from_primary_base() {
        let mut android = PaneConfig::new("a", PaneKind::AndroidEmu);
        android.url_base = Some("http://10.0.2.2:3000".into());
        let primary = Some("http://localhost:3000");
        assert_eq!(
            android.resolve_target("http://localhost:3000/items/7?q=1", primary),
            "http://10.0.2.2:3000/items/7?q=1"
        );
        assert_eq!(android.resolve_target("http://localhost:3000", primary), "http://10.0.2.2:3000");
        // A different port is a different origin: leave it alone.
        assert_eq!(android.resolve_target("http://localhost:30000/x", primary), "http://localhost:30000/x");
        assert_eq!(android.resolve_target("https://example.com/", primary), "https://example.com/");
        // Custom schemes (deep links) pass through.
        assert_eq!(android.resolve_target("myapp://open/1", primary), "myapp://open/1");
    }

    #[test]
    fn pane_without_base_uses_input() {
        let p = PaneConfig::new("w", PaneKind::Web);
        assert_eq!(p.resolve_target("/x", Some("http://a")), "/x");
        assert_eq!(p.resolve_target("about:blank", None), "about:blank");
    }

    #[test]
    fn parse_fills_defaults_and_rejects_bad_configs() {
        let cfg = WiaConfig::parse(
            r#"
artifacts_dir = "out"
[[panes]]
id = "w"
kind = "web"
no_render = true
viewport = { width = 390, height = 844, device_scale_factor = 3.0, mobile = true }
[[panes]]
id = "a"
kind = "android"
device_id = "emulator-5554"
"#,
        )
        .unwrap();
        assert_eq!(cfg.artifacts_dir, PathBuf::from("out"));
        assert_eq!(cfg.panes.len(), 2);
        assert_eq!(cfg.panes[1].kind, PaneKind::AndroidEmu);
        assert!(cfg.panes[0].no_render);

        let empty = WiaConfig::parse("log_buffer = 10").unwrap();
        assert_eq!(empty.panes.len(), 3);
        assert_eq!(empty.log_buffer, 10);

        let dup = "[[panes]]\nid='x'\nkind='web'\n[[panes]]\nid='x'\nkind='web'\n";
        assert!(WiaConfig::parse(dup).is_err());
        assert!(WiaConfig::parse("[[panes]]\nid='f'\nkind='flutter_vm'\n").is_err());
    }

    #[test]
    fn retain_panes_filters_and_checks() {
        let mut cfg = WiaConfig::default();
        cfg.retain_panes(&["android".into(), "web".into()]).unwrap();
        let ids: Vec<_> = cfg.panes.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["web", "android"]);
        assert!(cfg.retain_panes(&["zzz".into()]).is_err());
    }

    #[test]
    fn bundled_examples_parse() {
        let cfg = WiaConfig::parse(include_str!("../examples/wia.toml")).unwrap();
        assert_eq!(cfg, WiaConfig::default());
        let s = crate::model::Scenario::from_str_with_ext(include_str!("../examples/scenario.toml"), "toml").unwrap();
        assert_eq!(s.name, "login-screen");
        assert!(!s.steps.is_empty());
    }

    #[test]
    fn up_fields_are_optional_and_parsed() {
        let cfg = WiaConfig::parse(
            r#"
[[panes]]
id = "web"
kind = "web"
url_base = "http://localhost:3000"
start_cmd = "npm run dev"
cwd = "frontend"
[[panes]]
id = "android"
kind = "android_emu"
start_cmd = "flutter run -d {device_id}"
ready_regex = "Syncing files"
avd = "Pixel_9"
headless = false
[[panes]]
id = "vm"
kind = "flutter_vm"
start_cmd = "flutter run -d macos"
"#,
        )
        .unwrap();
        let web = cfg.pane("web").unwrap();
        assert_eq!(web.start_cmd.as_deref(), Some("npm run dev"));
        assert_eq!(web.resolve_cwd(Path::new("/proj")), PathBuf::from("/proj/frontend"));
        assert_eq!(web.effective_ready_url().as_deref(), Some("http://localhost:3000"));
        let android = cfg.pane("android").unwrap();
        assert_eq!((android.avd.as_deref(), android.headless), (Some("Pixel_9"), Some(false)));
        assert_eq!(android.effective_ready_url(), None);
        assert_eq!(android.resolve_cwd(Path::new("/proj")), PathBuf::from("/proj"));

        // Untouched configs keep every new field empty.
        let plain = WiaConfig::default();
        assert!(plain.panes.iter().all(|p| p.start_cmd.is_none() && p.cwd.is_none() && p.ready_url.is_none()));
        // Without start_cmd a web pane is never waited on.
        assert_eq!(plain.panes[0].effective_ready_url(), None);
        let mut abs = PaneConfig::new("x", PaneKind::Web);
        abs.cwd = Some(PathBuf::from("/elsewhere"));
        assert_eq!(abs.resolve_cwd(Path::new("/proj")), PathBuf::from("/elsewhere"));
        abs.start_cmd = Some("true".into());
        abs.url_base = Some("file:///x".into());
        assert_eq!(abs.effective_ready_url(), None, "only http(s) bases are polled");
        abs.ready_url = Some("http://127.0.0.1:1/health".into());
        assert_eq!(abs.effective_ready_url().as_deref(), Some("http://127.0.0.1:1/health"));

        assert!(WiaConfig::parse("[[panes]]\nid='w'\nkind='web'\nready_regex='('\n").is_err());
    }

    #[test]
    fn start_cmd_expansion() {
        assert_eq!(expand_start_cmd("npm run dev", None).unwrap(), "npm run dev");
        assert_eq!(
            expand_start_cmd("flutter run -d {device_id}", Some("emulator-5554")).unwrap(),
            "flutter run -d emulator-5554"
        );
        let udid = "0D5C6F2A-1B2C-4D3E-8F90-123456789ABC";
        assert_eq!(
            expand_start_cmd("flutter run -d {device_id} && echo {device_id}", Some(udid)).unwrap(),
            format!("flutter run -d {udid} && echo {udid}")
        );
        assert_eq!(expand_start_cmd("x -d {device_id}", Some("iPhone 16")).unwrap(), "x -d 'iPhone 16'");
        assert_eq!(expand_start_cmd("x {device_id}", Some("a'b")).unwrap(), r"x 'a'\''b'");
        assert!(expand_start_cmd("flutter run -d {device_id}", None).is_err());
        assert!(expand_start_cmd("flutter run -d {device_id}", Some(" ")).is_err());
    }

    #[test]
    fn scheme_detection() {
        assert!(has_scheme("http://x"));
        assert!(has_scheme("about:blank"));
        assert!(has_scheme("my-app+x://y"));
        assert!(!has_scheme("/a:b"));
        assert!(!has_scheme("a/b"));
        assert!(!has_scheme(":x"));
    }
}
