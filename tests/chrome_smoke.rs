//! End-to-end check against a real Chrome / Chromium and a local HTTP server.
//! Skipped (with a note) when no browser is installed.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use wia::config::{ChromeConfig, PaneConfig, WiaConfig};
use wia::diff::{decode_png, DiffOptions, StructureOptions};
use wia::drivers::web::{resolve_chrome_bin, ChromeHost, WebDriver};
use wia::drivers::TargetDriver;
use wia::logs::{LogFilter, LogManager};
use wia::model::{Action, LogLevel, LogSource, PaneKind, PaneStatus, Scenario, Viewport};
use wia::Orchestrator;

const SLOW_IMAGE_MS: u64 = 1500;

const PAGE: &str = r#"<!doctype html><html><head><title>wia smoke</title>
<style>@keyframes spin{from{transform:rotate(0)}to{transform:rotate(360deg)}}
.spin{animation:spin 1s linear infinite;width:20px;height:20px;background:#08f}</style></head>
<body>
<h1>Welcome to wia</h1>
<p>Plain paragraph text</p>
<button id="go" onclick="document.getElementById('out').textContent='clicked'; console.log('clicked button')">Sign in</button>
<input id="name" placeholder="Your name">
<div id="out">idle</div>
<div class="spin" id="spinner"></div>
<img id="pic" src="/pic.png" alt="red square" width="10" height="10">
<img id="slow" src="/slow.png" alt="slow image" width="10" height="10">
<div style="height:2000px">tall</div>
<script>console.error('boom from page'); fetch('/missing').catch(() => {});</script>
</body></html>"#;

fn red_png() -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(10, 10, image::Rgba([255, 0, 0, 255]));
    wia::diff::encode_png(&img).unwrap()
}

/// Minimal HTTP/1.1 server: `/`, `/pic.png`, `/slow.png` (delayed), everything else 404.
async fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let png = Arc::new(red_png());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let png = png.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut n = 0;
                while n < buf.len() {
                    match sock.read(&mut buf[n..]).await {
                        Ok(0) | Err(_) => return,
                        Ok(k) => n += k,
                    }
                    if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, ctype, body): (&str, &str, Vec<u8>) = match path.as_str() {
                    "/" => ("200 OK", "text/html; charset=utf-8", PAGE.as_bytes().to_vec()),
                    "/pic.png" => ("200 OK", "image/png", png.to_vec()),
                    "/slow.png" => {
                        tokio::time::sleep(Duration::from_millis(SLOW_IMAGE_MS)).await;
                        ("200 OK", "image/png", png.to_vec())
                    }
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    base
}

fn web_pane(id: &str, base: &str, no_render: bool, dsf: f64) -> PaneConfig {
    let mut p = PaneConfig::new(id, PaneKind::Web);
    p.url_base = Some(base.to_string());
    p.no_render = no_render;
    p.viewport = Some(Viewport { width: 400, height: 300, device_scale_factor: dsf, mobile: false, user_agent: None });
    p
}

