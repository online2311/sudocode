//! Why a run stands still, and who has to act.
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex};

use runtime::collaboration::{Binding, Handoff, Mode, NewMember, Pause, ResultWaits};
use runtime::experiments::init_workspace_flags;
use runtime::fs_backend::{
    FsBackend, FsDirEntry, FsLock, FsMetadata, RecordLog, RecordLogMode, StdFsBackend,
};
use runtime::session_tasks::{TaskStore, TaskTurn};
use runtime::{ExhaustedQuota, QuotaUsage, Session, ToolDispatchContext, WorkspaceRootScope};
use serde_json::{json, Value};

#[path = "common/config_home.rs"]
mod config_home;

/// New work stops when the snapshot has this many bytes.
const ROOM: usize = 2 * 1024 * 1024 / 4 * 3;

/// The local files, but the saved run stays in memory, and nothing asks Git. Its
/// syncs and Git take most of the time in a test that saves thousands of runs.
#[derive(Default)]
struct Files {
    run: Mutex<Option<Vec<u8>>>,
}

fn holds_run(path: &str) -> bool {
    path.ends_with(".tasks.json")
}

impl FsBackend for Files {
    fn write_atomic(&self, path: &str, data: &[u8]) -> io::Result<()> {
        if !holds_run(path) {
            return StdFsBackend.write_atomic(path, data);
        }
        *self.run.lock().unwrap() = Some(data.to_vec());
        Ok(())
    }
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        if holds_run(path) {
            return self
                .run
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| io::ErrorKind::NotFound.into());
        }
        StdFsBackend.read(path)
    }
    fn stat(&self, path: &str) -> io::Result<FsMetadata> {
        if holds_run(path) {
            return Ok(FsMetadata {
                len: self.read(path)?.len() as u64,
                is_dir: false,
                is_file: true,
                is_symlink: false,
                modified: None,
            });
        }
        StdFsBackend.stat(path)
    }
    fn record_log(&self, path: &str, mode: RecordLogMode) -> io::Result<Arc<dyn RecordLog>> {
        StdFsBackend.record_log(path, mode)
    }
    fn working_root(&self) -> io::Result<String> {
        StdFsBackend.working_root()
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
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        StdFsBackend.write(path, data)
    }
    fn append(&self, path: &str, data: &[u8]) -> io::Result<()> {
        StdFsBackend.append(path, data)
    }
    fn delete(&self, path: &str) -> io::Result<()> {
        StdFsBackend.delete(path)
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
}

/// A run. The first agent of a member has its name.
struct Team {
    dir: tempfile::TempDir,
    _scope: WorkspaceRootScope,
    mode: Mode,
    fs: Arc<Files>,
    store: TaskStore,
    binding: Binding,
}

fn member(name: &str, role: &str, files: &[&str]) -> NewMember {
    NewMember {
        name: name.into(),
        role: role.into(),
        brief: "Do it".into(),
        files: files.iter().map(ToString::to_string).collect(),
        depends_on: Vec::new(),
        required: true,
        model: None,
    }
}

fn begin(store: &TaskStore) -> (Binding, String) {
    let (turn, reminder) = TaskTurn::begin(store.clone(), None).unwrap();
    (turn.collaboration.unwrap(), reminder.unwrap())
}

fn step(action: &str, request: &str, revision: u64) -> Value {
    json!({"action": action, "request_id": request, "revision": revision, "text": "8080"})
}

impl Team {
    fn new(mode: Mode) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let scope = WorkspaceRootScope::enter(dir.path());
        let flags = ["teamwork", "swarm"].map(|flag| (flag.to_owned(), true));
        config_home::use_own_config_home();
        init_workspace_flags(dir.path(), BTreeMap::from(flags));
        let fs = Arc::new(Files::default());
        let path = dir.path().join("session.jsonl");
        let session = Session::new()
            .with_persistence_path(&path)
            .with_fs_backend(fs.clone())
            .with_workspace_root(dir.path().to_path_buf());
        session.save_to_path(&path).unwrap();
        let store = session.task_store().unwrap();
        let task = match mode {
            Mode::Teamwork => "[skip-interview] split the work",
            Mode::Swarm => "split the work",
        };
        store.collaborate(mode, task).unwrap();
        let binding = begin(&store).0;
        Self {
            dir,
            _scope: scope,
            mode,
            fs,
            store,
            binding,
        }
    }

    fn enqueue(&self, name: &str, role: &str, depends_on: &[&str]) {
        let own = format!("{name}.rs");
        let depends_on = depends_on.iter().map(ToString::to_string).collect();
        let member = NewMember {
            depends_on,
            ..member(name, role, &[&own])
        };
        self.binding.enqueue(&member).unwrap();
    }

    fn start(&self, name: &str, role: &str) {
        self.enqueue(name, role, &[]);
        self.binding.activate_queued(name, name).unwrap();
    }

    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.dir.path().join(file), text).unwrap();
    }

    /// A worker that delivers `{name}.rs`.
    fn deliver(&self, name: &str) {
        self.write(&format!("{name}.rs"), "first");
        self.idle(name);
    }

    /// As many workers, which deliver one file each.
    fn fill(&self, count: usize) -> Vec<String> {
        let names = (10..10 + count).map(|index| format!("w{index}"));
        names
            .map(|name| {
                self.deliver(&name);
                format!("{name}.rs")
            })
            .collect()
    }

    /// Return a worker.
    fn give_back(&self, name: &str, pid: &str) {
        let scope = [format!("{name}.rs")];
        let returned = self.binding.prepare_return(name, "again", &scope, pid);
        returned.unwrap();
    }

    /// Return a worker, which delivers something else then.
    fn correct(&self, name: &str) {
        let pid = format!("{name}-again");
        self.give_back(name, &pid);
        self.write(&format!("{name}.rs"), "second");
        self.done(&pid);
    }

    /// End the check `pid` with a verdict on what is there now.
    fn judge(&self, pid: &str, passes: bool) {
        let artifacts = self.binding.artifacts(self.fs.as_ref()).unwrap();
        self.binding.record_artifacts(pid, artifacts).unwrap();
        let evidence = passes.then(|| "ok".to_owned());
        let done = self.binding.member_done(pid, Some(pid.into()), evidence);
        done.unwrap();
    }

    /// Add a verifier, which gives no evidence and reports no problem.
    fn silent(&self, pid: &str) {
        self.binding.enqueue(&member(pid, "verifier", &[])).unwrap();
        self.binding.activate_queued(pid, pid).unwrap();
        let artifacts = self.binding.artifacts(self.fs.as_ref()).unwrap();
        self.binding.record_artifacts(pid, artifacts).unwrap();
        let binding = &self.binding;
        let done = binding.member_reported(pid, Some(pid.into()), None, true, "");
        done.unwrap();
    }

    /// Add a check, which judges `files`, or everything without any.
    fn check(&self, name: &str, role: &str, files: &[&str], passes: bool) {
        self.binding.enqueue(&member(name, role, files)).unwrap();
        self.binding.activate_queued(name, name).unwrap();
        self.judge(name, passes);
    }

    /// Add a check again and start it.
    fn repeat(&self, name: &str, brief: &str, pid: &str) {
        let again = NewMember {
            brief: brief.into(),
            ..self.binding.assignment(name).unwrap()
        };
        self.binding.recheck(&again).unwrap();
        self.binding.activate_queued(name, pid).unwrap();
    }

    /// End `pid` without a result.
    fn fail(&self, pid: &str) {
        self.binding.member_done(pid, None, None).unwrap();
    }

    /// The model of `pid` has no quota left.
    fn exhaust(&self, pid: &str) {
        let pause = Pause::Quota(ExhaustedQuota {
            model: "some-model".into(),
            usage: QuotaUsage {
                used: Some("100%".into()),
                remaining: None,
            },
        });
        self.binding.pause(pid, &pause).unwrap();
    }

    /// The user takes control while `pid` works.
    fn take(&self, pid: &str) {
        let pause = self.binding.take_over(pid, self.fs.as_ref());
        self.binding.pause(pid, &pause).unwrap();
    }

    /// A check that cannot run, because the environment lacks something.
    fn block(&self, name: &str) {
        self.start(name, "verifier");
        let blocked = self.binding.member_environment_blocked(name, "no cargo");
        blocked.unwrap();
    }

    fn done(&self, pid: &str) {
        let done = self.binding.member_done(pid, Some(pid.into()), None);
        done.unwrap();
    }

    /// A worker that has delivered.
    fn idle(&self, name: &str) {
        self.start(name, "worker");
        self.done(name);
    }

    /// End `pid` in a client that starts no turn for the result.
    fn done_unread(&self, pid: &str) {
        let kept = self.binding.with_result(Some(ResultWaits::InRun));
        kept.member_done(pid, Some(pid.into()), None).unwrap();
    }

    fn context(id: &str) -> ToolDispatchContext {
        ToolDispatchContext {
            tool_use_id: Some(id.into()),
            ..ToolDispatchContext::default()
        }
    }

    fn post(&self, pid: &str, text: &str) {
        let (input, context) = (json!({ "text": text }), Self::context(text));
        let posted = self
            .binding
            .board(Some(pid), "swarm_post_message", &input, &context);
        posted.unwrap();
    }

    /// Use a request as `pid`, or as the coordinator without one.
    fn handoff(&self, pid: &str, input: &Value) {
        let pid = (!pid.is_empty()).then_some(pid);
        let context = Self::context(&input.to_string());
        self.binding.handoff(pid, input, &context).unwrap();
    }

    fn ask(&self, pid: &str, to: &str) {
        let input = json!({"action": "request", "to": to, "text": "Which port?"});
        self.handoff(pid, &input);
    }

    /// Give a request to somebody else.
    fn give(&self, request: &str, revision: u64, to: &str) {
        let mut input = step("request", request, revision);
        input["to"] = json!(to);
        self.handoff("", &input);
    }

    /// Start a called member, which gets its requests.
    fn wake(&self, name: &str, pid: &str) {
        self.binding.reserve(name, pid).unwrap();
        self.binding.requests_for(pid).unwrap().expect("requests");
    }

    /// Run called members until none is left. Each gives no answer and ends with
    /// `text`.
    fn run_called(&self, text: &str) {
        for run in 0..20 {
            let Some(name) = self.binding.ready_members().unwrap().pop() else {
                return;
            };
            let pid = format!("{name}-{run}");
            self.wake(&name, &pid);
            let checkpoint = Some(pid.clone());
            let ended = self
                .binding
                .member_reported(&pid, checkpoint, None, false, text);
            ended.unwrap();
        }
        panic!("members call each other for ever");
    }

    fn kill(&self, name: &str) {
        let input = json!({ "name": name });
        let killed = self.binding.manage("kill", &input, self.fs.as_ref());
        killed.unwrap();
    }

    fn stall(&self) -> Option<String> {
        let stalled = self.binding.stalled(&|_| false).unwrap();
        stalled.map(|stalled| stalled.reason)
    }

    fn status(&self) -> String {
        let status = self.store.collaborate(self.mode, "status").unwrap();
        status.message
    }

    /// Three members that each ask the next one and end. None of them takes what
    /// the next one says at its end for an answer.
    fn waiting_members(&self) {
        for name in ["a", "b", "c"] {
            self.start(name, "worker");
        }
        for (from, to) in [("a", "b"), ("b", "c"), ("c", "a")] {
            self.ask(from, to);
        }
        for name in ["a", "b", "c"] {
            self.done(name);
        }
        self.run_called("I wait for an answer.");
    }
}

