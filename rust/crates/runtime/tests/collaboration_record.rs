//! The durable record of a run: interrupted writes, restarts and read positions.
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use runtime::background_tasks::BackgroundTasks;
use runtime::collaboration::{
    init_rate_limits, Binding, Handoff, Mode, NewMember, RateLimitConfig,
};
use runtime::experiments::init_workspace_flags;
use runtime::fs_backend::{
    FsBackend, FsDirEntry, FsLock, FsMetadata, RecordLog, RecordLogMode, StdFsBackend,
};
use runtime::session_control::SessionStore;
use runtime::session_tasks::TaskTurn;
use runtime::{
    ApiClient, ApiRequest, AssistantEvent, AssistantEventStream, ContentBlock, ConversationMessage,
    ConversationRuntime, HookAbortSignal, PermissionMode, PermissionPolicy, RuntimeError, Session,
    SystemPrompt, TextCompletion, TextCompletionOptions, TokenUsage, ToolDispatchContext,
    ToolError, ToolExecutor,
};
use serde_json::{json, Value};

#[path = "common/config_home.rs"]
mod config_home;

/// Where the next write stops, as if the process ended there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    /// The record file exists, without an event.
    AfterCreate,
    /// The event is in the record, and no snapshot refers to it.
    AfterAppend,
    BeforeSnapshot,
    /// A tool result does not reach the transcript.
    BeforeResult,
}

/// Host files whose writes stop once where the test says.
#[derive(Clone, Default)]
struct Interrupted(Arc<Mutex<Option<Stop>>>, Arc<RecordReads>);

/// What happens while somebody reads the record.
#[derive(Default)]
struct RecordReads {
    /// Hold the next read until a tool result is being saved, and that save
    /// until the tool has returned.
    held: AtomicBool,
    reading: AtomicBool,
    saving: AtomicBool,
    returned: AtomicBool,
    /// The log behaves as a replicated stream. A read returns one event, and
    /// nothing past the end. Only after `lag` reads it shows the last append,
    /// which starts at `last`.
    replicated: AtomicBool,
    lag: AtomicUsize,
    last: AtomicU64,
    /// The `lag` after each append.
    append_lag: AtomicUsize,
    /// How often opening an existing log does not find it yet.
    hidden: AtomicUsize,
    /// How long each read takes, and how many there were.
    millis: AtomicU64,
    count: AtomicUsize,
    /// How many bytes the reads of a local log returned.
    bytes: AtomicUsize,
    /// Whether the session lock was free during each read, if a test asks.
    unlocked: Mutex<Option<Vec<bool>>>,
    /// Happens once, during the next read.
    during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

fn wait_for(flag: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !flag.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "nothing happened");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn counts_down(left: &AtomicUsize) -> bool {
    left.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
        left.checked_sub(1)
    })
    .is_ok()
}

struct InterruptedLog {
    fs: Interrupted,
    /// The session lock, if this is the record of a run.
    record: Option<PathBuf>,
    log: Arc<dyn RecordLog>,
}

impl Interrupted {
    fn arm(&self, stop: Stop) {
        *self.0.lock().unwrap() = Some(stop);
    }

    fn stops(&self, here: Stop) -> io::Result<()> {
        let mut armed = self.0.lock().unwrap();
        if *armed == Some(here) {
            *armed = None;
            return Err(io::Error::other(format!("interrupted {here:?}")));
        }
        Ok(())
    }

    fn append_transcript(&self, data: &[u8]) -> io::Result<()> {
        if String::from_utf8_lossy(data).contains("\"tool_result\"") {
            if self.1.held.load(Ordering::SeqCst) {
                self.1.saving.store(true, Ordering::SeqCst);
                wait_for(&self.1.returned);
            }
            self.stops(Stop::BeforeResult)?;
        }
        Ok(())
    }
}

impl RecordLog for InterruptedLog {
    fn append(&self, record: &[u8]) -> io::Result<u64> {
        if self.record.is_none() {
            self.fs.append_transcript(record)?;
        }
        let end = self.log.append(record)?;
        if self.record.is_some() {
            self.fs.stops(Stop::AfterAppend)?;
            let reads = &self.fs.1;
            let lag = reads.append_lag.load(Ordering::SeqCst);
            reads.lag.store(lag, Ordering::SeqCst);
            reads
                .last
                .store(end - record.len() as u64, Ordering::SeqCst);
        }
        Ok(end)
    }
    fn read(&self, cursor: u64) -> io::Result<(Vec<u8>, u64)> {
        if let Some(lock) = &self.record {
            let reads = &self.fs.1;
            let during = reads.during.lock().unwrap().take();
            if let Some(during) = during {
                during();
            }
            if let Some(unlocked) = reads.unlocked.lock().unwrap().as_mut() {
                // A new child process can hold a released lock for a moment.
                let deadline = Instant::now() + Duration::from_secs(2);
                let free = || StdFsBackend.try_lock(lock.to_str().unwrap(), 1000);
                while free()?.is_none() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                unlocked.push(Instant::now() < deadline);
            }
            if reads.held.load(Ordering::SeqCst) {
                reads.reading.store(true, Ordering::SeqCst);
                wait_for(&reads.saving);
            }
            if reads.replicated.load(Ordering::SeqCst) {
                reads.count.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(reads.millis.load(Ordering::SeqCst)));
                let empty = Ok((Vec::new(), cursor));
                if cursor >= reads.last.load(Ordering::SeqCst) && counts_down(&reads.lag) {
                    return empty;
                }
                return match self.log.read(cursor) {
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => empty,
                    Ok((mut lines, _)) => {
                        let line = lines.iter().position(|byte| *byte == b'\n');
                        lines.truncate(line.map_or(0, |end| end + 1));
                        let next = cursor + lines.len() as u64;
                        Ok((lines, next))
                    }
                    read => read,
                };
            }
        }
        let read = self.log.read(cursor)?;
        self.fs.1.bytes.fetch_add(read.0.len(), Ordering::SeqCst);
        Ok(read)
    }
}

impl FsBackend for Interrupted {
    fn record_log(&self, path: &str, mode: RecordLogMode) -> io::Result<Arc<dyn RecordLog>> {
        let run = path.contains(".runs") && mode == RecordLogMode::Existing;
        if run && counts_down(&self.1.hidden) {
            return Err(io::ErrorKind::NotFound.into());
        }
        let log = StdFsBackend.record_log(path, mode)?;
        let directory = Path::new(path).parent().unwrap();
        let record = path
            .contains(".runs")
            .then(|| directory.with_extension("writer.lock"));
        if record.is_some() && mode == RecordLogMode::CreateNew {
            self.stops(Stop::AfterCreate)?;
        }
        Ok(Arc::new(InterruptedLog {
            fs: self.clone(),
            record,
            log,
        }))
    }
    fn write_atomic(&self, path: &str, data: &[u8]) -> io::Result<()> {
        if path.ends_with(".tasks.json") {
            self.stops(Stop::BeforeSnapshot)?;
        }
        StdFsBackend.write_atomic(path, data)
    }
    fn append(&self, path: &str, data: &[u8]) -> io::Result<()> {
        self.append_transcript(data)?;
        StdFsBackend.append(path, data)
    }
    fn host_workspace_root(&self) -> Option<PathBuf> {
        StdFsBackend.host_workspace_root()
    }
    fn working_root(&self) -> io::Result<String> {
        StdFsBackend.working_root()
    }
    fn join_path(&self, dir: &str, name: &str) -> String {
        StdFsBackend.join_path(dir, name)
    }
    fn fenced_locks(&self) -> bool {
        StdFsBackend.fenced_locks()
    }
    fn try_lock(&self, path: &str, ttl_ms: u64) -> io::Result<Option<Arc<dyn FsLock>>> {
        StdFsBackend.try_lock(path, ttl_ms)
    }
    fn recover_append_log(&self, path: &str) -> io::Result<()> {
        StdFsBackend.recover_append_log(path)
    }
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        StdFsBackend.read(path)
    }
    fn read_snapshot(&self, path: &str) -> io::Result<Vec<u8>> {
        StdFsBackend.read_snapshot(path)
    }
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        StdFsBackend.write(path, data)
    }
    fn delete(&self, path: &str) -> io::Result<()> {
        StdFsBackend.delete(path)
    }
    fn stat(&self, path: &str) -> io::Result<FsMetadata> {
        StdFsBackend.stat(path)
    }
    fn readdir(&self, path: &str) -> io::Result<Vec<FsDirEntry>> {
        StdFsBackend.readdir(path)
    }
    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        StdFsBackend.create_dir_all(path)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        StdFsBackend.rename(from, to)
    }
    fn canonicalize(&self, path: &str) -> io::Result<String> {
        StdFsBackend.canonicalize(path)
    }
    fn symlink_metadata(&self, path: &str) -> io::Result<FsMetadata> {
        StdFsBackend.symlink_metadata(path)
    }
    fn tail_read(&self, path: &str, cursor: u64, block: u64) -> io::Result<(Vec<u8>, u64, bool)> {
        StdFsBackend.tail_read(path, cursor, block)
    }
}

fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    config_home::use_own_config_home();
    init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
    init_rate_limits(
        dir.path(),
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 10_000,
            run_posts_per_window: 10_000,
            broadcast_recipients_per_window: 10_000,
            wakes_per_window: 10_000,
        },
    );
    let path = dir.path().join("session.jsonl");
    let session = Session::new().with_workspace_root(dir.path().to_path_buf());
    session.save_to_path(&path).unwrap();
    (dir, path)
}

/// Open the session as a new process does.
fn load(path: &Path, fs: &Interrupted) -> Session {
    let session = Session::load_from_path(path)
        .unwrap()
        .with_persistence_path(path)
        .with_workspace_root(path.parent().unwrap().to_path_buf())
        .with_fs_backend(Arc::new(fs.clone()));
    // A child process that another test starts holds the lock files of this
    // process until it runs its program, also those just closed.
    let deadline = Instant::now() + Duration::from_secs(20);
    while let Err(error) = session.task_store() {
        assert!(
            error.contains("session_writer_busy") && Instant::now() < deadline,
            "{error}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    session
}

fn bind(session: &Session, command: &str) -> Binding {
    let store = session.task_store().unwrap();
    store.collaborate(Mode::Swarm, command).unwrap();
    let turn = TaskTurn::begin(store, None).unwrap().0;
    turn.collaboration.unwrap()
}

/// A saved response of the model, whose calls are numbered from zero.
fn response() -> ConversationMessage {
    let mut session = Session::new();
    session
        .push_message(ConversationMessage::assistant_with_usage(Vec::new(), None))
        .unwrap();
    session.messages()[0].clone()
}

fn call(response: &ConversationMessage) -> ToolDispatchContext {
    ToolDispatchContext {
        parent_assistant_message: Some(response.clone()),
        tool_use_id: Some("call_0".into()),
        ..ToolDispatchContext::default()
    }
}

fn post(binding: &Binding, text: &str, from: &ConversationMessage) -> Result<String, String> {
    let input = json!({ "text": text });
    binding.board(None, "swarm_post_message", &input, &call(from))
}

/// Every text on the board.
fn board(binding: &Binding) -> Result<Vec<String>, String> {
    let input = json!({"since": 0});
    let page = binding.board(None, "swarm_read_board", &input, &call(&response()))?;
    Ok(texts(&serde_json::from_str(&page).unwrap()))
}

fn texts(page: &Value) -> Vec<String> {
    let messages = page["messages"].as_array().unwrap();
    let text = |post: &Value| post["text"].as_str().unwrap().to_owned();
    messages.iter().map(text).collect()
}

/// The record of the only run, as the snapshot names it.
fn record(path: &Path) -> PathBuf {
    let tasks: Value =
        serde_json::from_slice(&std::fs::read(path.with_extension("tasks.json")).unwrap()).unwrap();
    let file = tasks["collaboration"]["record"]["file"].as_str().unwrap();
    path.with_extension("runs").join(file)
}

#[test]
fn an_interrupted_post_takes_effect_once() {
    for (earlier, stop) in [
        (false, Stop::AfterCreate),
        (false, Stop::AfterAppend),
        (false, Stop::BeforeSnapshot),
        (true, Stop::AfterAppend),
        (true, Stop::BeforeSnapshot),
    ] {
        let (_dir, path) = workspace();
        let fs = Interrupted::default();
        let session = load(&path, &fs);
        let binding = bind(&session, "split the work");
        let mut expected = Vec::new();
        if earlier {
            post(&binding, "earlier", &response()).unwrap();
            expected.push("earlier");
        }
        fs.arm(stop);
        let answer = response();
        let error = post(&binding, "done", &answer).unwrap_err();
        assert!(error.contains("interrupted"), "{error}");
        drop((binding, session));

        let session = load(&path, &fs);
        let binding = bind(&session, "resume");
        assert_eq!(board(&binding).unwrap(), expected, "{stop:?}");
        let first = post(&binding, "done", &answer).unwrap();
        assert_eq!(post(&binding, "done", &answer).unwrap(), first);
        expected.push("done");
        assert_eq!(board(&binding).unwrap(), expected, "{stop:?}");
        post(&binding, "later", &response()).unwrap();
        expected.push("later");
        assert_eq!(board(&binding).unwrap(), expected, "{stop:?}");
    }
}

/// The model repeats the call that it got no result for.
#[test]
fn an_interrupted_channel_change_takes_effect_once() {
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let mut session = load(&path, &fs);
    let mut binding = bind(&session, "split the work");
    for (input, before, after) in [
        (
            json!({"action": "create", "name": "side", "topic": "x"}),
            json!(null),
            json!({"coordinator": 0}),
        ),
        (
            json!({"action": "unsubscribe", "name": "side"}),
            json!({"coordinator": 0}),
            json!({}),
        ),
        (
            json!({"action": "subscribe", "name": "side"}),
            json!({}),
            json!({"coordinator": 2}),
        ),
    ] {
        let change =
            |binding: &Binding| binding.board(None, "swarm_channel", &input, &call(&response()));
        let subscribers = || {
            let saved = std::fs::read(path.with_extension("tasks.json")).unwrap();
            let saved: Value = serde_json::from_slice(&saved).unwrap();
            saved["collaboration"]["channels"]["side"]["subscribers"].clone()
        };
        fs.arm(Stop::BeforeSnapshot);
        assert!(change(&binding).unwrap_err().contains("interrupted"));
        assert_eq!(subscribers(), before);
        drop((binding, session));
        session = load(&path, &fs);
        binding = bind(&session, "resume");
        assert_eq!(subscribers(), before);
        change(&binding).unwrap();
        post(&binding, "later", &response()).unwrap();
        change(&binding).unwrap();
        assert_eq!(subscribers(), after);
    }
}

fn request(binding: &Binding, input: &Value) {
    let mut call = call(&response());
    call.tool_use_id = Some(input.to_string());
    let sent = binding.handoff(None, input, &call).unwrap();
    assert!(matches!(sent, Handoff::Saved { .. }));
}

/// The process ends after the answer is in the record and before the snapshot
/// that refers to it. Then the run of the member did not end either.
#[test]
fn a_final_text_is_passed_on_in_the_save_that_ends_the_run() {
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let session = load(&path, &fs);
    let binding = bind(&session, "split the work");
    let member = NewMember {
        name: "helper".into(),
        role: "worker".into(),
        brief: "Do it".into(),
        files: vec!["helper.rs".into()],
        depends_on: Vec::new(),
        required: true,
        model: None,
    };
    binding.enqueue(&member).unwrap();
    binding.activate_queued("helper", "helper").unwrap();
    let done = |pid: &str, text| binding.member_reported(pid, Some(pid.into()), None, false, text);
    done("helper", "").unwrap();
    let input = json!({"action": "request", "to": "helper", "text": "Which port?"});
    request(&binding, &input);
    binding.reserve("helper", "helper-2").unwrap();
    assert!(binding.requests_for("helper-2").unwrap().is_some());
    let saved = || std::fs::read(path.with_extension("tasks.json")).unwrap();
    let before = saved();
    fs.arm(Stop::AfterAppend);
    let error = done("helper-2", "8080").unwrap_err();
    assert!(error.contains("interrupted"), "{error}");
    assert!(before == saved());
    drop((binding, session));

    let session = load(&path, &fs);
    let binding = bind(&session, "resume");
    let history = json!({"action": "history"});
    let Handoff::Page(history) = binding.handoff(None, &history, &call(&response())).unwrap()
    else {
        panic!("a page");
    };
    assert!(history.contains("Which port?"), "{history}");
    assert!(!history.contains("8080"), "{history}");
}

/// The texts of a page are read without the session lock. A round that comes in
/// then is not on the page, so it still has to start the member.
#[test]
fn a_page_does_not_take_a_round_that_comes_while_it_is_read() {
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let session = load(&path, &fs);
    let binding = bind(&session, "split the work");
    let member = NewMember {
        name: "helper".into(),
        role: "worker".into(),
        brief: "Do it".into(),
        files: vec!["helper.rs".into()],
        depends_on: Vec::new(),
        required: true,
        model: None,
    };
    binding.enqueue(&member).unwrap();
    let ask = |text: &str| {
        let input = json!({"action": "request", "to": "helper", "text": text});
        request(&binding, &input);
    };
    ask("Which port?");
    ask("Which name?");
    binding.activate_queued("helper", "helper").unwrap();
    let other = binding.clone();
    *fs.1.during.lock().unwrap() = Some(Box::new(move || {
        let again = json!({
            "action": "request", "request_id": "R1", "revision": 1, "text": "Which path?"
        });
        request(&other, &again);
    }));
    let page = |pid: &str| -> Value {
        let page = binding.requests_for(pid).unwrap().expect("requests");
        serde_json::from_str(&page).unwrap()
    };
    let first = page("helper");
    assert!(fs.1.during.lock().unwrap().is_none());
    assert_eq!(first["requests"][0]["text"], "Which port?");
    assert_eq!(first["requests"][1]["text"], "Which name?");
    assert_eq!(first["remaining"], 1);
    let done = binding.member_done("helper", Some("helper".into()), None);
    done.unwrap();
    assert_eq!(binding.ready_members().unwrap(), ["helper"]);
    let wake = binding.reserve("helper", "helper-2");
    wake.unwrap();
    assert_eq!(page("helper-2")["requests"][0]["text"], "Which path?");
}

#[test]
fn equal_posts_of_two_responses_are_two_posts() {
    let (_dir, path) = workspace();
    let session = load(&path, &Interrupted::default());
    let binding = bind(&session, "split the work");
    let (first, second) = (response(), response());
    post(&binding, "ack", &first).unwrap();
    post(&binding, "ack", &second).unwrap();
    // The first call again, although others posted since.
    assert_eq!(post(&binding, "ack", &first).unwrap(), r#"{"seq":1}"#);
    assert_eq!(board(&binding).unwrap(), ["ack", "ack"]);
}

#[test]
fn a_repeated_event_counts_once_and_a_changed_one_is_an_error() {
    let (_dir, path) = workspace();
    let session = load(&path, &Interrupted::default());
    let binding = bind(&session, "split the work");
    post(&binding, "one", &response()).unwrap();
    let file = record(&path);
    let line = std::fs::read_to_string(&file).unwrap();
    let append = |line: &str| {
        let log = StdFsBackend.record_log(file.to_str().unwrap(), RecordLogMode::Existing);
        log.unwrap().append(line.as_bytes()).unwrap();
    };
    append(&line);
    post(&binding, "two", &response()).unwrap();
    assert_eq!(board(&binding).unwrap(), ["one", "two"]);
    append(&line.replace("\"one\"", "\"other\""));
    for error in [
        board(&binding).unwrap_err(),
        post(&binding, "three", &response()).unwrap_err(),
    ] {
        assert!(error.contains("different content"), "{error}");
    }
}

#[test]
fn a_record_survives_a_restart_stays_with_its_session_and_is_deleted_with_it() {
    let dir = tempfile::tempdir().unwrap();
    config_home::use_own_config_home();
    init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
    init_rate_limits(
        dir.path(),
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 10_000,
            run_posts_per_window: 10_000,
            broadcast_recipients_per_window: 10_000,
            wakes_per_window: 10_000,
        },
    );
    let store = SessionStore::from_cwd(dir.path()).unwrap();
    let mut session = Session::new().with_workspace_root(dir.path().to_path_buf());
    let path = store.create_handle(&session.session_id).path;
    session = session.with_persistence_path(&path);
    session.push_user_text("start").unwrap();
    let binding = bind(&session, "split the work");
    post(&binding, "中文\n\"quoted\"", &response()).unwrap();
    drop((binding, session));

    let session = load(&path, &Interrupted::default());
    let binding = bind(&session, "resume");
    assert_eq!(board(&binding).unwrap(), ["中文\n\"quoted\""]);
    let snapshot = std::fs::read_to_string(path.with_extension("tasks.json")).unwrap();
    assert!(!snapshot.contains("quoted"), "{snapshot}");

    let copy = store.fork_session(&session, None).unwrap();
    assert!(!copy.handle.path.with_extension("runs").exists());
    let copied = copy.session.task_store().unwrap();
    assert!(TaskTurn::begin(copied, None)
        .unwrap()
        .0
        .collaboration
        .is_none());

    let records = path.with_extension("runs");
    assert_eq!(std::fs::read_dir(&records).unwrap().count(), 1);
    drop((binding, session, copy));
    store.delete_session(&path).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while records.exists() {
        assert!(Instant::now() < deadline, "the record remains");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Save the run as an earlier version did, with `posts`.
fn write_old(path: &Path, posts: &Value) {
    let tasks = path.with_extension("tasks.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&tasks).unwrap()).unwrap();
    let run = state["collaboration"].as_object_mut().unwrap();
    for field in ["post_index", "record", "coordinator"] {
        assert!(run.remove(field).is_some(), "{field}");
    }
    run.insert("posts".into(), posts.clone());
    std::fs::write(&tasks, serde_json::to_vec(&state).unwrap()).unwrap();
}

#[test]
fn a_swarm_of_an_earlier_version_is_stopped_with_a_reason() {
    let posts = json!([{"seq": 1, "actor": "coordinator", "text": "old", "key": "call_0"}]);
    for stopped_before in [false, true] {
        let (_dir, path) = workspace();
        let session = load(&path, &Interrupted::default());
        let binding = bind(&session, "split the work");
        if stopped_before {
            let store = session.task_store().unwrap();
            store.collaborate(Mode::Swarm, "stop").unwrap();
        }
        drop((binding, session));
        write_old(&path, &posts);

        let session = load(&path, &Interrupted::default());
        let store = session.task_store().unwrap();
        let command = |args: &str| store.collaborate(Mode::Swarm, args);
        let hint = "Start a new run with /swarm <task>";
        let status = command("status").unwrap().message;
        assert!(
            status.contains(hint) && status.contains("Stopped"),
            "{status}"
        );
        for args in ["resume", "board"] {
            let refused = command(args).map(|reply| reply.message).unwrap_err();
            assert!(refused.contains(hint), "{args}: {refused}");
        }
        // Only a run that this version stopped is news to the user.
        let tasks = std::fs::read_to_string(path.with_extension("tasks.json")).unwrap();
        assert_eq!(tasks.contains("stop_unreported"), !stopped_before);
        let binding = bind(&session, "a new task");
        assert_eq!(board(&binding).unwrap(), Vec::<String>::new());
    }
}

/// Teamwork has no board, so nothing of it is lost.
#[test]
fn a_teamwork_run_of_an_earlier_version_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    config_home::use_own_config_home();
    init_workspace_flags(dir.path(), BTreeMap::from([("teamwork".to_owned(), true)]));
    let path = dir.path().join("session.jsonl");
    let session = Session::new().with_workspace_root(dir.path().to_path_buf());
    session.save_to_path(&path).unwrap();
    let session = load(&path, &Interrupted::default());
    let store = session.task_store().unwrap();
    let start = "[skip-interview] split the work";
    store.collaborate(Mode::Teamwork, start).unwrap();
    drop((store, session));
    write_old(&path, &json!([]));

    let session = load(&path, &Interrupted::default());
    let store = session.task_store().unwrap();
    let resumed = store.collaborate(Mode::Teamwork, "resume").unwrap();
    assert!(resumed.message.contains("Running"), "{}", resumed.message);
    let turn = TaskTurn::begin(store, None).unwrap().0;
    assert!(turn.collaboration.is_some());
}

/// The event is in the record when the snapshot turns out to be too large.
#[test]
fn a_post_that_the_snapshot_has_no_room_for_has_no_effect() {
    let (_dir, path) = workspace();
    let session = load(&path, &Interrupted::default());
    let binding = bind(&session, "split the work");
    post(&binding, "one", &response()).unwrap();
    let tasks = path.with_extension("tasks.json");
    let saved = std::fs::read(&tasks).unwrap();
    let mut full: Value = serde_json::from_slice(&saved).unwrap();
    // Each receipt takes 39 bytes, and the reference to a post takes more.
    let limit = 2 * 1024 * 1024;
    let receipts = (limit - saved.len() - 40) / 39;
    full["teamwork_receipts"] = json!(vec![uuid::Uuid::new_v4(); receipts]);
    let full = serde_json::to_vec(&full).unwrap();
    assert!(full.len() <= limit);
    std::fs::write(&tasks, full).unwrap();
    let answer = response();
    let error = post(&binding, "two", &answer).unwrap_err();
    assert!(error.contains("storage limit"), "{error}");
    let events = std::fs::read_to_string(record(&path)).unwrap();
    assert!(events.contains("\"two\""), "{events}");
    assert_eq!(board(&binding).unwrap(), ["one"]);

    std::fs::write(&tasks, saved).unwrap();
    post(&binding, "two", &answer).unwrap();
    assert_eq!(board(&binding).unwrap(), ["one", "two"]);
}

/// The posts are lost for every reader, so nobody can post behind them either.
/// Everybody learns what to do, and no position moves.
#[test]
fn a_damaged_record_stops_the_board_with_a_next_step() {
    for (replicated, shortened) in [(false, true), (true, true), (false, false)] {
        let (_dir, path) = workspace();
        let fs = Interrupted::default();
        fs.1.replicated.store(replicated, Ordering::SeqCst);
        let session = load(&path, &fs);
        let binding = bind(&session, "split the work");
        for text in ["one", "two", "three"] {
            post(&binding, text, &response()).unwrap();
        }
        // The wait returns only what others posted.
        let tasks = path.with_extension("tasks.json");
        let mut state: Value = serde_json::from_slice(&std::fs::read(&tasks).unwrap()).unwrap();
        state["collaboration"]["post_index"][0]["actor"] = json!("owner");
        std::fs::write(&tasks, state.to_string()).unwrap();
        let mut bytes = std::fs::read(record(&path)).unwrap();
        if shortened {
            bytes.clear();
        } else {
            // One byte of the first event, so that the length stays the same.
            bytes[0] = b'x';
        }
        std::fs::write(record(&path), &bytes).unwrap();

        let store = session.task_store().unwrap();
        let read = |tool| binding.board(None, tool, &json!({}), &call(&response()));
        // A reader finds the damage to an event that this process had checked.
        let mut results = vec![
            read("swarm_read_board"),
            read("swarm_wait"),
            store.collaborate(Mode::Swarm, "board").map(|r| r.message),
        ];
        // More posts than the lost ones, whose room they would fill.
        results.extend((0..4).map(|_| post(&binding, "four", &response())));
        if shortened {
            let behind = json!({"since": 1});
            let read = || binding.board(None, "swarm_read_board", &behind, &call(&response()));
            results.push(read());
            let file = record(&path);
            std::fs::remove_file(&file).unwrap();
            results.push(read());
            std::fs::write(file, &bytes).unwrap();
        }
        for result in results {
            let error = result.unwrap_err();
            assert!(
                error.contains("lost events") && error.contains("/swarm stop"),
                "{error}"
            );
        }
        assert_eq!(std::fs::read(record(&path)).unwrap(), bytes);
        let state: Value = serde_json::from_slice(&std::fs::read(&tasks).unwrap()).unwrap();
        assert_eq!(state["collaboration"]["coordinator"]["read"], 0);
        let stopped = store.collaborate(Mode::Swarm, "stop").unwrap().message;
        assert!(stopped.contains("Stopped"), "{stopped}");
    }
}

/// Whoever can change the snapshot must not lead the runtime to other files.
#[test]
fn a_record_name_that_leaves_its_directory_opens_nothing() {
    for posted in [false, true] {
        let (dir, path) = workspace();
        let session = load(&path, &Interrupted::default());
        let binding = bind(&session, "split the work");
        if posted {
            post(&binding, "one", &response()).unwrap();
        }
        let runs = path.with_extension("runs");
        std::fs::create_dir_all(&runs).unwrap();
        // An append would cut off the last line, because it has no end.
        let foreign = "first line\nlast line";
        let absolute = dir.path().join("y.jsonl");
        for (name, file) in [
            ("../x.jsonl", dir.path().join("x.jsonl")),
            (absolute.to_str().unwrap(), absolute.clone()),
            ("notes.txt", runs.join("notes.txt")),
            // The kernel file system takes this for the first one.
            (r"..\x.jsonl", runs.join(r"..\x.jsonl")),
        ] {
            std::fs::write(&file, foreign).unwrap();
            let tasks = path.with_extension("tasks.json");
            let mut state: Value = serde_json::from_slice(&std::fs::read(&tasks).unwrap()).unwrap();
            state["collaboration"]["record"]["file"] = json!(name);
            std::fs::write(&tasks, state.to_string()).unwrap();

            let mut results = vec![post(&binding, "two", &response())];
            if posted {
                results.push(board(&binding).map(|texts| texts.join("\n")));
            }
            for result in results {
                let error = result.expect_err(name);
                assert!(
                    error.contains("lost events") && error.contains("/swarm stop"),
                    "{name}: {error}"
                );
            }
            assert_eq!(std::fs::read_to_string(&file).unwrap(), foreign, "{name}");
        }
    }
}

/// The log of a cluster can show an append, or the log itself, a little later.
#[test]
fn posts_and_reads_wait_for_a_lagging_record() {
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let reads = Arc::clone(&fs.1);
    reads.replicated.store(true, Ordering::SeqCst);
    reads.append_lag.store(3, Ordering::SeqCst);
    let session = load(&path, &fs);
    let binding = bind(&session, "split the work");
    post(&binding, "one", &response()).unwrap();
    reads.hidden.store(3, Ordering::SeqCst);
    post(&binding, "two", &response()).unwrap();
    reads.hidden.store(3, Ordering::SeqCst);
    assert_eq!(board(&binding).unwrap(), ["one", "two"]);

    // Late, but by less than the wait.
    reads.lag.store(20, Ordering::SeqCst);
    assert_eq!(board(&binding).unwrap(), ["one", "two"]);

    // The last event does not come, so trying again comes first.
    reads.lag.store(usize::MAX, Ordering::SeqCst);
    for error in [
        board(&binding).unwrap_err(),
        post(&binding, "three", &response()).unwrap_err(),
    ] {
        let again = error.find("Try again once").expect(&error);
        assert!(again < error.find("/swarm stop").expect(&error), "{error}");
    }
    reads.lag.store(0, Ordering::SeqCst);
    assert_eq!(board(&binding).unwrap(), ["one", "two"]);
}

/// Reading takes longer than the wait for a single event.
#[test]
fn a_slow_record_is_not_a_lost_one() {
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let reads = Arc::clone(&fs.1);
    reads.replicated.store(true, Ordering::SeqCst);
    let session = load(&path, &fs);
    let binding = bind(&session, "split the work");
    for number in 0..40 {
        post(&binding, &format!("post {number}"), &response()).unwrap();
    }
    reads.millis.store(30, Ordering::SeqCst);
    reads.lag.store(3, Ordering::SeqCst);
    let input = json!({"since": 0, "limit": 50});
    let page = binding.board(None, "swarm_read_board", &input, &call(&response()));
    let page: Value = serde_json::from_str(&page.unwrap()).unwrap();
    assert_eq!(texts(&page).len(), 40);
}

/// A stream needs a read for each event, so a post reads only the new ones. Once
/// a reader finds damage, nobody can post any more.
#[test]
fn a_post_does_not_read_a_checked_stream_again() {
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let reads = Arc::clone(&fs.1);
    reads.replicated.store(true, Ordering::SeqCst);
    let session = load(&path, &fs);
    let binding = bind(&session, "split the work");
    for number in 0..10 {
        post(&binding, &format!("post {number}"), &response()).unwrap();
    }
    reads.count.store(0, Ordering::SeqCst);
    post(&binding, "next", &response()).unwrap();
    assert_eq!(reads.count.load(Ordering::SeqCst), 2);

    let mut bytes = std::fs::read(record(&path)).unwrap();
    bytes[0] = b'x';
    std::fs::write(record(&path), &bytes).unwrap();
    let error = board(&binding).unwrap_err();
    assert!(!error.contains("Try again"), "{error}");
    post(&binding, "last", &response()).unwrap_err();

    // Everything is checked when a call is repeated. A stream that was replaced
    // since then still gets no event.
    bytes[0] = b'{';
    std::fs::write(record(&path), &bytes).unwrap();
    post(&binding, "more", &response()).unwrap();
    let last = response();
    for _ in 0..2 {
        post(&binding, "last", &last).unwrap();
    }
    std::fs::write(record(&path), "").unwrap();
    post(&binding, "lost", &response()).unwrap_err();
    assert_eq!(std::fs::read(record(&path)).unwrap(), b"");
}

/// A long run keeps its whole board when its session is loaded again, with who was called
/// and asked early and did not react.
#[test]
fn three_hundred_posts_and_what_is_unread_survive_restarts() {
    const POSTS: usize = 300;
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let mut session = load(&path, &fs);
    let mut binding = bind(&session, "split the work");
    let owner = NewMember {
        name: "owner".into(),
        role: "worker".into(),
        brief: "Do it".into(),
        files: vec!["a.txt".into()],
        depends_on: Vec::new(),
        required: true,
        model: None,
    };
    binding.enqueue(&owner).unwrap();
    binding.activate_queued("owner", "pid").unwrap();
    let writer = |seq| if seq <= 6 { "owner" } else { "coordinator" };
    let text = |seq: usize| {
        let calls = match seq {
            2..=6 => "@coordinator",
            8 => "@owner",
            _ => "nobody",
        };
        let text = format!("post {seq} for {calls} goes on from #{} ", seq - 1);
        format!("{text:-<4096}")
    };
    for seq in 2..=POSTS + 1 {
        let input = json!({ "text": text(seq) });
        let pid = (writer(seq) == "owner").then_some("pid");
        let posted = binding.board(pid, "swarm_post_message", &input, &call(&response()));
        let posted: Value = serde_json::from_str(&posted.unwrap()).unwrap();
        assert_eq!(posted["seq"], seq);
        if seq == 6 {
            binding
                .member_done("pid", Some("pid".into()), None)
                .unwrap();
            let ask = json!({"action": "request", "to": "owner", "text": "Which port?"});
            binding.handoff(None, &ask, &call(&response())).unwrap();
        }
        if seq % 100 == 0 {
            drop((binding, session));
            session = load(&path, &fs);
            binding = bind(&session, "resume");
        }
    }

    let (mut since, mut pages) = (1, 0);
    while since <= POSTS {
        let input = json!({"since": since, "limit": 50});
        let page = binding.board(None, "swarm_read_board", &input, &call(&response()));
        let page: Value = serde_json::from_str(&page.unwrap()).unwrap();
        for post in page["messages"].as_array().unwrap() {
            since += 1;
            assert_eq!(post["seq"], since);
            assert_eq!(post["actor"], writer(since));
            assert!(post["text"] == text(since), "post {since}");
        }
        assert_eq!(page["next"], since);
        assert_eq!(page["has_more"], since <= POSTS);
        pages += 1;
        assert!(pages <= POSTS, "an empty page");
    }
    assert!(pages > 6, "{pages}");
    let store = session.task_store().unwrap();
    let status = store.collaborate(Mode::Swarm, "status").unwrap().message;
    for part in [
        "unread calls #2, #3, #4 and 2 more",
        "called by #8",
        "Requests: 1 open",
        "R1 round 1",
    ] {
        assert!(status.contains(part), "{part}: {status}");
    }

    // A post does not get slower with each earlier one.
    post(&binding, "one more", &response()).unwrap();
    fs.1.bytes.store(0, Ordering::SeqCst);
    post(&binding, "the last", &response()).unwrap();
    let read = fs.1.bytes.load(Ordering::SeqCst);
    assert!(read < 8 * 1024, "{read} bytes");
}

#[test]
fn the_board_command_reads_the_texts_without_the_session_lock() {
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let session = load(&path, &fs);
    let binding = bind(&session, "split the work");
    post(&binding, "one", &response()).unwrap();
    *fs.1.unlocked.lock().unwrap() = Some(Vec::new());
    let store = session.task_store().unwrap();
    let shown = store.collaborate(Mode::Swarm, "board").unwrap().message;
    assert!(
        shown.contains("#1 coordinator one") && shown.ends_with("Board end #1"),
        "{shown}"
    );
    assert_eq!(*fs.1.unlocked.lock().unwrap(), Some(vec![true]));
}

type Requests = Arc<Mutex<Vec<Vec<ConversationMessage>>>>;

struct Scripted {
    responses: VecDeque<Result<Vec<AssistantEvent>, RuntimeError>>,
    requests: Requests,
}

#[async_trait]
impl ApiClient for Scripted {
    async fn stream(&mut self, request: ApiRequest) -> Result<AssistantEventStream, RuntimeError> {
        self.requests.lock().unwrap().push(request.messages);
        let events = self
            .responses
            .pop_front()
            .expect("unexpected model request")?;
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
    async fn complete_text(
        &mut self,
        _request: ApiRequest,
        _options: TextCompletionOptions,
    ) -> Result<TextCompletion, RuntimeError> {
        Ok(TextCompletion {
            text: "<summary>a checkpoint</summary>".into(),
            usage: None,
            stop_reason: Some("end_turn".into()),
            has_tool_calls: false,
        })
    }
}

fn calls(calls: &[(&str, Value)]) -> Vec<AssistantEvent> {
    let call = |(index, (name, input)): (usize, &(&str, Value))| AssistantEvent::ToolUse {
        id: format!("call_{index}"),
        name: (*name).into(),
        input: input.to_string(),
        thought_signature: None,
    };
    let calls = calls.iter().enumerate().map(call);
    calls.chain([AssistantEvent::MessageStop]).collect()
}

fn done() -> Vec<AssistantEvent> {
    let text = AssistantEvent::TextDelta("done".into());
    let usage = AssistantEvent::Usage(TokenUsage {
        input_tokens: 10,
        output_tokens: 1,
        ..TokenUsage::default()
    });
    vec![text, usage, AssistantEvent::MessageStop]
}

fn coordinator<T: ToolExecutor>(
    mut session: Session,
    tools: T,
    responses: Vec<Result<Vec<AssistantEvent>, RuntimeError>>,
) -> (ConversationRuntime<Scripted, T>, Requests) {
    session.model = Some("test-model".into());
    let requests = Requests::default();
    let client = Scripted {
        responses: responses.into(),
        requests: Arc::clone(&requests),
    };
    let policy = PermissionPolicy::new(PermissionMode::Allow);
    let runtime = ConversationRuntime::new(session, client, tools, policy, SystemPrompt::default());
    (runtime, requests)
}

/// The newest result of a board tool in `messages`.
fn newest_page(messages: &[ConversationMessage]) -> Option<&str> {
    let mut blocks = messages.iter().rev().flat_map(|message| &message.blocks);
    blocks.find_map(|block| match block {
        ContentBlock::ToolResult {
            tool_name, output, ..
        } if tool_name == "swarm_read_board" => Some(output.as_str()),
        _ => None,
    })
}

struct Board(Binding);

#[allow(
    clippy::unused_async_trait_impl,
    reason = "The trait is async, and the board answers at once."
)]
impl ToolExecutor for Board {
    async fn execute(&self, tool: &str, _input: &str) -> Result<String, ToolError> {
        Err(ToolError::new(format!("{tool} needs its context")))
    }
    async fn execute_with_context(
        &self,
        tool: &str,
        input: &str,
        ctx: &ToolDispatchContext,
    ) -> Result<String, ToolError> {
        if !tool.starts_with("swarm_") {
            return Ok("done".into());
        }
        let input = serde_json::from_str(input).unwrap();
        self.0
            .board(None, tool, &input, ctx)
            .map_err(ToolError::new)
    }
}

/// Let the coordinator read one post in a turn of its own. Returns what the
/// model got, or why the turn failed.
fn read_one(session: Session, command: &str) -> Result<Vec<String>, String> {
    let binding = bind(&session, command);
    let read = calls(&[("swarm_read_board", json!({"limit": 1}))]);
    let (mut runtime, _) = coordinator(session, Board(binding), vec![Ok(read), Ok(done())]);
    let executor = tokio::runtime::Runtime::new().unwrap();
    executor
        .block_on(runtime.run_turn("read the board", None, None))
        .map_err(|error| error.to_string())?;
    let page = newest_page(runtime.session().messages()).unwrap();
    Ok(texts(&serde_json::from_str(page).unwrap()))
}

/// The coordinator goes on behind the last page that its transcript holds.
#[test]
fn a_page_counts_once_its_result_is_saved() {
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let session = load(&path, &fs);
    let binding = bind(&session, "split the work");
    for text in ["one", "two", "three"] {
        post(&binding, text, &response()).unwrap();
    }
    drop((binding, session));
    assert_eq!(read_one(load(&path, &fs), "resume").unwrap(), ["one"]);
    fs.arm(Stop::BeforeResult);
    read_one(load(&path, &fs), "resume").unwrap_err();
    assert_eq!(*fs.0.lock().unwrap(), None, "no result was written");
    assert_eq!(read_one(load(&path, &fs), "resume").unwrap(), ["two"]);
    assert_eq!(read_one(load(&path, &fs), "resume").unwrap(), ["three"]);
}

/// The post is written when the page exists but is not confirmed. Its sender
/// learns that it calls the coordinator, so that has to stay true.
#[test]
fn a_post_beside_the_page_of_a_wait_still_calls_the_coordinator() {
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let session = load(&path, &fs);
    let binding = bind(&session, "split the work");
    let member = NewMember {
        name: "helper".into(),
        role: "worker".into(),
        brief: "Do it".into(),
        files: vec!["helper.rs".into()],
        depends_on: Vec::new(),
        required: true,
        model: None,
    };
    binding.enqueue(&member).unwrap();
    binding.activate_queued("helper", "helper").unwrap();
    let tasks = BackgroundTasks::default();
    tasks.set_sink(|_| {});
    let news = {
        let (binding, tasks) = (binding.clone(), tasks.clone());
        move |text: &str| {
            let mut context = call(&response());
            context.background_tasks = Some(tasks.clone());
            let input = json!({ "text": text });
            let receipt = binding.board(Some("helper"), "swarm_post_message", &input, &context);
            receipt.unwrap()
        }
    };
    assert!(!news("one").contains("wakes"));
    *fs.1.during.lock().unwrap() = Some(Box::new(move || {
        assert!(news("two").contains("wakes"));
    }));
    let wait = calls(&[("swarm_wait", json!({"mentions_only": false}))]);
    let (mut runtime, _) = coordinator(session, Board(binding), vec![Ok(wait), Ok(done())]);
    let executor = tokio::runtime::Runtime::new().unwrap();
    executor
        .block_on(runtime.run_turn("wait for news", None, None))
        .unwrap();
    assert_eq!(read_position(&path), 2);
    let called = tasks.take_call().expect("the call was dropped");
    assert_eq!(called.posts, [3]);
}

/// Reads the board on a thread of its own, as the real dispatcher does.
struct ThreadedBoard(Binding, Interrupted);

#[allow(
    clippy::unused_async_trait_impl,
    reason = "The trait is async, and one method refuses at once."
)]
impl ToolExecutor for ThreadedBoard {
    async fn execute(&self, tool: &str, _input: &str) -> Result<String, ToolError> {
        Err(ToolError::new(format!("{tool} needs its context")))
    }
    async fn execute_with_context(
        &self,
        tool: &str,
        input: &str,
        ctx: &ToolDispatchContext,
    ) -> Result<String, ToolError> {
        let (binding, reads, ctx) = (self.0.clone(), Arc::clone(&self.1 .1), ctx.clone());
        let (tool, input) = (tool.to_owned(), serde_json::from_str(input).unwrap());
        let read = tokio::task::spawn_blocking(move || {
            let page = binding.board(None, &tool, &input, &ctx);
            reads.returned.store(true, Ordering::SeqCst);
            page
        });
        read.await.unwrap().map_err(ToolError::new)
    }
}

/// The read returns between the result that says it was interrupted and the
/// moment that result is saved.
#[test]
fn a_read_that_outlives_its_cancelled_call_does_not_count() {
    let (_dir, path) = workspace();
    let fs = Interrupted::default();
    let session = load(&path, &fs);
    let binding = bind(&session, "split the work");
    post(&binding, "one", &response()).unwrap();
    let reads = Arc::clone(&fs.1);
    reads.held.store(true, Ordering::SeqCst);
    let abort = HookAbortSignal::new();
    let tools = ThreadedBoard(binding, fs.clone());
    let read = calls(&[("swarm_read_board", json!({}))]);
    let (runtime, _) = coordinator(session, tools, vec![Ok(read)]);
    let mut runtime = runtime.with_hook_abort_signal(abort.clone());
    let escape = std::thread::spawn({
        let reads = Arc::clone(&reads);
        move || {
            wait_for(&reads.reading);
            abort.abort();
        }
    });
    let executor = tokio::runtime::Runtime::new().unwrap();
    let summary = executor
        .block_on(runtime.run_turn("read the board", None, None))
        .unwrap();
    assert!(summary.cancelled);
    escape.join().unwrap();
    wait_for(&reads.returned);
    let result = newest_page(runtime.session().messages()).unwrap();
    assert!(!result.contains("\"one\""), "{result}");
    reads.held.store(false, Ordering::SeqCst);
    drop(runtime);
    assert_eq!(read_one(load(&path, &fs), "resume").unwrap(), ["one"]);
}

/// Long posts. Five of them make a page which compaction would shorten.
fn post_long(binding: &Binding, count: usize) -> Vec<String> {
    let texts: Vec<_> = (1..=count)
        .map(|number| {
            format!("{number} {}", "word ".repeat(800))
                .trim_end()
                .to_owned()
        })
        .collect();
    for text in &texts {
        post(binding, text, &response()).unwrap();
    }
    texts
}

#[test]
fn a_rejected_request_is_shortened_around_the_new_page() {
    let (_dir, path) = workspace();
    let mut session = load(&path, &Interrupted::default());
    let old = ContentBlock::ToolUse {
        id: "old".into(),
        name: "bash".into(),
        input: "{}".into(),
        thought_signature: None,
    };
    session.push_user_text("run it").unwrap();
    session
        .push_message(ConversationMessage::assistant(vec![old]))
        .unwrap();
    let output = "line\n".repeat(40_000);
    session
        .push_message(ConversationMessage::tool_result(
            "old", "bash", output, false,
        ))
        .unwrap();
    let binding = bind(&session, "split the work");
    let expected = post_long(&binding, 5);
    let responses = vec![
        Ok(calls(&[("swarm_read_board", json!({}))])),
        Err(RuntimeError::context_window_blocked("prompt is too long")),
        Ok(done()),
    ];
    let (mut runtime, requests) = coordinator(session, Board(binding), responses);
    let executor = tokio::runtime::Runtime::new().unwrap();
    executor
        .block_on(runtime.run_turn("read the board", None, None))
        .unwrap();
    let requests = requests.lock().unwrap();
    let sent = requests.last().unwrap();
    let old_result = sent
        .iter()
        .flat_map(|message| &message.blocks)
        .any(|block| {
            matches!(block, ContentBlock::ToolResult { tool_name, output, .. }
            if tool_name == "bash" && output.contains("middle pruned"))
        });
    assert!(old_result, "nothing was shortened");
    let page = serde_json::from_str(newest_page(sent).unwrap()).unwrap();
    assert_eq!(texts(&page), expected);
}

/// What the model has answered needs no protection any more.
#[test]
fn a_page_that_the_model_answered_is_shortened() {
    let (_dir, path) = workspace();
    let session = load(&path, &Interrupted::default());
    let binding = bind(&session, "split the work");
    post_long(&binding, 5);
    let responses = vec![
        Ok(calls(&[("swarm_read_board", json!({}))])),
        Ok(done()),
        Err(RuntimeError::context_window_blocked("prompt is too long")),
        Ok(done()),
    ];
    let (mut runtime, requests) = coordinator(session, Board(binding), responses);
    let executor = tokio::runtime::Runtime::new().unwrap();
    for prompt in ["read the board", "go on"] {
        let turn = runtime.run_turn(prompt, None, None);
        executor.block_on(turn).unwrap();
    }
    let requests = requests.lock().unwrap();
    let page = newest_page(requests.last().unwrap()).unwrap();
    assert!(page.contains("middle pruned"), "{page:.200}");
}

fn read_position(path: &Path) -> Value {
    let tasks = std::fs::read(path.with_extension("tasks.json")).unwrap();
    let state: Value = serde_json::from_slice(&tasks).unwrap();
    state["collaboration"]["coordinator"]["read"].clone()
}

/// One response can read more than any request can carry. The session must go
/// on, and the posts that made room must come again.
#[test]
fn pages_that_fit_into_no_request_become_unread_again() {
    let (_dir, path) = workspace();
    let mut session = load(&path, &Interrupted::default());
    session.push_user_text("old ".repeat(40_000)).unwrap();
    session
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: "seen".into(),
        }]))
        .unwrap();
    let binding = bind(&session, "split the work");
    let expected = post_long(&binding, 80);
    let read = ("swarm_read_board", json!({}));
    let responses = vec![
        Ok(calls(&vec![read; 8])),
        Err(RuntimeError::context_window_blocked("prompt is too long")),
        Ok(calls(&[("swarm_read_board", json!({"limit": 5}))])),
        Ok(done()),
    ];
    let (mut runtime, requests) = coordinator(session, Board(binding), responses);
    let executor = tokio::runtime::Runtime::new().unwrap();
    executor
        .block_on(runtime.run_turn("read the board", None, None))
        .unwrap();
    let requests = requests.lock().unwrap();
    let size = |request: &[ConversationMessage]| format!("{request:?}").len();
    assert!(size(&requests[1]) > 300_000 && size(&requests[2]) < 200_000);
    let note = newest_page(&requests[2]).unwrap();
    assert!(note.contains("unread again"), "{note:.200}");
    let page = serde_json::from_str(newest_page(&requests[3]).unwrap()).unwrap();
    assert_eq!(texts(&page), expected[..5]);
    assert_eq!(read_position(&path), 5);
}