async fn wait_gone(profile: &Path) {
    let pattern = profile.display().to_string();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let alive = std::process::Command::new("pgrep")
            .args(["-f", &pattern])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !alive {
            break;
        }
        assert!(Instant::now() < deadline, "browser processes for {pattern} still running");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!profile.exists(), "temporary profile {} was not removed", profile.display());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chrome_end_to_end() {
    if let Err(e) = resolve_chrome_bin(None) {
        eprintln!("skipping chrome smoke test: {e}");
        return;
    }
    let base = serve().await;
    let url = format!("{base}/");

    // --- Driver level: no_render really blocks images and animations, and is faster.
    let t = Instant::now();
    let host = ChromeHost::start(&ChromeConfig::default()).await.unwrap();
    eprintln!("[smoke] browser start: {} ms", t.elapsed().as_millis());
    let profile = host.temp_profile().unwrap().to_path_buf();
    let logs = LogManager::new(500);
    let plain = WebDriver::start(web_pane("plain", &base, false, 2.0), host.clone(), logs.clone()).await.unwrap();
    let fast = WebDriver::start(web_pane("fast", &base, true, 1.0), host.clone(), logs.clone()).await.unwrap();

    let t = Instant::now();
    plain.navigate(&url).await.unwrap();
    let plain_ms = t.elapsed().as_millis();
    let t = Instant::now();
    fast.navigate(&url).await.unwrap();
    let fast_ms = t.elapsed().as_millis();
    eprintln!("[smoke] navigate with a {SLOW_IMAGE_MS} ms image: render {plain_ms} ms, no_render {fast_ms} ms");
    assert!(plain_ms >= u128::from(SLOW_IMAGE_MS), "plain load should wait for the slow image");
    assert!(fast_ms + 800 < plain_ms, "no_render should skip the slow image ({fast_ms} vs {plain_ms} ms)");

    let natural = "document.getElementById('pic').naturalWidth";
    assert_eq!(plain.eval(natural).await.unwrap(), 10);
    assert_eq!(fast.eval(natural).await.unwrap(), 0, "image must be blocked in no_render mode");
    let anim = "getComputedStyle(document.getElementById('spinner')).animationName";
    assert_eq!(plain.eval(anim).await.unwrap(), "spin");
    assert_eq!(fast.eval(anim).await.unwrap(), "none", "animations must be disabled in no_render mode");

    // Screenshot size follows viewport x device scale factor.
    let shot = decode_png(&plain.screenshot().await.unwrap()).unwrap();
    assert_eq!(shot.dimensions(), (800, 600));
    let shot = decode_png(&fast.screenshot().await.unwrap()).unwrap();
    assert_eq!(shot.dimensions(), (400, 300));

    // UI tree, tap by text, tap by selector, typing.
    let t = Instant::now();
    let tree = fast.ui_tree().await.unwrap();
    eprintln!("[smoke] ui_tree: {} nodes in {} ms", tree.count(), t.elapsed().as_millis());
    assert_eq!(tree.find("Welcome to wia").unwrap().role, "heading");
    assert_eq!(tree.find("Sign in").unwrap().role, "button");
    assert_eq!(tree.find("red square").unwrap().role, "img");
    // Both panes share one browser; input to either must not stall.
    for (name, pane) in [("plain", &plain), ("fast", &fast)] {
        let t = Instant::now();
        pane.tap_ratio(1.0, 1.0).await.unwrap();
        let ms = t.elapsed().as_millis();
        eprintln!("[smoke] tap on {name}: {ms} ms");
        assert!(ms < 1000, "tap on {name} took {ms} ms");
    }
    fast.tap_target("Sign in").await.unwrap();
    assert!(fast.ui_tree().await.unwrap().find("clicked").is_some(), "tap by text should click the button");
    fast.tap_target("#name").await.unwrap();
    fast.type_text("hello wia").await.unwrap();
    assert_eq!(fast.eval("document.getElementById('name').value").await.unwrap(), "hello wia");
    assert!(fast.tap_target("no such thing anywhere").await.is_err());
    fast.act(&Action::Scroll { dx: 0.0, dy: 500.0 }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(fast.eval("scrollY").await.unwrap().as_f64().unwrap() > 0.0, "wheel scroll should move the page");
    plain.tap_ratio(1.0, 1.0).await.unwrap();
    assert_eq!(fast.current_url().await.unwrap().as_deref(), Some(url.as_str()));

    // Logs: console error, console log, 404 and the blocked image.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let all = logs.query(&LogFilter::default(), chrono::Utc::now());
    let has = |pane: &str, level: LogLevel, source: LogSource, needle: &str| {
        all.iter().any(|e| e.pane_id == pane && e.level == level && e.source == source && e.message.contains(needle))
    };
    for pane in ["plain", "fast"] {
        assert!(has(pane, LogLevel::Error, LogSource::Console, "boom from page"), "{pane}: console.error missing");
        assert!(has(pane, LogLevel::Warn, LogSource::Network, "404"), "{pane}: 404 missing");
    }
    assert!(has("fast", LogLevel::Info, LogSource::Console, "clicked button"));
    assert!(has("fast", LogLevel::Debug, LogSource::Network, "pic.png"), "blocked image should be logged at debug");
    assert!(!has("plain", LogLevel::Debug, LogSource::Network, "blocked"));

    plain.shutdown().await;
    fast.shutdown().await;
    host.shutdown().await;
    drop(host);
    wait_gone(&profile).await;

    // --- Orchestrator level: parallel panes, diffs, inspect, scenario, baseline.
    let artifacts = tempfile::tempdir().unwrap();
    let cfg = WiaConfig {
        artifacts_dir: artifacts.path().to_path_buf(),
        panes: vec![web_pane("left", &base, true, 1.0), web_pane("right", &base, true, 1.0)],
        ..WiaConfig::default()
    };
    let orch = Orchestrator::start(cfg).await.unwrap();
    let profile = orch.chrome().unwrap().temp_profile().unwrap().to_path_buf();
    let out = orch.navigate_all("/", &[]).await.unwrap();
    assert!(out.iter().all(|o| o.ok), "{out:?}");
    assert_eq!(out[0].detail.as_deref(), Some(url.as_str()));

    let t = Instant::now();
    let d = orch.diff_structure("left", "right", &StructureOptions::default()).await.unwrap();
    eprintln!("[smoke] diff_structure: {} ms", t.elapsed().as_millis());
    assert_eq!(d.similarity_ratio, 1.0);
    let t = Instant::now();
    let px = orch.diff_panes("left", "right", &DiffOptions::default()).await.unwrap();
    eprintln!(
        "[smoke] diff_panes (2 screenshots + diff): {} ms, {:.3}% differ",
        t.elapsed().as_millis(),
        px.pixel.diff_pct
    );
    assert!(px.pixel.diff_pct < 1.0);
    assert!(px.highlight_png.exists());

    orch.act_all(&Action::TapTarget { selector_or_text: "Sign in".into() }, &["left".into()]).await.unwrap();
    let d = orch.diff_structure("left", "right", &StructureOptions::default()).await.unwrap();
    assert_eq!(d.only_in_left, ["clicked"]);
    assert_eq!(d.only_in_right, ["idle"]);

    let t = Instant::now();
    let snaps = orch.inspect_fast(&[], 40).await.unwrap();
    eprintln!("[smoke] inspect_fast (2 panes): {} ms", t.elapsed().as_millis());
    assert!(snaps.iter().all(|s| s.status == PaneStatus::Ready));
    assert!(snaps[0].ui_summary_lines.iter().any(|l| l.trim() == "heading: Welcome to wia"));
    assert!(snaps[0].recent_errors.iter().any(|e| e.contains("boom from page")));
    assert_eq!(snaps[0].current_url.as_deref(), Some(url.as_str()));

    let (dir, saved) = orch.save_baseline("home", &[]).await.unwrap();
    assert!(saved.iter().all(|o| o.ok) && dir.join("left.png").exists() && dir.join("left.tree.json").exists());
    let cmp = orch.compare_baseline("home", &[], &DiffOptions::default()).await.unwrap();
    assert!(cmp.iter().all(|c| c.error.is_none() && c.structure.as_ref().unwrap().similarity_ratio == 1.0));

    let scenario: Scenario = toml::from_str(
        r#"
name = "smoke"
[[steps]]
step = "act"
action = { type = "navigate", url_or_path = "/" }
[[steps]]
step = "expect_text"
text = "Welcome to wia"
[[steps]]
step = "act"
action = { type = "tap_target", selector_or_text = "Sign in" }
[[steps]]
step = "diff_structure"
left = "left"
right = "right"
min_similarity = 0.9
[[steps]]
step = "capture"
name = "after-tap"
[[steps]]
step = "expect_text"
text = "this text is absent"
"#,
    )
    .unwrap();
    let report = orch.run_scenario(&scenario).await.unwrap();
    let oks: Vec<bool> = report.steps.iter().map(|s| s.ok).collect();
    assert_eq!(oks, [true, true, true, true, true, false], "{report:#?}");
    assert!(!report.passed);
    assert!(report.log_counts["left"].error >= 1);
    assert!(Path::new(&report.artifacts_dir).join("scenario-smoke.json").exists());
    orch.shutdown().await;
    wait_gone(&profile).await;

    // --- CLI: inspect and capture through the real binary.
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("wia.toml"),
        format!(
            "[[panes]]\nid = \"w\"\nkind = \"web\"\nno_render = true\nurl_base = \"{base}\"\nviewport = {{ width = 320, height = 240 }}\n"
        ),
    )
    .unwrap();
    let t = Instant::now();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_wia"))
        .args(["inspect", "--url", "/", "--json"])
        .current_dir(work.path())
        .output()
        .await
        .unwrap();
    eprintln!("[smoke] `wia inspect --url / --json` (cold browser): {} ms", t.elapsed().as_millis());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v[0]["status"], "ready");
    assert!(v[0]["ui_summary_lines"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l.as_str().map(str::trim) == Some("button: Sign in")));

    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_wia"))
        .args(["capture", "--url", "/", "--name", "cli", "--json"])
        .current_dir(work.path())
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let path = work.path().join(v[0]["path"].as_str().unwrap());
    assert_eq!(decode_png(&std::fs::read(path).unwrap()).unwrap().dimensions(), (320, 240));

    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_wia")).arg("mcp").output().await.unwrap();
    assert_eq!(out.status.code(), Some(2));
}