/// One state in which a run stands still.
struct Case {
    name: &'static str,
    reach: fn(&Team),
    /// All of the reason, with the next step.
    reason: &'static str,
    /// Do what the reason says.
    act: fn(&Team),
}

const CASES: &[Case] = &[
    Case {
        name: "a member that was called starts with the next turn",
        reach: |run| {
            run.idle("a");
            run.start("b", "worker");
            run.post("b", "@a look");
            run.done("b");
        },
        reason: "Ready to start with the next turn: a (called by #3).",
        act: |run| drop(run.binding.reserve("a", "a-2").unwrap()),
    },
    Case {
        name: "a result that nobody has read",
        reach: |run| {
            run.start("a", "worker");
            run.done_unread("a");
        },
        reason: "Results that the coordinator has not read: a (pid a). The next step is for coordinator: read each one with pid_output(pid).",
        act: |run| run.binding.result_read("a").unwrap(),
    },
    Case {
        name: "a question that the coordinator has not read",
        reach: |run| {
            run.start("a", "worker");
            run.ask("a", "coordinator");
            run.done("a");
        },
        reason: "Open request R1 round 1 · a → coordinator · submitted · waiting: a · responsible: coordinator · next: reply or reject · The coordinator sees it in its next turn.",
        act: |run| run.handoff("", &step("reply", "R1", 1)),
    },
    Case {
        name: "a question that the coordinator has read and not answered",
        reach: |run| {
            run.start("a", "worker");
            run.ask("a", "coordinator");
            run.done("a");
            run.handoff("", &json!({"action": "pending"}));
        },
        reason: "Open request R1 round 1 · a → coordinator · pending · waiting: a · responsible: coordinator · next: reply or reject · The coordinator has read it and not answered it.",
        act: |run| run.handoff("", &step("reply", "R1", 1)),
    },
    Case {
        name: "a question that a member has read and not answered",
        reach: |run| {
            run.idle("b");
            run.start("a", "worker");
            run.ask("a", "b");
            run.done("a");
            run.run_called("");
        },
        reason: "Open request R1 round 1 · a → b · pending · waiting: a · responsible: coordinator · next: request another round, or take it with to=coordinator · It was reminded and ended again without an answer.",
        act: |run| run.handoff("", &step("request", "R1", 1)),
    },
    Case {
        name: "a question of the coordinator that a member needs an answer for",
        reach: |run| {
            run.idle("a");
            run.ask("", "a");
            run.wake("a", "a-2");
            run.ask("a-2", "coordinator");
            run.done("a-2");
        },
        reason: "Open request R2 round 1 · a → coordinator · submitted · waiting: a · responsible: coordinator · next: reply or reject · The coordinator sees it in its next turn.",
        act: |run| run.handoff("", &step("reply", "R2", 1)),
    },
    Case {
        name: "a chain of members that each need the next answer",
        reach: |run| {
            run.idle("b");
            run.idle("c");
            run.start("a", "worker");
            run.ask("a", "b");
            run.done("a");
            run.wake("b", "b-2");
            run.ask("b-2", "c");
            run.wake("c", "c-2");
            run.ask("c-2", "coordinator");
            run.done("c-2");
            run.done("b-2");
        },
        reason: "Open request R3 round 1 · c → coordinator · submitted · waiting: c · responsible: coordinator · next: reply or reject · The coordinator sees it in its next turn.",
        act: |run| run.handoff("", &step("reply", "R3", 1)),
    },
    Case {
        name: "a reminded member that asks the coordinator",
        reach: |run| {
            run.idle("b");
            run.start("a", "worker");
            run.ask("a", "b");
            run.done("a");
            run.wake("b", "b-2");
            run.done("b-2");
            run.wake("b", "b-3");
            run.ask("b-3", "coordinator");
            run.done("b-3");
        },
        reason: "Open request R2 round 1 · b → coordinator · submitted · waiting: b · responsible: coordinator · next: reply or reject · The coordinator sees it in its next turn.",
        act: |run| run.handoff("", &step("reply", "R2", 1)),
    },
    Case {
        name: "a circle of waiting members",
        reach: Team::waiting_members,
        reason: "Open request R1 round 1 · a → b · pending · waiting: a · responsible: coordinator · next: take it with to=coordinator · R1, R2, R3 wait for each other: a waits for b, b waits for c, c waits for a.",
        act: |run| run.give("R1", 1, "coordinator"),
    },
    Case {
        name: "a circle that another worker can open",
        reach: |run| {
            run.idle("d");
            run.waiting_members();
        },
        reason: "Open request R1 round 1 · a → b · pending · waiting: a · responsible: coordinator · next: give it to another worker with `to`, or take it with to=coordinator · R1, R2, R3 wait for each other: a waits for b, b waits for c, c waits for a.",
        act: |run| run.give("R1", 1, "d"),
    },
    Case {
        name: "a circle that somebody else waits for",
        reach: |run| {
            for name in ["a", "b", "x"] {
                run.start(name, "worker");
            }
            for (from, to) in [("x", "a"), ("a", "b"), ("b", "a")] {
                run.ask(from, to);
            }
            for name in ["x", "a", "b"] {
                run.done(name);
            }
            run.run_called("");
        },
        reason: "Open request R2 round 1 · a → b · pending · waiting: a · responsible: coordinator · next: give it to another worker with `to`, or take it with to=coordinator · R2, R3 wait for each other: a waits for b, b waits for a.",
        act: |run| run.give("R2", 1, "coordinator"),
    },
    Case {
        name: "a check that cannot run again before a request is answered",
        reach: |run| {
            run.idle("b");
            run.binding.enqueue(&member("check", "verifier", &[])).unwrap();
            run.binding.activate_queued("check", "check").unwrap();
            run.binding
                .member_environment_blocked("check", "no cargo")
                .unwrap();
            run.start("a", "worker");
            run.ask("a", "coordinator");
            run.done("a");
            run.handoff("", &json!({"action": "pending"}));
        },
        reason: "Open request R1 round 1 · a → coordinator · pending · waiting: a · responsible: coordinator · next: reply or reject · The coordinator has read it and not answered it.",
        act: |run| run.handoff("", &step("reply", "R1", 1)),
    },
    Case {
        name: "a check that could not run",
        reach: |run| run.block("check"),
        reason: "Check check could not run: no cargo. The next step is for coordinator: add the check check again.",
        act: |run| run.repeat("check", "Do it", "check-2"),
    },
    Case {
        name: "a member behind a retired one",
        reach: |run| {
            run.enqueue("a", "worker", &[]);
            run.enqueue("b", "worker", &["a"]);
            run.kill("a");
        },
        reason: "Member b is blocked by a (killed). The next step is for coordinator: kill b, and add its work under a new name if it is still needed.",
        act: |run| run.kill("b"),
    },
    Case {
        name: "no work",
        reach: |run| {
            run.idle("a");
            run.kill("a");
        },
        reason: "No worker has delivered a result. The next step is for coordinator: add a worker.",
        act: |run| run.start("b", "worker"),
    },
    Case {
        name: "no check",
        reach: |run| run.idle("a"),
        reason: "No verifier has approved the work yet. The next step is for coordinator: add a verifier.",
        act: |run| run.start("check", "verifier"),
    },
    Case {
        name: "a check without a verdict",
        reach: |run| {
            run.idle("a");
            run.start("check", "verifier");
            run.done("check");
        },
        reason: "Check check gave no evidence. The next step is for coordinator: add the check check again with a revised brief.",
        act: |run| run.repeat("check", "Do it again", "check-2"),
    },
    Case {
        name: "work that a check gave no evidence for and that comes back",
        reach: |run| {
            run.deliver("a");
            run.silent("first");
            run.correct("a");
            run.check("second", "verifier", &[], true);
            run.give_back("a", "a-3");
            run.write("a.rs", "first");
            run.done("a-3");
            run.repeat("second", "Do it", "second-2");
            run.judge("second-2", true);
        },
        reason: "The work is again as when check first gave no evidence. The next step is for coordinator: add the check first again.",
        act: |run| run.repeat("first", "Do it", "first-2"),
    },
    Case {
        name: "a check that found problems behind one that gave no evidence",
        reach: |run| {
            run.deliver("a");
            run.silent("check");
            run.check("critic", "reviewer", &["a.rs"], false);
        },
        reason: "Check critic found problems. The next step is for coordinator: return the work to its worker, then add the check critic again.",
        act: |run| {
            run.correct("a");
            run.repeat("critic", "Do it", "critic-2");
        },
    },
    Case {
        name: "a review of some of the files",
        reach: |run| {
            run.deliver("a");
            run.deliver("b");
            run.check("critic", "reviewer", &["a.rs"], true);
            run.check("check", "verifier", &[], true);
        },
        reason: "No reviewer has approved \"b.rs\". The next step is for coordinator: add a reviewer for these files.",
        act: |run| run.check("other", "reviewer", &["b.rs"], true),
    },
    Case {
        name: "a review of too few of many files",
        reach: |run| {
            run.fill(10);
            run.check("critic", "reviewer", &["w10.rs"], true);
            run.check("check", "verifier", &[], true);
        },
        reason: "No reviewer has approved all deliverables together yet. The next step is for coordinator: add a reviewer without files.",
        act: |run| {
            run.check("whole", "reviewer", &[], true);
            finish(run);
        },
    },
    Case {
        name: "a file that changed between two approvals",
        reach: |run| {
            run.deliver("a");
            run.check("critic", "reviewer", &[], true);
            run.check("check", "verifier", &[], true);
            run.write("a.rs", "second");
            run.repeat("critic", "Do it again", "critic-2");
            run.judge("critic-2", true);
        },
        reason: "The work is delivered but not finished. The next step is for coordinator: call swarm(action=finish).",
        act: finish_after_verifying_again,
    },
    Case {
        name: "a file that changed between two approvals of single files",
        reach: |run| {
            run.deliver("a");
            run.check("critic", "reviewer", &["a.rs"], true);
            run.check("check", "verifier", &[], true);
            run.write("a.rs", "second");
            run.repeat("critic", "Do it again", "critic-2");
            run.judge("critic-2", true);
        },
        reason: "The work is delivered but not finished. The next step is for coordinator: call swarm(action=finish).",
        act: finish_after_verifying_again,
    },
    Case {
        name: "a rejected file that changed before another reviewer approved it",
        reach: |run| {
            run.deliver("a");
            run.check("check", "verifier", &[], true);
            run.check("critic", "reviewer", &[], false);
            run.write("a.rs", "second");
            run.check("other", "reviewer", &[], true);
        },
        reason: "The work is delivered but not finished. The next step is for coordinator: call swarm(action=finish).",
        act: finish_after_verifying_again,
    },
    Case {
        name: "a second verifier, because the file changed after the first one",
        reach: |run| {
            run.deliver("a");
            run.check("first", "verifier", &[], true);
            run.check("critic", "reviewer", &[], false);
            run.write("a.rs", "second");
            run.check("other", "reviewer", &[], true);
            run.check("second", "verifier", &[], true);
        },
        reason: "The work is delivered but not finished. The next step is for coordinator: call swarm(action=finish).",
        act: finish,
    },
    Case {
        name: "findings that nobody looked at again",
        reach: |run| {
            run.deliver("a");
            run.check("critic", "reviewer", &["a.rs"], false);
            run.correct("a");
            run.check("check", "verifier", &[], true);
        },
        reason: "Check critic found problems and has not approved the work since. The next step is for coordinator: add the check critic again.",
        act: |run| run.repeat("critic", "Do it", "critic-2"),
    },
    Case {
        name: "work with problems that comes back",
        reach: |run| {
            run.deliver("a");
            run.check("first", "verifier", &[], false);
            run.correct("a");
            run.check("second", "verifier", &[], true);
            run.give_back("a", "a-3");
            run.write("a.rs", "first");
            run.done("a-3");
            run.repeat("second", "Do it", "second-2");
            run.judge("second-2", true);
        },
        reason: "What check first found problems in is there again. The next step is for coordinator: return the work to its worker, then add the check first again.",
        act: |run| {
            run.give_back("a", "a-4");
            run.write("a.rs", "third");
            run.done("a-4");
            run.repeat("first", "Do it", "first-2");
        },
    },
    Case {
        name: "a verifier that did not run again",
        reach: other_verifier_approves,
        reason: "Check first found problems and has not approved the work since. The next step is for coordinator: add the check first again.",
        act: |run| run.repeat("first", "Do it", "first-2"),
    },
    Case {
        name: "a failed worker beside a check that could not run",
        reach: |run| {
            run.block("check");
            run.start("a", "worker");
            run.fail("a");
        },
        reason: "Check check could not run: no cargo. The next step is for coordinator: add the check check again.",
        // The check waits for the worker, which can be returned now.
        act: |run| {
            let again = run.binding.assignment("check").unwrap();
            run.binding.recheck(&again).unwrap();
            assert!(run.stall().unwrap().ends_with("coordinator: return a."));
            run.give_back("a", "a-2");
        },
    },
    Case {
        name: "a failed worker beside one without quota",
        reach: |run| {
            run.start("a", "worker");
            run.exhaust("a");
            run.start("b", "worker");
            run.fail("b");
        },
        reason: "Worker b failed and holds its files until it is returned or retired. The next step is for coordinator: return b.",
        act: |run| run.give_back("b", "b-2"),
    },
    Case {
        name: "a result beside a worker that waits for one without quota",
        reach: |run| {
            run.idle("b");
            let holder = member("a", "worker", &["b.rs"]);
            run.binding.enqueue(&holder).unwrap();
            run.binding.activate_queued("a", "a").unwrap();
            run.start("c", "worker");
            run.exhaust("a");
            run.post("c", "@b look");
            run.done_unread("c");
        },
        reason: "Results that the coordinator has not read: c (pid c). The next step is for coordinator: read each one with pid_output(pid).",
        act: |run| {
            run.binding.result_read("c").unwrap();
            assert!(run.stall().unwrap().starts_with("The worker a is paused."));
        },
    },
    Case {
        name: "findings beside a check without quota",
        reach: |run| {
            run.deliver("a");
            for (name, role) in [("critic", "reviewer"), ("check", "verifier")] {
                run.binding.enqueue(&member(name, role, &[])).unwrap();
                run.binding.activate_queued(name, name).unwrap();
            }
            run.exhaust("check");
            run.judge("critic", false);
        },
        reason: "Check critic found problems. The next step is for coordinator: return the work to its worker, then add the check critic again.",
        act: |run| {
            run.correct("a");
            run.repeat("critic", "Do it", "critic-2");
        },
    },
    Case {
        name: "a worker behind a check without quota",
        reach: |run| {
            run.deliver("a");
            run.binding.enqueue(&member("critic", "reviewer", &[])).unwrap();
            run.binding.activate_queued("critic", "critic").unwrap();
            run.enqueue("polish", "worker", &["critic"]);
            run.exhaust("critic");
        },
        reason: "The reviewer critic is paused. The next step is for coordinator: add the check critic again once it can go on.",
        act: |run| run.repeat("critic", "Do it", "critic-2"),
    },
    Case {
        name: "a question beside a worker without quota",
        reach: |run| {
            run.start("a", "worker");
            run.exhaust("a");
            run.start("b", "worker");
            run.ask("b", "coordinator");
            run.done("b");
        },
        reason: "Open request R1 round 1 · b → coordinator · submitted · waiting: b · responsible: coordinator · next: reply or reject · The coordinator sees it in its next turn.",
        act: |run| run.handoff("", &step("reply", "R1", 1)),
    },
    Case {
        name: "findings on the work of a retired worker",
        reach: |run| {
            run.deliver("a");
            run.check("critic", "reviewer", &["a.rs"], false);
            run.kill("a");
        },
        reason: "Check critic found problems. The next step is for coordinator: add a worker to correct it, then add the check critic again.",
        act: |run| {
            run.binding.enqueue(&member("b", "worker", &["a.rs"])).unwrap();
            run.binding.activate_queued("b", "b").unwrap();
            run.done("b");
            run.repeat("critic", "Do it", "critic-2");
        },
    },
    Case {
        name: "no place for a verifier",
        reach: |run| drop(run.fill(32)),
        reason: "No verifier has approved the work yet. The next step is for coordinator: kill a member that is not needed any more, such as w10, whose files then need no approval, then add a verifier.",
        act: |run| {
            run.kill("w10");
            run.start("check", "verifier");
        },
    },
    Case {
        name: "no place for a verifier beside work that nobody approved",
        reach: |run| {
            let files = run.fill(31);
            let but_one: Vec<_> = files[1..].iter().map(String::as_str).collect();
            run.check("critic", "reviewer", &but_one, true);
        },
        reason: "No verifier has approved the work yet. The next step is for coordinator: kill a member that is not needed any more, such as w11, then add a verifier.",
        act: |run| {
            run.kill("w11");
            run.check("check", "verifier", &[], true);
        },
    },
    Case {
        name: "no place for a worker that corrects",
        reach: |run| {
            run.fill(31);
            run.write("a.rs", "first");
            run.check("critic", "reviewer", &["a.rs"], false);
        },
        reason: "Check critic found problems. The next step is for coordinator: kill a member that is not needed any more, such as w10, whose files then need no approval, then add a worker to correct it, then add the check critic again.",
        act: |run| {
            run.kill("w10");
            run.binding.enqueue(&member("b", "worker", &["a.rs"])).unwrap();
            run.binding.activate_queued("b", "b").unwrap();
            run.done("b");
            run.repeat("critic", "Do it", "critic-2");
        },
    },
    Case {
        name: "no place for another reviewer",
        reach: |run| {
            let files = run.fill(30);
            let but_one: Vec<_> = files[1..].iter().map(String::as_str).collect();
            run.check("critic", "reviewer", &but_one, true);
            run.check("check", "verifier", &[], true);
        },
        reason: "No reviewer has approved all deliverables together yet. The next step is for coordinator: kill a member that is not needed any more, such as w10, then add a reviewer without files.",
        act: |run| {
            run.kill("w10");
            run.check("whole", "reviewer", &[], true);
        },
    },
    Case {
        name: "no room for a verifier",
        reach: |run| {
            run.start("a", "worker");
            let result = Some("x".repeat(ROOM));
            let done = run.binding.member_done("a", Some("a".into()), result);
            done.unwrap();
            let check = member("check", "verifier", &[]);
            let refused = run.binding.enqueue(&check).unwrap_err();
            assert!(refused.contains("no room"), "{refused}");
        },
        reason: "No verifier has approved the work yet. The next step is for coordinator: tell the user that this run has no place for more work, and that only /swarm stop and a new run lead on.",
        act: |run| {
            for command in ["stop", "split the work"] {
                run.store.collaborate(run.mode, command).unwrap();
            }
        },
    },
    Case {
        name: "a worker without quota",
        reach: |run| {
            run.start("a", "worker");
            run.exhaust("a");
        },
        reason: "The worker a is paused. The next step is for coordinator: return a once it can go on.",
        act: |run| run.give_back("a", "a-2"),
    },
    Case {
        name: "a check without quota",
        reach: |run| {
            run.idle("a");
            run.start("check", "verifier");
            run.exhaust("check");
        },
        reason: "The verifier check is paused. The next step is for coordinator: add the check check again once it can go on.",
        act: |run| run.repeat("check", "Do it", "check-2"),
    },
    Case {
        name: "a worker that the user interrupted",
        reach: |run| {
            run.start("a", "worker");
            run.take("a");
        },
        reason: "The worker a stopped when the user took control and continues once the tools are returned, at the latest with the next turn.",
        act: |run| drop(run.binding.continue_member("a", "a-2").unwrap()),
    },
    Case {
        name: "work that everybody approved",
        reach: |run| {
            run.deliver("a");
            run.check("check", "verifier", &[], true);
        },
        reason: "The work is delivered but not finished. The next step is for coordinator: call swarm(action=finish).",
        act: finish,
    },
];