/// The page alone would fit. The call beside it, which must stay as well, takes
/// the rest of the room.
#[test]
fn a_page_beside_a_large_call_becomes_unread_again() {
    let (_dir, path) = workspace();
    let mut session = load(&path, &Interrupted::default());
    session.push_user_text("old ".repeat(20_000)).unwrap();
    session
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: "seen".into(),
        }]))
        .unwrap();
    let binding = bind(&session, "split the work");
    post_long(&binding, 10);
    let write = json!({"path": "a.txt", "content": "new ".repeat(10_000)});
    let responses = vec![
        Ok(calls(&[
            ("write_file", write),
            ("swarm_read_board", json!({})),
        ])),
        Err(RuntimeError::context_window_blocked("prompt is too long")),
        Ok(done()),
    ];
    let (mut runtime, requests) = coordinator(session, Board(binding), responses);
    let executor = tokio::runtime::Runtime::new().unwrap();
    executor
        .block_on(runtime.run_turn("read the board", None, None))
        .unwrap();
    let requests = requests.lock().unwrap();
    let page = newest_page(&requests[1]).unwrap();
    assert!((36_000..44_000).contains(&page.len()), "{}", page.len());
    let note = newest_page(&requests[2]).unwrap();
    assert!(note.contains("unread again"), "{note:.200}");
    assert_eq!(read_position(&path), 0);
}

