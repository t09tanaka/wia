//! `Launcher` against real processes: a Python HTTP server as a web pane's
//! `start_cmd`, a fake `flutter run` that prints a VM Service URI, readiness by
//! URL / regex / VM service, and a shutdown that leaves no process behind.
#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use wia::config::{PaneConfig, WiaConfig};
use wia::launcher::{process_group_alive, LaunchOptions, Launcher};
use wia::logs::{LogFilter, LogManager};
use wia::model::{LogSource, PaneKind};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn have_python() -> bool {
    std::process::Command::new("python3").arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

fn opts(base: &Path, ready_timeout: Duration) -> LaunchOptions {
    LaunchOptions { base_dir: base.to_path_buf(), ready_timeout, boot: false, window: false, echo: false }
}

async fn port_closed(port: u16) -> bool {
    tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starts_waits_attaches_and_stops_everything() {
    if !have_python() {
        eprintln!("skipping launcher test: python3 not found");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("site")).unwrap();
    std::fs::write(dir.path().join("site/index.html"), "<h1>launched by wia</h1>").unwrap();
    let port = free_port();
    let vm_port = free_port();

    let mut web = PaneConfig::new("web", PaneKind::Web);
    web.url_base = Some(format!("http://127.0.0.1:{port}"));
    web.cwd = Some("site".into());
    // Readiness comes from polling url_base; the server needs a moment to bind.
    web.start_cmd = Some(format!("sleep 0.3; exec python3 -m http.server {port} --bind 127.0.0.1"));

    // A stand-in for `flutter run`: prints the VM service line, then keeps a
    // child (`sleep`, not exec'd) alive so the whole process group must be stopped.
    let mut app = PaneConfig::new("app", PaneKind::FlutterVm);
    app.start_cmd = Some(format!(
        "echo 'Launching lib/main.dart on Test Device in debug mode...'; \
         printf '\\033[1mA Dart VM Service on Test Device is available at: http://127.0.0.1:{vm_port}/fAkE=/\\033[0m\\n'; \
         sleep 600"
    ));

    let mut worker = PaneConfig::new("worker", PaneKind::Web);
    worker.start_cmd = Some("echo 'warming up'; sleep 0.2; echo 'worker listening'; sleep 600".into());
    worker.ready_regex = Some("listening$".into());

    let mut broken = PaneConfig::new("broken", PaneKind::Web);
    broken.start_cmd = Some("echo 'Error: missing script' >&2; exit 3".into());
    broken.ready_regex = Some("never".into());

    let mut cfg = WiaConfig { panes: vec![web, app, worker, broken], ..Default::default() };
    cfg.validate().unwrap();

    let logs = LogManager::new(500);
    let launcher = Launcher::new(logs.clone(), opts(dir.path(), Duration::from_secs(30)));
    let mut found = launcher.subscribe_vm_uris();
    let t = std::time::Instant::now();
    let outcomes = launcher.run(&mut cfg).await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(20), "a failing pane must not hold up the rest");

    let by_id = |id: &str| outcomes.iter().find(|o| o.pane_id == id).unwrap().clone();
    assert!(by_id("web").ready, "{outcomes:?}");
    assert!(by_id("app").ready, "ready once the VM service shows up: {outcomes:?}");
    assert!(by_id("worker").ready, "{outcomes:?}");
    let broken = by_id("broken");
    assert!(!broken.ready && broken.detail.as_deref().unwrap().contains("exited"), "{broken:?}");

    // The page the start_cmd serves (from its cwd).
    let body = reqwest::get(format!("http://127.0.0.1:{port}/")).await.unwrap().text().await.unwrap();
    assert!(body.contains("launched by wia"), "{body}");

    // The VM service URI was found (ANSI stripped) and announced.
    let want = format!("http://127.0.0.1:{vm_port}/fAkE=/");
    assert_eq!(launcher.vm_uris().get("app"), Some(&want));
    let ev = found.try_recv().unwrap();
    assert_eq!((ev.pane_id.as_str(), ev.uri.as_str()), ("app", want.as_str()));

    // Output lands in the log buffer, tagged by pane and source.
    let all = logs.query(&LogFilter::default(), chrono::Utc::now());
    assert!(all
        .iter()
        .any(|e| e.pane_id == "app" && e.source == LogSource::Flutter && e.message.contains("Launching")));
    assert!(all
        .iter()
        .any(|e| e.pane_id == "worker" && e.source == LogSource::Proc && e.message == "worker listening"));
    assert!(all.iter().any(|e| e.pane_id == "broken"
        && e.level == wia::model::LogLevel::Error
        && e.message.contains("missing script")));

    let groups = launcher.process_groups();
    assert_eq!(groups.len(), 4);
    let alive: Vec<u32> = groups.iter().copied().filter(|g| process_group_alive(*g)).collect();
    assert_eq!(alive.len(), 3, "web, app and worker still run; broken exited");

    let t = std::time::Instant::now();
    launcher.shutdown().await;
    assert!(t.elapsed() < Duration::from_secs(5), "SIGTERM is enough here");
    for g in &groups {
        assert!(!process_group_alive(*g), "process group {g} survived shutdown");
    }
    assert!(port_closed(port).await, "the HTTP server is gone");
    assert!(launcher.process_groups().is_empty());
    // Nothing new starts after shutdown.
    assert!(launcher.spawn_all(&cfg).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stubborn_processes_are_killed_and_drop_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let mut stubborn = PaneConfig::new("stubborn", PaneKind::Web);
    // Ignores SIGTERM: shutdown must fall back to SIGKILL.
    stubborn.start_cmd = Some("trap '' TERM; echo up; while :; do sleep 1; done".into());
    let mut slow = PaneConfig::new("slow", PaneKind::Web);
    slow.start_cmd = Some("sleep 600".into());
    slow.ready_url = Some(format!("http://127.0.0.1:{}/", free_port()));
    let mut cfg = WiaConfig { panes: vec![stubborn, slow], ..Default::default() };

    let launcher = Launcher::new(LogManager::new(100), opts(dir.path(), Duration::from_millis(600)));
    let outcomes = launcher.run(&mut cfg).await.unwrap();
    let slow = outcomes.iter().find(|o| o.pane_id == "slow").unwrap();
    assert!(!slow.ready && slow.detail.as_deref().unwrap().contains("not ready"), "timeout is a warning: {slow:?}");
    let groups = launcher.process_groups();
    launcher.shutdown().await;
    for g in &groups {
        assert!(!process_group_alive(*g), "process group {g} survived shutdown");
    }

    // Dropping a launcher without shutdown still stops its processes.
    let mut cfg = WiaConfig::default();
    let mut p = PaneConfig::new("dropped", PaneKind::Web);
    p.start_cmd = Some("sleep 600".into());
    cfg.panes = vec![p];
    let launcher = Launcher::new(LogManager::new(100), opts(dir.path(), Duration::from_secs(1)));
    launcher.run(&mut cfg).await.unwrap();
    let groups = launcher.process_groups();
    assert_eq!(groups.len(), 1);
    drop(launcher);
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while groups.iter().any(|g| process_group_alive(*g)) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!process_group_alive(groups[0]), "drop must stop the process group");
}

#[tokio::test]
async fn device_placeholder_without_device_is_reported_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = PaneConfig::new("android", PaneKind::Web);
    p.start_cmd = Some("flutter run -d {device_id}".into());
    let mut ok = PaneConfig::new("ok", PaneKind::Web);
    ok.start_cmd = Some("true".into());
    let mut cfg = WiaConfig { panes: vec![p, ok], ..Default::default() };
    let launcher = Launcher::new(LogManager::new(100), opts(dir.path(), Duration::from_secs(5)));
    let outcomes = launcher.run(&mut cfg).await.unwrap();
    let bad = outcomes.iter().find(|o| o.pane_id == "android").unwrap();
    assert!(!bad.ready && bad.detail.as_deref().unwrap().contains("{device_id}"), "{bad:?}");
    assert!(outcomes.iter().find(|o| o.pane_id == "ok").unwrap().ready);
    launcher.shutdown().await;
}