/// The same in Teamwork, where a check cannot be retired as long as it still needs
/// an answer and one reviewer has to approve everything.
const TEAMWORK: &[Case] = &[
    Case {
        name: "a file that changed between two approvals in Teamwork",
        reach: |run| {
            run.deliver("a");
            run.check("critic", "reviewer", &[], true);
            run.check("check", "verifier", &[], true);
            run.write("a.rs", "second");
            run.repeat("critic", "Do it again", "critic-2");
            run.judge("critic-2", true);
        },
        reason: "The work is delivered but not finished. The next step is for coordinator: call teamwork(action=finish).",
        act: finish_after_verifying_again,
    },
    Case {
        name: "a reviewer that takes no place in Teamwork",
        reach: |run| {
            run.deliver("a");
            run.deliver("b");
            run.check("critic", "reviewer", &["a.rs"], false);
            run.correct("a");
            for index in 10..42 {
                run.check(&format!("r{index}"), "reviewer", &["a.rs"], true);
            }
            run.check("check", "verifier", &[], true);
        },
        reason: "No reviewer has approved all deliverables together yet. The next step is for coordinator: kill a member that is not needed any more, such as r10, then add a reviewer without files.",
        act: |run| {
            run.kill("r10");
            run.check("whole", "reviewer", &[], true);
            finish(run);
        },
    },
    Case {
        name: "a review of some of the files in Teamwork",
        reach: |run| {
            run.deliver("a");
            run.deliver("b");
            run.check("critic", "reviewer", &["a.rs"], true);
            run.check("check", "verifier", &[], true);
        },
        reason: "No reviewer has approved all deliverables together yet. The next step is for coordinator: add a reviewer without files.",
        act: |run| {
            run.check("whole", "reviewer", &[], true);
            finish(run);
        },
    },
    Case {
        name: "a verifier that did not run again in Teamwork",
        reach: other_verifier_approves,
        reason: "Check first found problems and has not approved the work since. The next step is for coordinator: add the check first again.",
        act: |run| run.repeat("first", "Do it", "first-2"),
    },
    Case {
        name: "a check that can neither run again nor be retired",
        reach: |run| {
            run.deliver("a");
            let check = member("check", "verifier", &[]);
            run.binding.enqueue(&check).unwrap();
            run.binding.activate_queued("check", "check").unwrap();
            run.fail("check");
            for attempt in 0..64 {
                let pid = format!("check-{attempt}");
                run.repeat("check", "Do it", &pid);
                run.fail(&pid);
            }
        },
        reason: "Member check failed. The next step is for coordinator: return the work to its worker, then add a verifier with a new name and without files.",
        act: |run| {
            run.correct("a");
            run.binding.enqueue(&member("new", "verifier", &[])).unwrap();
        },
    },
];