/// The provider fails in two turns. So the page is older than the messages that
/// a summary always keeps.
#[test]
fn a_summary_does_not_replace_a_page_that_no_request_delivered() {
    let (_dir, path) = workspace();
    let mut session = load(&path, &Interrupted::default());
    session.push_user_text("old ".repeat(40_000)).unwrap();
    session
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: "seen".into(),
        }]))
        .unwrap();
    let binding = bind(&session, "split the work");
    let expected = post_long(&binding, 5);
    let responses = vec![
        Ok(calls(&[
            ("swarm_read_board", json!({})),
            ("swarm_wait", json!({})),
        ])),
        Err(RuntimeError::new("the provider is down")),
        Err(RuntimeError::new("the provider is down")),
        Err(RuntimeError::context_window_blocked("prompt is too long")),
        Ok(done()),
    ];
    let (mut runtime, requests) = coordinator(session, Board(binding), responses);
    let executor = tokio::runtime::Runtime::new().unwrap();
    let mut turn = |prompt: String| {
        let turn = runtime.run_turn(prompt, None, None);
        executor.block_on(turn).map(|_| ())
    };
    turn("read the board".into()).unwrap_err();
    turn("new ".repeat(15_000)).unwrap_err();
    turn("go on".into()).unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    // The wait does not end a turn that has just read posts.
    let page = serde_json::from_str(newest_page(&requests[1]).unwrap()).unwrap();
    assert_eq!(texts(&page), expected);
    let sent = requests.last().unwrap();
    let old = |block: &ContentBlock| matches!(block, ContentBlock::Text { text } if text.contains("old old"));
    let old = sent.iter().flat_map(|message| &message.blocks).any(old);
    assert!(!old, "nothing was summarised");
    let page = newest_page(sent).expect("the summary replaced the page");
    let page = serde_json::from_str(page).unwrap();
    assert_eq!(texts(&page), expected);
}

