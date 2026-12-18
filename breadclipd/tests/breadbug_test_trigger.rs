//! The env gated test trigger must fire in the actual breadclipd binary.
//!
//! This spawns the compiled daemon with a private HOME and XDG dirs, a
//! bogus WAYLAND_DISPLAY that names no live socket, and a fake breadd
//! listener on the private runtime socket. The daemon only checks that
//! WAYLAND_DISPLAY is present before entering its keeper loop; its
//! wl-paste watchers fail against the bogus display and back off, which
//! never touches a live clipboard or compositor.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

#[test]
fn actual_daemon_panic_trigger_reports_a_redacted_marker() {
    let dir = tempfile::tempdir().expect("private gate directory");
    let runtime = dir.path().join("runtime");
    let socket_dir = runtime.join("bread");
    std::fs::create_dir_all(&socket_dir).unwrap();
    let listener = UnixListener::bind(socket_dir.join("breadd.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();

    let messages = Arc::new(Mutex::new(Vec::<Value>::new()));
    let running = Arc::new(AtomicBool::new(true));
    let server = {
        let messages = Arc::clone(&messages);
        let running = Arc::clone(&running);
        thread::spawn(move || {
            while running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut line = String::new();
                        let _ = BufReader::new(&stream).read_line(&mut line);
                        if !line.is_empty() {
                            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                                messages.lock().unwrap().push(value);
                            }
                            let _ = stream.write_all(b"{\"id\":\"0\",\"result\":null}\n");
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        })
    };

    let home = dir.path().join("home");
    let config = dir.path().join("config");
    let data = dir.path().join("data");
    let state = dir.path().join("state");
    let cache = dir.path().join("cache");
    for path in [&home, &config, &data, &state, &cache] {
        std::fs::create_dir_all(path).unwrap();
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_breadclipd"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", &data)
        .env("XDG_STATE_HOME", &state)
        .env("XDG_CACHE_HOME", &cache)
        .env("WAYLAND_DISPLAY", "wayland-bogus-test-trigger")
        .env("BREADCLIPD_TEST_PANIC_AFTER_TICKS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn breadclipd");

    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        match child.try_wait().expect("poll breadclipd") {
            Some(status) => break status,
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            None => {
                child.kill().expect("kill timed out breadclipd");
                panic!("breadclipd did not exit within the test deadline");
            }
        }
    };
    assert_eq!(status.code(), Some(101));

    // The panic hook flushes before the process dies, but give the fake
    // listener a brief grace period for the accept loop to record it.
    thread::sleep(Duration::from_millis(250));
    running.store(false, Ordering::Relaxed);
    server.join().unwrap();

    let messages = messages.lock().unwrap();
    let panic = messages
        .iter()
        .find(|m| m["method"] == "bug.marker")
        .expect("actual daemon panic marker delivered");
    let marker = &panic["params"]["marker"];
    assert_eq!(marker["kind"], "panic");
    assert_eq!(marker["message"], "(message omitted by the app)");
    assert_eq!(marker["app_version"], env!("CARGO_PKG_VERSION"));
    assert!(
        marker["build_id"].as_str().is_some_and(|s| !s.is_empty()),
        "daemon marker must carry a build id: {marker}"
    );
    let location = marker["location"].as_str().expect("panic location");
    assert!(location.contains("breadclipd/src/main.rs"), "{location}");
    let frames = marker["frames"].as_array().expect("panic frames");
    assert!(!frames.is_empty(), "panic marker must carry frames");
    for frame in frames {
        let keys: Vec<_> = frame.as_object().expect("frame object").keys().collect();
        assert!(
            keys.iter()
                .all(|k| ["module", "offset", "build_id"].contains(&k.as_str())),
            "unexpected frame keys: {keys:?}"
        );
    }
}