/// Two verifiers of one file each. The one with findings did not run again.
fn other_verifier_approves(run: &Team) {
    run.deliver("a");
    run.deliver("b");
    run.check("first", "verifier", &["a.rs"], false);
    run.correct("a");
    run.check("second", "verifier", &["b.rs"], true);
}

fn finish(run: &Team) {
    let finished = run.binding.manage("finish", &json!({}), run.fs.as_ref());
    finished.unwrap();
}

/// `finish` reads the files, so it knows which approval is outdated.
fn finish_after_verifying_again(run: &Team) {
    let refused = run
        .binding
        .manage("finish", &json!({}), run.fs.as_ref())
        .unwrap_err();
    assert!(
        refused.contains("verifier check no longer holds"),
        "{refused}"
    );
    run.repeat("check", "Do it again", "check-2");
    run.judge("check-2", true);
    finish(run);
}

/// The notice, the status and the reminder say the same, the notice only once.
/// The step that they name changes the state.
#[test]
fn each_state_has_one_reason_and_a_step_that_works() {
    let swarm = CASES.iter().map(|case| (Mode::Swarm, case));
    let teamwork = TEAMWORK.iter().map(|case| (Mode::Teamwork, case));
    for (mode, case) in swarm.chain(teamwork) {
        let (name, reason) = (case.name, case.reason);
        let run = Team::new(mode);
        (case.reach)(&run);
        assert_eq!(run.stall().as_deref(), Some(reason), "{name}");
        let status = run.status();
        let line = format!("\nNobody is at work: {reason}");
        assert!(status.ends_with(&line), "{name}: {status}");
        let (reopened, reminder) = begin(&run.store);
        let told = format!(" Nobody is at work now: {} Act on that", json!(reason));
        // The turn itself starts whoever is ready.
        let starts = !run.binding.ready_members().unwrap().is_empty();
        assert_eq!(reminder.contains(&told), !starts, "{name}: {reminder}");
        assert_eq!(reminder.contains("Nobody is at work"), !starts, "{name}");
        assert_eq!(run.stall(), None, "{name}");
        assert_eq!(reopened.stalled(&|_| false).unwrap(), None, "{name}");

        (case.act)(&run);
        assert!(!run.status().contains(reason), "{name}: {}", run.status());
    }
}