#[test]
fn lookback_pages_do_not_move_coordinator_read_backward_at_compaction() {
    let (_dir, path) = workspace();
    let mut session = load(&path, &Interrupted::default());
    let binding = bind(&session, "split the work");
    binding
        .board(
            None,
            "swarm_channel",
            &json!({"action": "create", "name": "side", "topic": "x"}),
            &call(&response()),
        )
        .unwrap();
    // Create 6 long posts in #side; Turn 1 reads the first 5 so coordinator.read == 5.
    for n in 1..=6 {
        let text = format!("{n} {}", "word ".repeat(800)).trim_end().to_owned();
        binding
            .board(
                None,
                "swarm_post_message",
                &json!({"text": text, "channel": "side"}),
                &call(&response()),
            )
            .unwrap();
    }
    // Seed an earlier turn just below the compaction threshold so Turn 2's large write_file
    // makes the preserved turn cramped and triggers `return_unseen_pages` -> `drop_unseen_pages`.
    session.push_user_text("old ".repeat(20_000)).unwrap();
    session
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: "seen".into(),
        }]))
        .unwrap();

    // Turn 1: coordinator reads the first 5 posts in #side and finishes -> read position becomes 5.
    // Turn 2: coordinator runs look-back reads (channel, since=0, seq=1) plus a forward read of #6
    // beside a large write_file, hits context_window_blocked and drops unseen forward pages ->
    // #6 becomes unread again (`coordinator.read` == 5), and look-backs MUST NOT rewind it to 0.
    let write = json!({"path": "a.txt", "content": "new ".repeat(10_000)});
    let responses = vec![
        Ok(calls(&[("swarm_read_board", json!({"limit": 5}))])),
        Ok(done()),
        Ok(calls(&[
            ("write_file", write),
            ("swarm_read_board", json!({"channel": "side", "limit": 2})),
            ("swarm_read_board", json!({"since": 0, "limit": 2})),
            ("swarm_read_board", json!({"seq": 1})),
            ("swarm_read_board", json!({"limit": 1})),
        ])),
        Err(RuntimeError::context_window_blocked("prompt is too long")),
        Ok(done()),
    ];
    let (mut runtime, requests) = coordinator(session, Board(binding), responses);
    let executor = tokio::runtime::Runtime::new().unwrap();
    executor
        .block_on(runtime.run_turn("read forward", None, None))
        .unwrap();
    assert_eq!(read_position(&path), 5);
    executor
        .block_on(runtime.run_turn("look back", None, None))
        .unwrap();
    let requests = requests.lock().unwrap();
    let note = newest_page(requests.last().unwrap()).unwrap();
    assert!(note.contains("unread again"), "{note:.200}");
    assert_eq!(read_position(&path), 5);
}

