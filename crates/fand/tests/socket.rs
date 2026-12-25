//! End-to-end test of the daemon socket protocol against simulated hardware.

use fan_core::protocol::{Request, Response};
use fan_core::sim::SimHardware;
use fan_core::{Config, Engine, Mode, Profile};
use fand::{client, server};
use std::path::PathBuf;

fn start(allowed_uids: Vec<u32>) -> (PathBuf, std::sync::Arc<server::Shared<SimHardware>>) {
    let dir = std::env::temp_dir().join(format!("fand-test-{}-{}", std::process::id(), rand_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("s.sock");
    let cfg = Config { allowed_uids, ..Config::default() };
    let engine = Engine::new(SimHardware::new(), cfg).unwrap();
    let shared = server::Shared::new(engine, Some(dir.join("config.toml")));
    server::spawn(shared.clone(), &socket).unwrap();
    (socket, shared)
}

fn rand_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

fn my_uid() -> u32 {
    unsafe { libc::getuid() }
}

#[test]
fn ping_and_status() {
    let (sock, shared) = start(vec![]);
    shared.engine().tick(0.0);
    assert!(matches!(client::request(&sock, &Request::Ping).unwrap(), Response::Pong { protocol: 1, .. }));
    let Response::Status { status } = client::request(&sock, &Request::Status).unwrap() else { panic!() };
    assert_eq!(status.fans.len(), 2);
    assert_eq!(status.ticks, 1);
}

#[test]
fn mutations_require_permission() {
    if my_uid() == 0 {
        return; // root is always allowed; nothing to test
    }
    let (sock, _) = start(vec![]);
    let r = client::request(&sock, &Request::SetMode { mode: Mode::Max }).unwrap();
    assert!(matches!(r, Response::Error { ref message } if message.contains("permission denied")), "{r:?}");
}

#[test]
fn allowed_user_can_change_mode_and_profile_and_it_persists() {
    let (sock, shared) = start(vec![my_uid()]);
    let r = client::request(&sock, &Request::SetMode { mode: Mode::Fixed { rpm: 3000.0 } }).unwrap();
    assert!(matches!(r, Response::Config { .. }), "{r:?}");
    client::request(&sock, &Request::SetProfile { profile: Profile::Quiet }).unwrap();
    let cfg = shared.engine().config().clone();
    assert_eq!(cfg.mode, Mode::Fixed { rpm: 3000.0 });
    assert_eq!(cfg.profile, Profile::Quiet);
    let path = sock.parent().unwrap().join("config.toml");
    let saved = Config::from_toml(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(saved, cfg);
}

#[test]
fn non_root_cannot_grant_itself_more_users() {
    if my_uid() == 0 {
        return;
    }
    let (sock, shared) = start(vec![my_uid()]);
    let config = Config { allowed_uids: vec![my_uid(), 4242], ..Config::default() };
    client::request(&sock, &Request::SetConfig { config: Box::new(config) }).unwrap();
    assert_eq!(shared.engine().config().allowed_uids, vec![my_uid()]);
}

#[test]
fn invalid_config_is_rejected() {
    let (sock, _) = start(vec![my_uid()]);
    let config = Config { poll_interval_ms: 1, ..Config::default() };
    let r = client::request(&sock, &Request::SetConfig { config: Box::new(config) }).unwrap();
    assert!(matches!(r, Response::Error { .. }));
}

#[test]
fn garbage_gets_an_error_not_a_crash() {
    use std::io::{BufRead, BufReader, Write};
    let (sock, _) = start(vec![]);
    let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    writeln!(s, "{{not json").unwrap();
    let mut line = String::new();
    BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
    assert!(line.contains("\"type\":\"error\""), "{line}");
    // Connection is still usable.
    assert!(matches!(client::request(&sock, &Request::Ping).unwrap(), Response::Pong { .. }));
}

#[test]
fn oversized_request_returns_error_without_crashing() {
    use std::io::{BufRead, BufReader, Write};
    let (sock, _) = start(vec![]);
    let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    let big = "a".repeat(70 * 1024);
    let _ = writeln!(s, "{big}");
    let mut line = String::new();
    BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
    assert!(line.contains("request too large"), "{line}");
    assert!(matches!(client::request(&sock, &Request::Ping).unwrap(), Response::Pong { .. }));
}

#[test]
fn concurrent_save_config_never_fails_or_corrupts() {
    use std::sync::{Arc, Barrier};
    let dir = std::env::temp_dir().join(format!("fand-save-test-{}-{}", std::process::id(), rand_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");

    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for i in 0..threads {
        let path = path.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let cfg = Config { mode: Mode::Fixed { rpm: 2500.0 + i as f64 * 100.0 }, ..Config::default() };
            barrier.wait();
            for _ in 0..30 {
                server::save_config(&path, &cfg).expect("concurrent save_config must succeed");
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let content = std::fs::read_to_string(&path).unwrap();
    Config::from_toml(&content).expect("persisted config must remain valid TOML");
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
}

#[test]
fn concurrent_mutations_persist_latest_config() {
    use std::sync::{Arc, Barrier};
    let (sock, shared) = start(vec![my_uid()]);
    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for i in 0..threads {
        let sock = sock.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for j in 0..10 {
                let rpm = 2500.0 + ((i * 10 + j) as f64) * 20.0;
                let resp = client::request(&sock, &Request::SetMode { mode: Mode::Fixed { rpm } }).unwrap();
                assert!(matches!(resp, Response::Config { .. }), "{resp:?}");
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let path = sock.parent().unwrap().join("config.toml");
    let saved = Config::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let live = shared.engine().config().clone();
    assert_eq!(saved, live, "on-disk config diverged from live daemon config");
}

#[test]
fn concurrent_connections_are_capped() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    let (sock, _) = start(vec![]);
    let mut held = Vec::with_capacity(server::MAX_CONNECTIONS);
    for _ in 0..server::MAX_CONNECTIONS {
        let mut s = UnixStream::connect(&sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        writeln!(s, r#"{{"cmd":"ping"}}"#).unwrap();
        let mut line = String::new();
        BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
        assert!(line.contains("\"type\":\"pong\""), "{line}");
        held.push(s);
    }

    // With every slot occupied, an additional connection must be rejected promptly.
    let extra = client::request(&sock, &Request::Ping);
    assert!(extra.is_err(), "expected connection beyond cap to be rejected, got {extra:?}");

    // Freeing one slot allows new requests to succeed again.
    drop(held.pop());
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if matches!(client::request(&sock, &Request::Ping), Ok(Response::Pong { .. })) {
            break;
        }
        assert!(Instant::now() < deadline, "server did not recover after freeing a connection slot");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn spawn_replaces_dangling_symlink() {
    let dir = std::env::temp_dir().join(format!("fand-symlink-test-{}-{}", std::process::id(), rand_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("missing-target");
    let socket = dir.join("s.sock");
    std::os::unix::fs::symlink(&target, &socket).unwrap();
    let engine = Engine::new(SimHardware::new(), Config::default()).unwrap();
    let shared = server::Shared::new(engine, None);
    server::spawn(shared, &socket).expect("spawn should replace a dangling symlink");
    assert!(
        !std::fs::symlink_metadata(&socket).unwrap().file_type().is_symlink(),
        "symlink was followed, not replaced"
    );
    assert!(!target.exists(), "socket must not be created at symlink target");
    assert!(matches!(client::request(&socket, &Request::Ping).unwrap(), Response::Pong { .. }));
}
