//! The durable record of a run: interrupted writes, restarts and read positions.
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use runtime::collaboration::{Binding, Mode};
use runtime::experiments::init_workspace_flags;
use runtime::fs_backend::{
    FsBackend, FsDirEntry, FsLock, FsMetadata, RecordLog, RecordLogMode, StdFsBackend,
};
use runtime::session_control::SessionStore;
use runtime::session_tasks::TaskTurn;
use runtime::{
    ApiClient, ApiRequest, AssistantEvent, AssistantEventStream, ContentBlock, ConversationMessage,
    ConversationRuntime, PermissionMode, PermissionPolicy, RuntimeError, Session, SystemPrompt,
    ToolDispatchContext, ToolError, ToolExecutor,
};
use serde_json::{json, Value};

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
struct Interrupted(Arc<Mutex<Option<Stop>>>);

struct InterruptedLog(Interrupted, bool, Arc<dyn RecordLog>);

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
            self.stops(Stop::BeforeResult)?;
        }
        Ok(())
    }
}

impl RecordLog for InterruptedLog {
    fn append(&self, record: &[u8]) -> io::Result<u64> {
        if !self.1 {
            self.0.append_transcript(record)?;
        }
        let end = self.2.append(record)?;
        if self.1 {
            self.0.stops(Stop::AfterAppend)?;
        }
        Ok(end)
    }
    fn read(&self, cursor: u64) -> io::Result<(Vec<u8>, u64)> {
        self.2.read(cursor)
    }
}

impl FsBackend for Interrupted {
    fn record_log(&self, path: &str, mode: RecordLogMode) -> io::Result<Arc<dyn RecordLog>> {
        let log = StdFsBackend.record_log(path, mode)?;
        let record = path.contains(".runs");
        if record && mode == RecordLogMode::CreateNew {
            self.stops(Stop::AfterCreate)?;
        }
        Ok(Arc::new(InterruptedLog(self.clone(), record, log)))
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
    init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
    let path = dir.path().join("session.jsonl");
    let session = Session::new().with_workspace_root(dir.path().to_path_buf());
    session.save_to_path(&path).unwrap();
    (dir, path)
}

/// Open the session as a new process does.
fn load(path: &Path, fs: &Interrupted) -> Session {
    Session::load_from_path(path)
        .unwrap()
        .with_persistence_path(path)
        .with_workspace_root(path.parent().unwrap().to_path_buf())
        .with_fs_backend(Arc::new(fs.clone()))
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
    post(&binding, "three", &response()).unwrap();
    let error = board(&binding).unwrap_err();
    assert!(error.contains("different content"), "{error}");
}

#[test]
fn a_record_survives_a_restart_stays_with_its_session_and_is_deleted_with_it() {
    let dir = tempfile::tempdir().unwrap();
    init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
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
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while records.exists() {
        assert!(std::time::Instant::now() < deadline, "the record remains");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn a_run_of_an_earlier_version_is_stopped_with_a_reason() {
    let (_dir, path) = workspace();
    let session = load(&path, &Interrupted::default());
    drop((bind(&session, "split the work"), session));
    let tasks = path.with_extension("tasks.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&tasks).unwrap()).unwrap();
    let run = state["collaboration"].as_object_mut().unwrap();
    for field in ["post_index", "record", "coordinator"] {
        assert!(run.remove(field).is_some(), "{field}");
    }
    let old = json!([{"seq": 1, "actor": "coordinator", "text": "old", "key": "call_0"}]);
    run.insert("posts".into(), old);
    std::fs::write(&tasks, serde_json::to_vec(&state).unwrap()).unwrap();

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
    let binding = bind(&session, "a new task");
    assert_eq!(board(&binding).unwrap(), Vec::<String>::new());
}

struct Scripted(VecDeque<Vec<AssistantEvent>>);

#[async_trait]
impl ApiClient for Scripted {
    async fn stream(&mut self, _request: ApiRequest) -> Result<AssistantEventStream, RuntimeError> {
        let events = self.0.pop_front().expect("unexpected model request");
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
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
    let read = AssistantEvent::ToolUse {
        id: "call_0".into(),
        name: "swarm_read_board".into(),
        input: json!({"limit": 1}).to_string(),
        thought_signature: None,
    };
    let done = AssistantEvent::TextDelta("done".into());
    let responses = [read, done].map(|event| vec![event, AssistantEvent::MessageStop]);
    let mut runtime = ConversationRuntime::new(
        session,
        Scripted(responses.into()),
        Board(binding),
        PermissionPolicy::new(PermissionMode::Allow),
        SystemPrompt::default(),
    );
    let executor = tokio::runtime::Runtime::new().unwrap();
    executor
        .block_on(runtime.run_turn("read the board", None, None))
        .map_err(|error| error.to_string())?;
    let messages = runtime.session().messages();
    let mut result = messages.iter().rev().flat_map(|message| &message.blocks);
    let page = result
        .find_map(|block| match block {
            ContentBlock::ToolResult { output, .. } => Some(output),
            _ => None,
        })
        .unwrap();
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