#[test]
fn attachments_persist_in_record_verify_across_restart_and_respect_channel_and_budget() {
    let (dir, path) = workspace();
    let session = load(&path, &Interrupted::default());
    let binding = bind(&session, "split the work");

    let member = |name: &str| NewMember {
        name: name.into(),
        role: "worker".into(),
        brief: "Do it".into(),
        files: vec![format!("{name}.txt")],
        depends_on: Vec::new(),
        required: true,
        model: None,
    };
    binding.enqueue(&member("ann")).unwrap();
    binding.activate_queued("ann", "ann").unwrap();
    binding.enqueue(&member("bob")).unwrap();
    binding.activate_queued("bob", "bob").unwrap();
    binding.enqueue(&member("eve")).unwrap();
    binding.activate_queued("eve", "eve").unwrap();

    // Restricted channel only for ann & bob.
    binding
        .board(
            None,
            "swarm_channel",
            &json!({"action": "create", "name": "secret", "topic": "x", "members": ["ann", "bob"]}),
            &call(&response()),
        )
        .unwrap();

    std::fs::write(dir.path().join("report.md"), b"secret report content").unwrap();
    let f35_a = dir.path().join("part_a.bin");
    std::fs::File::create(&f35_a)
        .unwrap()
        .set_len(35 * 1024 * 1024)
        .unwrap();
    let f35_b = dir.path().join("part_b.bin");
    std::fs::File::create(&f35_b)
        .unwrap()
        .set_len(35 * 1024 * 1024)
        .unwrap();

    // Cumulative > 64 MiB across two files in one post must be refused at submit.
    let over_budget = binding
        .board(
            Some("ann"),
            "swarm_post_message",
            &json!({"text": "too big", "files": ["part_a.bin", "part_b.bin"]}),
            &call(&response()),
        )
        .unwrap_err();
    assert!(over_budget.contains("64 MiB"), "{over_budget}");
    assert!(over_budget.contains("Nothing was saved"), "{over_budget}");

    // Post with valid attachment on #secret; verify idempotent retry vs conflict on change.
    let post_call = response();
    let receipt = binding
        .board(
            Some("ann"),
            "swarm_post_message",
            &json!({"text": "Secret report", "channel": "secret", "files": ["report.md"]}),
            &call(&post_call),
        )
        .unwrap();
    let receipt: Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt["seq"], 4);
    assert_eq!(receipt["files"][0]["path"], "report.md");

    let retry = binding
        .board(
            Some("ann"),
            "swarm_post_message",
            &json!({"text": "Secret report", "channel": "secret", "files": ["report.md"]}),
            &call(&post_call),
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&retry).unwrap()["seq"], 4);

    // Unprivileged member eve cannot probe #secret attachment via seq=4.
    let denied = binding
        .board(
            Some("eve"),
            "swarm_read_board",
            &json!({"seq": 4}),
            &call(&response()),
        )
        .unwrap();
    assert!(!denied.contains("report.md"), "{denied}");
    assert!(denied.contains("\"restricted\":true"), "{denied}");

    // Privileged member bob sees unchanged attachment, and after reload/mutation sees changed.
    let bob_page: Value = serde_json::from_str(&binding.unread_page("bob").unwrap()).unwrap();
    let bob_msgs = bob_page["messages"].as_array().unwrap();
    let bob_msg = bob_msgs.iter().find(|m| m["seq"] == 4).unwrap();
    assert_eq!(bob_msg["files"][0]["status"], "unchanged");

    // Verify record event body persisted `files` alongside text.
    let events = std::fs::read_to_string(record(&path)).unwrap();
    assert!(events.contains("\"files\""), "{events}");
    assert!(events.contains("report.md"), "{events}");

    // Modify report.md and reload session from disk (simulating restart).
    std::fs::write(dir.path().join("report.md"), b"updated secret report").unwrap();
    drop((binding, session));
    let session = load(&path, &Interrupted::default());
    let binding = bind(&session, "resume");
    let coord_raw = binding
        .board(
            None,
            "swarm_read_board",
            &json!({"seq": 4}),
            &call(&response()),
        )
        .unwrap();
    let coord_page: Value = serde_json::from_str(&coord_raw).unwrap();
    assert_eq!(coord_page["messages"][0]["text"], "Secret report");
    assert_eq!(coord_page["messages"][0]["files"][0]["status"], "changed");
}

