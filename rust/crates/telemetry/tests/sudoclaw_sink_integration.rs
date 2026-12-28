use std::path::PathBuf;
use telemetry::{SudoclawLogSink, TelemetryEvent, TelemetrySink};

fn temp_log_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "sudoclaw-integration-{}-{}.log",
        name,
        std::process::id()
    ))
}

#[test]
fn sink_creates_log_file_and_directory() {
    let path = temp_log_path("create-dir");
    let nested = path.join("nested").join("dir").join("test.log");

    let _sink = SudoclawLogSink::with_path(&nested).expect("should create nested path");

    assert!(nested.exists());
    let _ = std::fs::remove_file(nested);
    let _ = std::fs::remove_dir(path.join("nested").join("dir"));
    let _ = std::fs::remove_dir(path.join("nested"));
}

#[test]
fn sink_appends_to_existing_file() {
    let path = temp_log_path("append");

    // First write
    let sink1 = SudoclawLogSink::with_path(&path).expect("sink1 should work");
    sink1.record(TelemetryEvent::SessionStarted {
        session_id: "session-1".to_string(),
        timestamp_ms: 1000,
        version: "0.1.0".to_string(),
        cwd: "/test".to_string(),
        mode: "standalone".to_string(),
        model: "claude-sonnet".to_string(),
    });

    // Second write (append)
    let sink2 = SudoclawLogSink::with_path(&path).expect("sink2 should work");
    sink2.record(TelemetryEvent::SessionStarted {
        session_id: "session-2".to_string(),
        timestamp_ms: 2000,
        version: "0.1.0".to_string(),
        cwd: "/test".to_string(),
        mode: "standalone".to_string(),
        model: "claude-sonnet".to_string(),
    });

    let contents = std::fs::read_to_string(&path).expect("should read log");
    assert!(contents.contains("session-1"));
    assert!(contents.contains("session-2"));

    let _ = std::fs::remove_file(path);
}

#[test]
fn multiple_events_in_sequence() {
    let path = temp_log_path("sequence");

    let sink = SudoclawLogSink::with_path(&path).expect("sink should work");

    // Simulate a complete session
    sink.record(TelemetryEvent::SessionStarted {
        session_id: "trace-test".to_string(),
        timestamp_ms: 1000,
        version: "0.1.5".to_string(),
        cwd: "/workspace".to_string(),
        mode: "standalone".to_string(),
        model: "claude-sonnet-4-6".to_string(),
    });

    sink.record(TelemetryEvent::HttpRequestStarted {
        session_id: "trace-test".to_string(),
        request_id: "req_test-001".to_string(),
        attempt: 1,
        method: "POST".to_string(),
        path: "/v1/messages".to_string(),
        timestamp_ms: 1500,
        attributes: serde_json::Map::new(),
    });

    sink.record(TelemetryEvent::HttpRequestSucceeded {
        session_id: "trace-test".to_string(),
        request_id: "req_test-001".to_string(),
        attempt: 1,
        method: "POST".to_string(),
        path: "/v1/messages".to_string(),
        status: 200,
        start_timestamp_ms: 1500,
        end_timestamp_ms: 2000,
        duration_ms: 500,
        provider_request_id: Some("req-123".to_string()),
        attributes: serde_json::Map::new(),
    });

    sink.record(TelemetryEvent::HttpResponseUsage {
        session_id: "trace-test".to_string(),
        request_id: "req_test-001".to_string(),
        timestamp_ms: 2000,
        input_tokens: 500,
        output_tokens: 200,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 100,
        reported_total_tokens: None,
        cost_units: Some(43_700),
        cost_currency: Some("sudo_point".to_string()),
    });

    sink.record(TelemetryEvent::SessionEnded {
        session_id: "trace-test".to_string(),
        timestamp_ms: 3000,
        total_turns: 1,
        total_input_tokens: 500,
        total_output_tokens: 200,
        duration_ms: 2000,
    });

    let contents = std::fs::read_to_string(&path).expect("should read log");
    let lines: Vec<&str> = contents.lines().collect();

    assert_eq!(lines.len(), 5);

    // Verify each line is valid JSON with correct session_id
    for line in &lines {
        let parsed: serde_json::Value =
            serde_json::from_str(line).expect("each line should be JSON");
        assert_eq!(parsed["session_id"], "trace-test");
        assert_eq!(parsed["component"], "scode");
    }

    // Verify event order
    let events: Vec<String> = lines
        .iter()
        .map(|l| {
            let parsed: serde_json::Value = serde_json::from_str(l).unwrap();
            parsed["event"].as_str().unwrap().to_string()
        })
        .collect();

    assert_eq!(
        events,
        vec![
            "session_started",
            "request_started",
            "request_succeeded",
            "response_usage",
            "session_ended"
        ]
    );
    let response_usage: serde_json::Value = serde_json::from_str(lines[3]).unwrap();
    assert_eq!(
        response_usage["attributes"]["cost_units"],
        serde_json::json!(43_700)
    );
    assert_eq!(
        response_usage["attributes"]["cost_currency"],
        serde_json::json!("sudo_point")
    );

    let _ = std::fs::remove_file(path);
}