/// Everything at once. Each step leaves the next reason.
#[test]
fn whoever_can_act_alone_comes_before_the_coordinator() {
    let run = Team::new(Mode::Swarm);
    run.waiting_members();
    run.start("caller", "worker");
    run.post("caller", "@coordinator which one?");
    run.done_unread("caller");
    run.enqueue("next", "worker", &[]);
    run.enqueue("gone", "worker", &[]);
    run.enqueue("behind", "worker", &["gone"]);
    run.kill("gone");
    let next = |expected: &str| {
        let reason = run.stall().unwrap();
        assert!(reason.starts_with(expected), "{expected}: {reason}");
    };
    next("Ready to start with the next turn: next.");
    run.binding.activate_queued("next", "next").unwrap();
    assert_eq!(run.stall(), None);
    run.done("next");
    next("Member behind is blocked by gone");
    run.kill("behind");
    next("Results that the coordinator has not read: caller (pid caller).");
    run.binding.result_read("caller").unwrap();
    next("Posts that call the coordinator and that it has not read: #5 from @caller. The next step is for coordinator: read the board with swarm_read_board.");
    assert_eq!(run.stall(), None);

    // Without the call, the circle is next.
    let run = Team::new(Mode::Swarm);
    run.waiting_members();
    let next = |expected: &str| {
        let reason = run.stall().unwrap();
        assert!(reason.contains(expected), "{expected}: {reason}");
    };
    next("R1, R2, R3 wait for each other");
    run.give("R1", 1, "coordinator");
    next("The coordinator has it now and has to answer it with reply.");
    run.handoff("", &step("reply", "R1", 2));
    next("Ready to start with the next turn: a.");
}

/// Finish goes without them, so neither is the reason why nobody works.
#[test]
fn optional_members_that_never_ran_are_not_in_the_way() {
    let run = Team::new(Mode::Swarm);
    run.deliver("a");
    run.enqueue("gone", "worker", &[]);
    for (name, depends_on) in [("failed", None), ("blocked", Some("gone"))] {
        let optional = NewMember {
            required: false,
            depends_on: depends_on.into_iter().map(str::to_owned).collect(),
            ..member(name, "worker", &[name])
        };
        run.binding.enqueue(&optional).unwrap();
    }
    run.kill("gone");
    for attempt in 0..3 {
        let pid = format!("failed-{attempt}");
        run.binding.activate_queued("failed", &pid).unwrap();
        run.binding.release_launch(&pid, "no model").unwrap();
    }
    for name in ["failed", "blocked"] {
        let member = run.binding.describe(name).unwrap();
        assert_eq!(member["status"], name, "{member}");
    }
    let missing = run.stall().unwrap();
    assert!(missing.contains("add a verifier"), "{missing}");
    run.check("check", "verifier", &[], true);
    let done = run.stall().unwrap();
    assert!(done.contains("finish"), "{done}");
    finish(&run);
}

/// The user interrupted the first member for the last time. The other one still
/// starts by itself.
#[test]
fn a_member_that_starts_comes_before_one_that_cannot_continue() {
    let run = Team::new(Mode::Swarm);
    run.block("check");
    run.start("a", "worker");
    run.take("a");
    for generation in 2..=64 {
        let pid = format!("a-{generation}");
        run.binding.continue_member("a", &pid).unwrap();
        run.take(&pid);
    }
    run.enqueue("b", "worker", &[]);
    let ready = "Ready to start with the next turn: b.";
    assert_eq!(run.stall().as_deref(), Some(ready));
    run.binding.activate_queued("b", "b").unwrap();
    run.done("b");
    // The check keeps the worker from being returned.
    let check = "Check check could not run: no cargo. The next step is for coordinator: add the check check again.";
    assert_eq!(run.stall().as_deref(), Some(check));
    run.kill("check");
    let spent = "The worker a stopped when the user took control and cannot continue: Member wake budget exhausted. The next step is for coordinator: return a.";
    assert_eq!(run.stall().as_deref(), Some(spent));
}