#[derive(Clone)]
struct CustomAgentsFs(PathBuf);

impl FsBackend for CustomAgentsFs {
    fn managed_root(&self, kind: runtime::ManagedRoot) -> Option<String> {
        match kind {
            runtime::ManagedRoot::SubAgents => Some(self.0.to_string_lossy().into_owned()),
            _ => StdFsBackend.managed_root(kind),
        }
    }
    fn host_workspace_root(&self) -> Option<PathBuf> {
        StdFsBackend.host_workspace_root()
    }
    fn working_root(&self) -> io::Result<String> {
        StdFsBackend.working_root()
    }
    fn join_path(&self, dir: &str, name: &str) -> String {
        StdFsBackend.join_path(dir, name)
    }
    fn record_log(&self, path: &str, mode: RecordLogMode) -> io::Result<Arc<dyn RecordLog>> {
        StdFsBackend.record_log(path, mode)
    }
    fn write_atomic(&self, path: &str, data: &[u8]) -> io::Result<()> {
        StdFsBackend.write_atomic(path, data)
    }
    fn append(&self, path: &str, data: &[u8]) -> io::Result<()> {
        StdFsBackend.append(path, data)
    }
    fn fenced_locks(&self) -> bool {
        StdFsBackend.fenced_locks()
    }
    fn try_lock(&self, path: &str, ttl_ms: u64) -> io::Result<Option<Arc<dyn FsLock>>> {
        StdFsBackend.try_lock(path, ttl_ms)
    }
    fn recover_append_log(&self, path: &str) -> io::Result<()> {
        StdFsBackend.recover_append_log(path)
    }
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        StdFsBackend.read(path)
    }
    fn read_snapshot(&self, path: &str) -> io::Result<Vec<u8>> {
        StdFsBackend.read_snapshot(path)
    }
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        StdFsBackend.write(path, data)
    }
    fn delete(&self, path: &str) -> io::Result<()> {
        StdFsBackend.delete(path)
    }
    fn stat(&self, path: &str) -> io::Result<FsMetadata> {
        StdFsBackend.stat(path)
    }
    fn readdir(&self, path: &str) -> io::Result<Vec<FsDirEntry>> {
        StdFsBackend.readdir(path)
    }
    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        StdFsBackend.create_dir_all(path)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        StdFsBackend.rename(from, to)
    }
    fn canonicalize(&self, path: &str) -> io::Result<String> {
        StdFsBackend.canonicalize(path)
    }
    fn symlink_metadata(&self, path: &str) -> io::Result<FsMetadata> {
        StdFsBackend.symlink_metadata(path)
    }
    fn tail_read(&self, path: &str, cursor: u64, block: u64) -> io::Result<(Vec<u8>, u64, bool)> {
        StdFsBackend.tail_read(path, cursor, block)
    }
}