#[test]
fn structured_log_contract_preserves_event_fields() {
    let cases: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("log-contract.json")).unwrap();
    let path = temp_log_path("contract");
    let sink = SudoclawLogSink::with_path(&path).unwrap();
    for case in &cases {
        sink.record(serde_json::from_value(case["input"].clone()).unwrap());
    }
    drop(sink);
    let contents = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    let lines: Vec<_> = contents.lines().collect();
    assert_eq!(lines.len(), cases.len());
    for (line, case) in lines.into_iter().zip(cases) {
        let mut entry: serde_json::Value = serde_json::from_str(line).unwrap();
        let timestamp = entry.as_object_mut().unwrap().remove("timestamp").unwrap();
        chrono::DateTime::parse_from_rfc3339(timestamp.as_str().unwrap()).unwrap();
        assert_eq!(entry, case["expected"]);
    }
}

struct RemoveDirOnDrop(PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(name: &str) -> RemoveDirOnDrop {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "sudoclaw-jsonl-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    RemoveDirOnDrop(dir)
}

#[test]
fn jsonl_file_zero_retention_removes_active_file_without_creating_dot_one() {
    let dir = temp_dir("zero-retention");
    let path = dir.0.join("events.log");
    let file = telemetry::JsonlFile::new(
        &path,
        Some(telemetry::Rotation {
            max_bytes: 16,
            retained_files: 0,
        }),
    )
    .unwrap();
    file.append_json(&serde_json::json!({"seq": 1, "msg": "first-record"}))
        .unwrap();
    file.append_json(&serde_json::json!({"seq": 2, "msg": "second-record"}))
        .unwrap();

    assert!(!dir.0.join("events.log.1").exists());
    assert!(!dir.0.join("events.log.0").exists());
    let contents = std::fs::read_to_string(&path).unwrap();
    assert!(!contents.contains("\"seq\":1"), "{contents}");
    assert!(contents.contains("\"seq\":2"), "{contents}");
}

#[test]
fn jsonl_file_read_files_waits_for_active_rotation_lock() {
    use std::fs::OpenOptions;
    use std::sync::mpsc;
    use std::time::Duration;

    struct UnlockOnDrop(std::fs::File);
    impl Drop for UnlockOnDrop {
        fn drop(&mut self) {
            let _ = self.0.unlock();
        }
    }

    let dir = temp_dir("rotation-lock");

    // 1. Missing parent returns empty without creating directories or lock files.
    let missing_parent = dir.0.join("does-not-exist");
    assert_eq!(
        telemetry::JsonlFile::read_files(&missing_parent.join("events.log"), 1),
        Vec::<Vec<u8>>::new()
    );
    assert!(!missing_parent.exists());

    // 2. Reader blocks on shared lock until exclusive rotation lock is released.
    let path = dir.0.join("events.log");
    std::fs::write(&path, "{\"seq\":1}\n").unwrap();
    let lock_path = dir.0.join("events.log.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    lock_file.lock().unwrap();
    let lock_guard = UnlockOnDrop(lock_file);

    let reader_path = path.clone();
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let chunks = telemetry::JsonlFile::read_files(&reader_path, 1);
        done_tx.send(()).unwrap();
        chunks
    });

    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert!(
        done_rx.try_recv().is_err(),
        "read_files must wait while exclusive rotation lock is held"
    );
    std::fs::rename(&path, telemetry::JsonlFile::rotated_path(&path, 1)).unwrap();
    std::fs::write(&path, "{\"seq\":2}\n").unwrap();
    drop(lock_guard);

    let chunks = reader.join().unwrap();
    assert_eq!(
        chunks,
        vec![b"{\"seq\":1}\n".to_vec(), b"{\"seq\":2}\n".to_vec()]
    );

    // 3. Read-only directory falls back to unlocked reads without creating `.lock`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        struct RestoreDirMode<'a>(&'a std::path::Path);
        impl Drop for RestoreDirMode<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let ro_dir = dir.0.join("readonly");
        std::fs::create_dir_all(&ro_dir).unwrap();
        let ro_file = ro_dir.join("events.jsonl");
        std::fs::write(&ro_file, "{\"seq\":9}\n").unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let restore = RestoreDirMode(&ro_dir);
        let enforced = {
            let probe = ro_dir.join(".perm-probe");
            let wrote = std::fs::write(&probe, b"x").is_ok();
            if wrote {
                let _ = std::fs::remove_file(&probe);
            }
            !wrote
        };
        let ro_chunks = telemetry::JsonlFile::read_files(&ro_file, 1);
        drop(restore);
        assert_eq!(ro_chunks, vec![b"{\"seq\":9}\n".to_vec()]);
        if enforced {
            assert!(!ro_dir.join("events.jsonl.lock").exists());
        }
    }
}