/// Only what the reason depends on brings another notice.
#[test]
fn a_changed_state_brings_another_notice_and_the_same_one_none() {
    let run = Team::new(Mode::Swarm);
    run.idle("helper");
    run.idle("other");
    run.start("asker", "worker");
    run.ask("asker", "helper");
    run.done("asker");
    run.run_called("");
    let first = run.stall().unwrap();
    assert!(first.contains("asker → helper"), "{first}");
    assert_eq!(run.stall(), None);
    // Reading alone changes nothing.
    run.handoff("", &json!({"action": "pending"}));
    assert_eq!(run.stall(), None);

    // Another recipient that says nothing either.
    run.give("R1", 1, "other");
    run.run_called("");
    let second = run.stall().unwrap();
    assert!(second.contains("asker → other"), "{second}");
    assert_eq!(run.stall(), None);

    // An answer that comes too late is kept, and the reason stays the same.
    run.handoff("helper", &step("reply", "R1", 1));
    assert_eq!(run.stall(), None);

    // The coordinator reads a question to itself, which is no event.
    let run = Team::new(Mode::Swarm);
    run.start("asker", "worker");
    run.ask("asker", "coordinator");
    run.done("asker");
    assert!(run.stall().unwrap().contains("sees it in its next turn"));
    run.handoff("", &json!({"action": "pending"}));
    assert!(run
        .stall()
        .unwrap()
        .contains("has read it and not answered"));
    assert_eq!(run.stall(), None);

    // More unread results, and then fewer.
    let run = Team::new(Mode::Swarm);
    for name in ["a", "b", "c", "d", "e"] {
        run.start(name, "worker");
    }
    for name in ["a", "b", "c", "d", "e"] {
        run.done_unread(name);
    }
    let all = run.stall().unwrap();
    assert!(
        all.contains("a (pid a), b (pid b), c (pid c) and 2 more."),
        "{all}"
    );
    assert_eq!(run.stall(), None);
    run.binding.result_read("e").unwrap();
    assert!(run.stall().unwrap().contains(" and 1 more."));
    assert_eq!(run.stall(), None);
}

/// A long reason is cut, and the next step is not.
#[test]
fn the_step_follows_a_long_reason() {
    let run = Team::new(Mode::Swarm);
    run.start("check", "verifier");
    let detail = "missing tool ".repeat(200);
    let blocked = run.binding.member_environment_blocked("check", &detail);
    blocked.unwrap();
    let reason = run.stall().unwrap();
    let step = "… The next step is for coordinator: add the check check again.";
    assert!(reason.ends_with(step), "{reason}");
    assert!(reason.len() < 500, "{}", reason.len());
}

/// The text of a member stands beside the words of the host, so nothing in it can
/// be hidden or turn them around.
#[test]
fn a_reason_shows_hidden_characters() {
    let run = Team::new(Mode::Swarm);
    run.start("check", "verifier");
    let detail = "no \u{202e}ograc\u{200b}";
    let blocked = run.binding.member_environment_blocked("check", detail);
    blocked.unwrap();
    let shown = r"could not run: no \u{202e}ograc\u{200b}.";
    let stalled = run.binding.stalled(&|_| false).unwrap().unwrap();
    assert!(stalled.notice().contains(shown), "{}", stalled.notice());
    assert!(run.status().contains(shown), "{}", run.status());
}

/// A result in the queue of the session starts a turn by itself. That turn tells
/// the coordinator, because it gets the result only after the reminder.
#[test]
fn a_result_that_waits_for_its_turn_is_no_stall_in_the_status() {
    let run = Team::new(Mode::Swarm);
    run.start("a", "worker");
    let queued = run.binding.with_result(Some(ResultWaits::InQueue));
    queued.member_done("a", Some("a".into()), None).unwrap();
    let reason = "No verifier has approved the work yet.";
    let status = run.status();
    assert!(!status.contains("Nobody is at work"), "{status}");
    let (_, reminder) = begin(&run.store);
    assert!(reminder.contains(reason), "{reminder}");
    run.binding.result_read("a").unwrap();
    let status = run.status();
    assert!(status.contains(reason), "{status}");
}

/// How a run of a member ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// A worker delivers, or a check approves.
    Good,
    /// A check has findings.
    Findings,
    Failed,
    Quota,
    TakenOver,
    NoEnvironment,
    /// A worker asks this one and delivers.
    Asks(&'static str),
    /// A worker delivers its files as they were at the beginning.
    Restores,
    /// A worker delivers. It gets new work, and three launches for that fail.
    Lost,
}

const WORKER_ENDS: &[End] = &[
    End::Good,
    End::Failed,
    End::Quota,
    End::TakenOver,
    End::Asks("coordinator"),
    End::Asks("a"),
    End::Asks("b"),
    End::Restores,
    End::Lost,
];
const CHECK_ENDS: &[End] = &[
    End::Good,
    End::Findings,
    End::Failed,
    End::Quota,
    End::TakenOver,
    End::NoEnvironment,
];