fn setup_custom_agent_binding() -> (tempfile::TempDir, Session, Binding) {
    let (dir, path) = workspace();
    let custom_agents = dir.path().join("custom-agents");
    std::fs::create_dir_all(&custom_agents).unwrap();
    std::fs::write(custom_agents.join("agent-1.json"), b"secret agent state").unwrap();
    std::fs::write(dir.path().join("ok.txt"), b"ok\n").unwrap();

    let session = Session::load_from_path(&path)
        .unwrap()
        .with_persistence_path(&path)
        .with_workspace_root(dir.path().to_path_buf())
        .with_fs_backend(Arc::new(CustomAgentsFs(custom_agents)));
    let binding = bind(&session, "split the work");
    let member = |name: &str| NewMember {
        name: name.into(),
        role: "worker".into(),
        brief: "Do it".into(),
        files: vec![format!("{name}.txt")],
        depends_on: Vec::new(),
        required: true,
        model: None,
    };
    binding.enqueue(&member("ann")).unwrap();
    binding.activate_queued("ann", "ann").unwrap();
    binding.enqueue(&member("bob")).unwrap();
    binding.activate_queued("bob", "bob").unwrap();
    (dir, session, binding)
}

#[test]
fn attachments_enforce_custom_agent_store_whitespace_and_page_budget() {
    let (dir, _session, binding) = setup_custom_agent_binding();

    // Custom ManagedRoot::SubAgents must be withheld from member attachments.
    let err = binding
        .board(
            Some("ann"),
            "swarm_post_message",
            &json!({"text": "probe", "files": ["custom-agents/agent-1.json"]}),
            &call(&response()),
        )
        .unwrap_err();
    assert!(err.contains("saved histories"), "{err}");

    // Whitespace-padded normal paths must be refused (not trimmed silently).
    let padded = binding
        .board(
            Some("ann"),
            "swarm_post_message",
            &json!({"text": "padded", "files": [" ok.txt "]}),
            &call(&response()),
        )
        .unwrap_err();
    assert!(padded.contains("Nothing was saved"), "{padded}");

    // Oversized multi-file attachment list (> PAGE_BYTES / 8 KiB metadata cap) must be refused.
    let mut big_files = Vec::new();
    let long_dir = format!(
        "{}/{}/{}",
        "a".repeat(200),
        "b".repeat(200),
        "c".repeat(200)
    );
    std::fs::create_dir_all(dir.path().join(&long_dir)).unwrap();
    for i in 0..16 {
        let rel = format!("{long_dir}/report_{i:02}.md");
        std::fs::write(dir.path().join(&rel), b"data").unwrap();
        big_files.push(rel);
    }
    let ask = binding
        .handoff(
            Some("ann"),
            &json!({"action": "request", "to": "bob", "text": "Need report"}),
            &call(&response()),
        )
        .unwrap();
    assert!(matches!(ask, Handoff::Saved { .. }));

    let post_oversized = binding
        .board(
            Some("ann"),
            "swarm_post_message",
            &json!({"text": "too many long paths", "files": big_files}),
            &call(&response()),
        )
        .unwrap_err();
    assert!(
        post_oversized.contains("Nothing was saved"),
        "{post_oversized}"
    );

    let reply_oversized = binding
        .handoff(
            Some("bob"),
            &json!({
                "action": "reply",
                "request_id": "R1",
                "revision": 1,
                "text": "too many long paths",
                "files": big_files
            }),
            &call(&response()),
        )
        .err()
        .expect("expected oversized reply error");
    assert!(
        reply_oversized.contains("Nothing was saved"),
        "{reply_oversized}"
    );
}

#[test]
fn attachments_large_valid_batch_paginates_without_wedging() {
    let (dir, _session, binding) = setup_custom_agent_binding();
    let ask = binding
        .handoff(
            Some("ann"),
            &json!({"action": "request", "to": "bob", "text": "Need batch"}),
            &call(&response()),
        )
        .unwrap();
    assert!(matches!(ask, Handoff::Saved { .. }));

    let mut valid_files = Vec::new();
    std::fs::create_dir_all(dir.path().join("batch")).unwrap();
    for i in 0..20 {
        let rel = format!("batch/f{i:02}.txt");
        std::fs::write(dir.path().join(&rel), format!("file {i}")).unwrap();
        valid_files.push(rel);
    }
    binding
        .handoff(
            Some("bob"),
            &json!({
                "action": "reply",
                "request_id": "R1",
                "revision": 1,
                "text": "Batch complete",
                "files": valid_files
            }),
            &call(&response()),
        )
        .unwrap();
    let Handoff::Page(pend) = binding
        .handoff(
            Some("ann"),
            &json!({"action": "pending"}),
            &call(&response()),
        )
        .unwrap()
    else {
        panic!("expected page");
    };
    let pend: Value = serde_json::from_str(&pend).unwrap();
    assert_eq!(pend["requests"].as_array().unwrap().len(), 1, "{pend}");
    assert_eq!(pend["requests"][0]["files"].as_array().unwrap().len(), 20);
    assert!(binding.requests_for("ann").unwrap().is_some());
}