/// What happens to a small run before it stands still.
#[derive(Debug, Clone, Copy)]
enum Event {
    /// The member is added or runs again, and ends like this.
    Run(&'static str, End),
    Kill(&'static str),
}

/// The members, with their files. The second worker depends on the first one. The
/// reviewer does not see everything, so that more reviews are needed.
const MEMBERS: [(&str, &str, &[&str]); 4] = [
    ("a", "worker", &["a.rs"]),
    ("b", "worker", &["b.rs"]),
    ("critic", "reviewer", &["a.rs"]),
    ("check", "verifier", &[]),
];

/// What is in the files before the run.
const FIRST: &str = "first";

/// The saved run and the files of the workers.
type Place = (Vec<u8>, [Option<String>; 2]);

/// Reaches many states of a small run. From each one, the coordinator only does
/// what the stall names.
struct Walk {
    team: Team,
    calls: usize,
    /// States from which the named steps led to the end of the run.
    known: BTreeSet<String>,
    seen: BTreeSet<String>,
    /// How often [`End::Lost`] was reached. A run can refuse its request.
    lost: usize,
}

impl Walk {
    fn run(&self) -> Value {
        let saved: Value = serde_json::from_slice(&self.save().0).unwrap();
        saved["collaboration"].clone()
    }

    fn save(&self) -> Place {
        let dir = self.team.dir.path();
        let files = ["a.rs", "b.rs"].map(|file| std::fs::read_to_string(dir.join(file)).ok());
        let run = self.team.fs.run.lock().unwrap().clone();
        (run.unwrap(), files)
    }

    fn restore(&self, (run, files): &Place) {
        *self.team.fs.run.lock().unwrap() = Some(run.clone());
        for (file, text) in ["a.rs", "b.rs"].iter().zip(files) {
            match text {
                Some(text) => self.team.write(file, text),
                None => drop(std::fs::remove_file(self.team.dir.path().join(file))),
            }
        }
    }

    /// What decides how the run goes on, without the names of the agents.
    fn state(&self) -> String {
        let (run, fs) = (self.run(), self.team.fs.as_ref());
        let members = run["members"].as_object().unwrap().iter();
        let members = members.map(|(name, m)| {
            json!([
                name,
                m["status"],
                m["work"]["new"],
                m["held"].is_null(),
                m["evidence"].is_null(),
                m["findings"]["ended"],
                m["pause"]["cause"],
                m["revision"] == run["revision"],
                m["depends_on"],
                m["lost_launches"],
                m["artifacts"]["files"].as_object().map(|files| {
                    let checked = serde_json::from_value(m["artifacts"].clone()).unwrap();
                    let outdated = self.team.binding.compare_check(&checked, fs).err();
                    (files.keys().collect::<Vec<_>>(), outdated)
                }),
            ])
        });
        let members: Vec<_> = members.collect();
        let requests = run["requests"]["list"].as_array().cloned();
        let requests = requests.unwrap_or_default().into_iter().map(|r| {
            json!([
                r["from"],
                r["to"],
                r["state"],
                r["round"],
                r["seen"].is_null()
            ])
        });
        let requests: Vec<_> = requests.collect();
        let findings = members.iter().any(|m| !m[5].is_null());
        let files = findings.then(|| self.save().1);
        json!([members, requests, files]).to_string()
    }

    fn member(&self, name: &str) -> Value {
        self.run()["members"][name].clone()
    }

    fn pid(&mut self, name: &str) -> String {
        self.calls += 1;
        format!("{name}-{}", self.calls)
    }

    fn ready(&self) -> Vec<String> {
        self.team.binding.ready_members().unwrap()
    }

    /// Start a member that can start now, as a turn does.
    fn start(&mut self, name: &str) {
        let pid = self.pid(name);
        let binding = &self.team.binding;
        match self.member(name)["status"].as_str().unwrap() {
            "queued" => binding.activate_queued(name, &pid).unwrap(),
            "waiting" => drop(binding.reserve(name, &pid).unwrap()),
            "paused" => drop(binding.continue_member(name, &pid).unwrap()),
            status => panic!("{name} is {status}"),
        }
        self.look(name, &pid);
    }

    /// What a member sees at its start.
    fn look(&self, name: &str, pid: &str) {
        let binding = &self.team.binding;
        if self.member(name)["role"] == "worker" {
            binding
                .record_before(pid, None, self.team.fs.as_ref())
                .unwrap();
            binding.requests_for(pid).unwrap();
        } else {
            let artifacts = binding.artifacts(self.team.fs.as_ref()).unwrap();
            binding.record_artifacts(pid, artifacts).unwrap();
        }
    }

    fn add(&mut self, name: &str, role: &str, files: &[&str]) -> Result<(), String> {
        let files = files.iter().map(ToString::to_string).collect();
        let depends_on = if name == "b" && self.run()["members"]["a"].is_object() {
            vec!["a".to_owned()]
        } else {
            Vec::new()
        };
        let new = NewMember {
            files,
            depends_on,
            ..member(name, role, &[])
        };
        self.team.binding.enqueue(&new)
    }

    fn give_back(&mut self, name: &str) -> Result<(), String> {
        let files = self.team.binding.assignment(name)?.files;
        let pid = self.pid(name);
        self.team
            .binding
            .prepare_return(name, "again", &files, &pid)?;
        self.look(name, &pid);
        Ok(())
    }

    fn repeat(&mut self, name: &str, revised: bool) -> Result<(), String> {
        let mut again = self.team.binding.assignment(name)?;
        if revised {
            self.calls += 1;
            again.brief = format!("Do it {}", self.calls);
        }
        self.team.binding.recheck(&again)
    }

    fn handoff(&mut self, pid: &str, mut input: Value) -> Result<Handoff, String> {
        self.calls += 1;
        input["text"] = json!(format!("Text {}", self.calls));
        let pid = (!pid.is_empty()).then_some(pid);
        let context = Team::context(&format!("call-{}", self.calls));
        self.team.binding.handoff(pid, &input, &context)
    }

    /// The open requests, as `pid` sees them.
    fn pending(&mut self, pid: &str) -> Vec<Value> {
        let page = self.handoff(pid, json!({"action": "pending"})).unwrap();
        let Handoff::Page(page) = page else {
            panic!("no page")
        };
        let page: Value = serde_json::from_str(&page).unwrap();
        page["requests"].as_array().unwrap().clone()
    }

    /// The worker `name` changes its files and delivers them.
    fn deliver(&mut self, name: &str, pid: &str) {
        for file in self.team.binding.assignment(name).unwrap().files {
            self.calls += 1;
            self.team.write(&file, &format!("text {}", self.calls));
        }
        self.team.done(pid);
    }

    /// End the present run of `name`. False if it cannot end like this.
    fn end(&mut self, name: &str, how: End) -> bool {
        let member = self.member(name);
        let pid = member["agent_id"].as_str().unwrap().to_owned();
        let worker = member["role"] == "worker";
        match how {
            End::Asks(to) => {
                let ask = json!({"action": "request", "to": to});
                if self.handoff(&pid, ask).is_err() {
                    return false;
                }
                self.deliver(name, &pid);
            }
            End::Restores => {
                for file in self.team.binding.assignment(name).unwrap().files {
                    self.team.write(&file, FIRST);
                }
                self.team.done(&pid);
            }
            End::Lost => {
                self.deliver(name, &pid);
                let ask = json!({"action": "request", "to": name});
                if self.handoff("", ask).is_err() {
                    return false;
                }
                for _ in 0..3 {
                    let pid = self.pid(name);
                    if self.team.binding.reserve(name, &pid).is_err() {
                        return false;
                    }
                    self.team.binding.release_launch(&pid, "none").unwrap();
                }
                self.lost += 1;
            }
            End::Good if worker => {
                for request in self.pending(&pid) {
                    let you = request["you"].as_str().unwrap();
                    let action = ["reply", "resolve"].iter().find(|a| you.starts_with(**a));
                    if let Some(action) = action {
                        let step = json!({"action": action, "request_id": request["request_id"],
                            "revision": request["revision"]});
                        self.handoff(&pid, step).unwrap();
                    }
                }
                self.deliver(name, &pid);
            }
            End::Good | End::Findings => {
                let evidence = (how == End::Good).then(|| "ok".to_owned());
                let done = self
                    .team
                    .binding
                    .member_done(&pid, Some(pid.clone()), evidence);
                done.unwrap();
            }
            End::Failed => self.team.fail(&pid),
            End::Quota => self.team.exhaust(&pid),
            End::TakenOver => self.team.take(&pid),
            End::NoEnvironment => {
                let blocked = self.team.binding.member_environment_blocked(&pid, "none");
                blocked.unwrap();
            }
        }
        true
    }

    /// False if the run refuses this.
    fn happens(&mut self, event: Event) -> bool {
        let (name, how) = match event {
            Event::Run(name, how) => (name, how),
            Event::Kill(name) => {
                let input = json!({ "name": name });
                let killed = self
                    .team
                    .binding
                    .manage("kill", &input, self.team.fs.as_ref());
                return killed.is_ok();
            }
        };
        let (_, role, files) = MEMBERS.into_iter().find(|m| m.0 == name).unwrap();
        let known = self.member(name).is_object();
        let begun = if !known {
            self.add(name, role, files)
        } else if role == "worker" {
            self.give_back(name)
        } else {
            self.repeat(name, true)
        };
        if begun.is_err() {
            return false;
        }
        if self.member(name)["status"] != "working" {
            if !self.ready().iter().any(|ready| ready == name) {
                // It stays in the queue.
                return how == End::Good;
            }
            self.start(name);
        }
        self.end(name, how)
    }

    /// Everybody who can work does so and succeeds.
    fn work(&mut self) {
        loop {
            let run = self.run();
            let mut members = run["members"].as_object().unwrap().iter();
            if let Some((name, _)) = members.find(|(_, m)| m["status"] == "working") {
                assert!(self.end(name, End::Good));
            } else if let Some(name) = self.ready().first() {
                self.start(name);
            } else {
                return;
            }
        }
    }

    /// Do what `text` names after the events in `case`. Returns whether the run is
    /// finished.
    fn act(&mut self, case: &str, text: &str) -> bool {
        if let Some(request) = text.strip_prefix("Open request ") {
            self.settle(request.split(' ').next().unwrap());
            return false;
        }
        let (reason, steps) = text
            .split_once(" The next step is for coordinator: ")
            .unwrap_or_else(|| panic!("{case}: no step: {text}"));
        let steps = steps.strip_suffix('.').unwrap();
        if steps == format!("call {}(action=finish)", self.team.mode.tool()) {
            let files = self.team.fs.as_ref();
            let finished = self.team.binding.manage("finish", &json!({}), files);
            finished.unwrap_or_else(|error| panic!("{case}: {error}"));
            return true;
        }
        let steps = steps.replace(", and add", ", then add");
        for step in steps.split(", then ") {
            self.take(reason, step)
                .unwrap_or_else(|error| panic!("{case}: {text}\n{step}: {error}"));
            // The next step can need the result of this one.
            if step.starts_with("return the work") || step.starts_with("add a worker") {
                self.work();
            }
        }
        false
    }

    /// Do one step of the coordinator.
    fn take(&mut self, reason: &str, step: &str) -> Result<(), String> {
        let step = step.split(", because").next().unwrap();
        let step = step.trim_end_matches(" once it can go on");
        if let Some(name) = step.strip_prefix("kill ") {
            let input = json!({ "name": name });
            let killed = self
                .team
                .binding
                .manage("kill", &input, self.team.fs.as_ref());
            return killed.map(drop);
        }
        if let Some(check) = step.strip_prefix("add the check ") {
            let (name, how) = check.split_once(" again").unwrap();
            return self.repeat(name, how == " with a revised brief");
        }
        // Whom the reason is about.
        let mut named = reason.split(' ').skip(1);
        let named = named.find(|word| self.member(word.trim_end_matches('.')).is_object());
        let named = named.map(|word| self.team.binding.assignment(word.trim_end_matches('.')));
        let named = named.transpose()?;
        if step == "return the work to its worker" {
            let files = named.unwrap().files;
            let run = self.run();
            let members = run["members"].as_object().unwrap().iter();
            let judged = |m: &Value| {
                let own = m["files"][0].as_str().unwrap_or_default();
                m["role"] == "worker"
                    && m["status"] == "waiting"
                    && (files.is_empty() || files.iter().any(|file| file == own))
            };
            let workers: Vec<_> = members.filter(|(_, m)| judged(m)).collect();
            if workers.is_empty() {
                return Err("nobody to return".into());
            }
            for (name, _) in workers {
                self.give_back(name)?;
                self.work();
            }
            return Ok(());
        }
        if let Some(name) = step.strip_prefix("return ") {
            return self.give_back(name);
        }
        self.calls += 1;
        let new = format!("new-{}", self.calls);
        let of = |named: Option<NewMember>| named.map_or_else(Vec::new, |m| m.files);
        let (role, files) = match step {
            "add its work under a new name if it is still needed" => {
                let member = named.unwrap();
                (member.role, member.files)
            }
            "add a worker to correct it" => ("worker".into(), of(named)),
            "add a worker" => ("worker".into(), vec!["a.rs".into()]),
            "add a verifier" => ("verifier".into(), Vec::new()),
            "add a reviewer without files" => ("reviewer".into(), Vec::new()),
            "add a reviewer for these files" => {
                let files = ["a.rs", "b.rs"];
                let files = files.iter().filter(|file| reason.contains(**file));
                ("reviewer".into(), files.map(ToString::to_string).collect())
            }
            _ => {
                let role = step
                    .strip_prefix("add a ")
                    .unwrap_or_else(|| panic!("{step}"));
                let role = role.strip_suffix(" with a new name and without files");
                (role.expect(step).to_owned(), Vec::new())
            }
        };
        let files: Vec<_> = files.iter().map(String::as_str).collect();
        self.add(&new, &role, &files)
    }

    /// The coordinator does the first thing that it can do about a request.
    fn settle(&mut self, id: &str) {
        let requests = self.pending("");
        let request = requests.iter().find(|r| r["request_id"] == id);
        let request = request.unwrap_or_else(|| panic!("no {id}"));
        assert_eq!(request["responsible"], "coordinator", "{request}");
        let you = request["you"].as_str().unwrap();
        let step = you.split(", or ").next().unwrap();
        if let Some(name) = step.strip_prefix("return ") {
            let end = name.find([',', ' ']).unwrap_or(name.len());
            return self.give_back(&name[..end]).unwrap();
        }
        if step.starts_with("add the check") {
            return self.take("", step.split(',').next().unwrap()).unwrap();
        }
        let mut input =
            json!({"action": "request", "request_id": id, "revision": request["revision"]});
        match step {
            "reply or reject" | "reply" => input["action"] = json!("reply"),
            "resolve" => input["action"] = json!("resolve"),
            "request another round" => {}
            "take it with to=coordinator" => input["to"] = json!("coordinator"),
            "give it to another worker with `to`" => {
                let run = self.run();
                let mut names = run["members"].as_object().unwrap().keys();
                let taken = names.any(|name| {
                    input["to"] = json!(name);
                    request["to"] != *name && self.handoff("", input.clone()).is_ok()
                });
                assert!(taken, "nobody takes {request}");
                return;
            }
            _ => panic!("{step}"),
        }
        self.handoff("", input).unwrap();
    }

    /// Do what each stall names, until the run is finished.
    fn go_on(&mut self, case: &str) {
        let mut path = Vec::new();
        loop {
            self.work();
            let state = self.state();
            if self.known.contains(&state) {
                break;
            }
            let status = self.team.status();
            let text = status.split_once("\nNobody is at work: ");
            let text = text.unwrap_or_else(|| panic!("{case}: {status}")).1;
            assert!(!path.contains(&state), "{case}: it goes on for ever");
            path.push(state);
            if self.act(case, text) {
                break;
            }
        }
        self.known.extend(path);
    }

    /// Let `depth` more events happen in every order.
    fn explore(&mut self, case: &str, depth: usize) {
        let here = self.save();
        // Fewer events from the same state lead nowhere else.
        if !self.seen.insert(format!("{depth} {}", self.state())) {
            return;
        }
        if !case.is_empty() {
            self.go_on(case);
        }
        if depth == 0 {
            return;
        }
        for (name, role, _) in MEMBERS {
            let ends = if role == "worker" {
                WORKER_ENDS
            } else {
                CHECK_ENDS
            };
            let runs = ends.iter().map(|how| Event::Run(name, *how));
            for event in runs.chain([Event::Kill(name)]) {
                self.restore(&here);
                if self.happens(event) {
                    self.explore(&format!("{case} {event:?}"), depth - 1);
                }
            }
        }
    }
}

/// From each state that two events reach, at the beginning and after the work, the
/// run finishes if the coordinator does nothing but what the stall names, and no
/// step is refused.
fn the_named_steps_finish(mode: Mode) {
    let mut walk = Walk {
        team: Team::new(mode),
        calls: 0,
        known: BTreeSet::new(),
        seen: BTreeSet::new(),
        lost: 0,
    };
    for file in ["a.rs", "b.rs"] {
        walk.team.write(file, FIRST);
    }
    let begin = walk.save();
    walk.explore("", 2);
    walk.restore(&begin);
    for name in ["a", "b"] {
        assert!(walk.happens(Event::Run(name, End::Good)));
    }
    walk.explore("After the work:", 2);
    assert!(walk.lost > 0, "no launch failed three times");
}

#[test]
fn the_named_steps_finish_a_swarm() {
    the_named_steps_finish(Mode::Swarm);
}

#[test]
fn the_named_steps_finish_teamwork() {
    the_named_steps_finish(Mode::Teamwork);
}

#[test]
fn channel_stall_identifies_stalled_channel_while_other_channel_works() {
    let run = Team::new(Mode::Swarm);
    run.binding
        .enqueue_in(&member("ann", "worker", &["a.rs"]), Some("design"))
        .unwrap_err();
    // Create both channels first, then add ann in #design and bob in #impl.
    run.binding
        .board(
            None,
            "swarm_channel",
            &json!({"action": "create", "name": "design", "topic": "design"}),
            &Team::context("c1"),
        )
        .unwrap();
    run.binding
        .board(
            None,
            "swarm_channel",
            &json!({"action": "create", "name": "impl", "topic": "impl"}),
            &Team::context("c2"),
        )
        .unwrap();
    run.binding
        .enqueue_in(&member("ann", "worker", &["a.rs"]), Some("design"))
        .unwrap();
    run.binding.activate_queued("ann", "ann").unwrap();
    run.binding
        .enqueue_in(&member("bob", "worker", &["b.rs"]), Some("impl"))
        .unwrap();
    run.binding.activate_queued("bob", "bob").unwrap();

    // Case 1: ann fails in #design while bob keeps working in #impl.
    run.binding
        .board(
            None,
            "swarm_post_message",
            &json!({"text": "@ann update API", "channel": "design"}),
            &Team::context("p1"),
        )
        .unwrap();
    run.fail("ann");

    let status = run.status();
    assert!(
        status.contains("Channel stalled: Channel #design") && status.contains("ann"),
        "{status}"
    );
    let stalled = run
        .stall()
        .expect("channel stall should fire while bob works");
    assert!(
        stalled.contains("#design") && stalled.contains("ann"),
        "{stalled}"
    );
    // Identical channel stall state emits only once.
    assert_eq!(run.stall(), None);

    // Once #design recovers / progresses (bob or coordinator acts -> kill/return ann), stall clears
    // and then another channel stall (unread @coordinator call in #design) triggers freshly.
    run.kill("ann");
    assert_eq!(run.stall(), None);

    run.binding
        .board(
            Some("bob"),
            "swarm_post_message",
            &json!({"text": "@coordinator check #design", "channel": "design"}),
            &Team::context("p2"),
        )
        .unwrap();
    let call_stall = run.stall().expect("unread coordinator call in #design");
    assert!(
        call_stall.contains("#design")
            && call_stall.contains("coordinator")
            && call_stall.contains("read the board with swarm_read_board")
            && !call_stall.contains("channel="),
        "{call_stall}"
    );
    assert_eq!(run.stall(), None);
}
