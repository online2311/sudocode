//! The durable record of a run, one event per line, beside the transcript.
//!
//! The task snapshot is the only authority. An event is written first and the
//! snapshot that refers to it second, under the session's write lock. An event
//! without such a reference was interrupted in between and has no effect.
use super::{Binding, Run, TaskStore};
use crate::fs_backend::{FsBackend, RecordLog, RecordLogMode};
use crate::ToolDispatchContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use uuid::Uuid;

const LOST: &str = "The run record lost events that this session refers to, so the board of this run cannot be used any more. The user has to stop the run with /swarm stop and start a new one with /swarm <task>.";
const LATE: &str = "The run record does not show its last events yet. Try again once. If that fails too, the record lost events that this session refers to. The user then has to stop the run with /swarm stop and start a new one with /swarm <task>.";
/// How long to wait for the next event of a replicated log, which can lag
/// behind its own last append.
const LAG: Duration = Duration::from_secs(1);
const PAUSE: Duration = Duration::from_millis(20);

/// How far this process has checked the records that need several reads. The name
/// of a record is unique.
static CHECKED: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

fn failed(action: &str, error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::NotFound => format!("{LATE} ({error})"),
        io::ErrorKind::InvalidData => format!("{LOST} ({error})"),
        _ => format!("Cannot {action} the run record: {error}"),
    }
}

/// The records of all runs of a session.
pub(crate) fn directory(transcript: &Path) -> PathBuf {
    transcript.with_extension("runs")
}

impl Binding {
    /// Where the session of this run is saved, which can be anywhere.
    pub fn saved_in(&self) -> Result<Vec<PathBuf>, String> {
        crate::subagent_completion::session_storage(
            self.store.collaboration_fs(),
            self.store.transcript(),
            self.store.collaboration_sid(),
        )
    }
}

/// The tool call that an event comes from. Some providers number the calls of
/// each response from zero, so a call ID is unique only within its message.
pub(super) struct Call<'a> {
    message: Option<&'a str>,
    id: &'a str,
}

impl<'a> Call<'a> {
    pub(super) fn of(ctx: &'a ToolDispatchContext) -> Result<Self, String> {
        let message = ctx.parent_assistant_message.as_ref();
        Ok(Self {
            message: message
                .and_then(|message| message.history.as_ref())
                .map(|identity| identity.id.as_str()),
            id: ctx.tool_use_id.as_deref().ok_or("Missing board call ID")?,
        })
    }
}

impl<'a> Call<'a> {
    /// What the runtime does by itself. `id` has to be the same if it repeats.
    pub(super) const fn of_runtime(id: &'a str) -> Self {
        Self { message: None, id }
    }
}

impl Call<'_> {
    /// Tells this call of `actor` from all others, whatever it says.
    pub(super) fn key(&self, run: Uuid, actor: &str) -> String {
        short_digest(&json!([run, actor, self.message, self.id]))
    }
}

pub(super) fn short_digest(content: &Value) -> String {
    let mut digest = format!("{:x}", Sha256::digest(content.to_string().as_bytes()));
    digest.truncate(32);
    digest
}

/// Something that happened in a run. `kind` says how to read `body`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Event {
    /// The same call with the same content always gives the same ID.
    #[serde(rename = "event_id")]
    pub id: String,
    pub run_id: Uuid,
    pub spec_revision: usize,
    pub actor: String,
    pub generation: u32,
    pub kind: String,
    pub body: Value,
}

impl Event {
    fn same_content(&self, other: &Self) -> bool {
        self.actor == other.actor && self.kind == other.kind && self.body == other.body
    }
}

/// How the snapshot refers to an event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EventRef {
    #[serde(rename = "event_id")]
    pub id: String,
    /// The event is behind this position of the record log.
    from: u64,
}

/// What the snapshot knows about the record.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Record {
    /// The file in [`directory`]. The first event creates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    /// The position behind the last event that a snapshot refers to.
    end: u64,
    /// Events of the current state change, which `save` writes.
    #[serde(skip)]
    unsaved: Vec<Event>,
}

impl Run {
    /// Describe what `actor` did in `call`. Look the ID up in the state before
    /// [`Record::append`], because a call can be repeated.
    pub(super) fn event(&self, actor: &str, call: &Call<'_>, kind: &str, body: Value) -> Event {
        let identity = json!([self.id, actor, call.message, call.id, kind, body]);
        Event {
            id: short_digest(&identity),
            run_id: self.id,
            spec_revision: self.specs.len(),
            actor: actor.to_owned(),
            generation: self.members.get(actor).map_or(0, |m| m.generation),
            kind: kind.to_owned(),
            body,
        }
    }

    /// Write the events of this state change. The caller holds the session's
    /// write lock and saves the snapshot next.
    pub(crate) fn save_events(
        &mut self,
        fs: &dyn FsBackend,
        transcript: &Path,
    ) -> Result<(), String> {
        self.record.save(fs, transcript, self.id)
    }
}

impl Record {
    /// Add an event to the current state change. The change stores the returned
    /// reference, so `Binding::update` commits both or neither.
    pub(super) fn append(&mut self, event: Event) -> EventRef {
        let reference = EventRef {
            id: event.id.clone(),
            from: self.end,
        };
        self.unsaved.push(event);
        reference
    }

    fn save(&mut self, fs: &dyn FsBackend, transcript: &Path, run: Uuid) -> Result<(), String> {
        let events = std::mem::take(&mut self.unsaved);
        if events.is_empty() {
            return Ok(());
        }
        let log = if let Some(file) = &self.file {
            open(fs, transcript, file, RecordLogMode::Existing)?
        } else {
            // A new name each time. An interrupted commit can leave a file that
            // no snapshot refers to.
            let file = format!("{run}-{}.jsonl", Uuid::new_v4().simple());
            fs.create_dir_all(&directory(transcript).to_string_lossy())
                .map_err(|error| format!("Cannot create the run record: {error}"))?;
            let log = open(fs, transcript, &file, RecordLogMode::CreateNew)?;
            self.file = Some(file);
            log
        };
        for event in events {
            let mut line = serde_json::to_vec(&event).map_err(|error| error.to_string())?;
            line.push(b'\n');
            let end = log.append(&line).map_err(|error| failed("write", &error))?;
            if end <= self.end {
                return Err(LOST.into());
            }
            self.end = end;
        }
        Ok(())
    }

    /// The events that `references` name, in their order, and how many reads of
    /// the log returned any.
    fn read(
        &self,
        fs: &dyn FsBackend,
        transcript: &Path,
        references: &[&EventRef],
    ) -> Result<(Vec<Event>, usize), String> {
        let Some(mut cursor) = references.iter().map(|reference| reference.from).min() else {
            return Ok((Vec::new(), 0));
        };
        let file = self.file.as_deref().ok_or("The run has no record")?;
        let log = open(fs, transcript, file, RecordLogMode::Existing)?;
        let mut found: BTreeMap<&str, Option<Event>> = references
            .iter()
            .map(|reference| (reference.id.as_str(), None))
            .collect();
        let mut reads = 0;
        let mut deadline = Instant::now() + LAG;
        while cursor < self.end {
            let (lines, next) = log.read(cursor).map_err(|error| failed("read", &error))?;
            if lines.is_empty() {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(PAUSE);
                continue;
            }
            cursor = next;
            reads += 1;
            deadline = Instant::now() + LAG;
            for line in lines.split(|byte| *byte == b'\n') {
                let Ok(event) = serde_json::from_slice::<Event>(line) else {
                    continue;
                };
                match found.get_mut(event.id.as_str()) {
                    None => {}
                    Some(slot @ None) => *slot = Some(event),
                    Some(Some(first)) if first.same_content(&event) => {}
                    Some(Some(_)) => {
                        return Err(format!("{LOST} (different content for event {})", event.id))
                    }
                }
            }
        }
        let missing = if cursor < self.end { LATE } else { LOST };
        let events: Result<_, _> = references
            .iter()
            .map(|reference| {
                let event = found.get(reference.id.as_str()).cloned().flatten();
                event.ok_or_else(|| format!("{missing} (event {} is missing)", reference.id))
            })
            .collect();
        Ok((events?, reads))
    }
}

impl TaskStore {
    /// The events that `references` name. Committed ones never change, so this
    /// needs no lock.
    pub(super) fn events(
        &self,
        record: &Record,
        references: &[&EventRef],
    ) -> Result<Vec<Event>, String> {
        self.read_events(record, references)
            .map(|(events, _)| events)
    }

    fn read_events(
        &self,
        record: &Record,
        references: &[&EventRef],
    ) -> Result<(Vec<Event>, usize), String> {
        let events = record.read(self.collaboration_fs(), self.transcript(), references);
        if let (Err(_), Some(file)) = (&events, &record.file) {
            checked().remove(file);
        }
        events
    }

    /// Check that all events that `references` name can be read. A native log comes in one read, so this checks all of it. A
    /// stream needs a read for each event. Of what this process has checked, only
    /// the last event is read again, because the stream can have been replaced.
    pub(super) fn check_events(
        &self,
        record: &Record,
        mut references: Vec<&EventRef>,
    ) -> Result<(), String> {
        let Some(file) = &record.file else {
            return Ok(());
        };
        references.sort_by_key(|reference| reference.from);
        let known = checked().get(file).copied().unwrap_or(0);
        let new = references.partition_point(|reference| reference.from < known);
        let (_, reads) = self.read_events(record, &references[new.saturating_sub(1)..])?;
        if reads > 1 {
            checked().insert(file.clone(), record.end);
        }
        Ok(())
    }
}

fn open(
    fs: &dyn FsBackend,
    transcript: &Path,
    file: &str,
    mode: RecordLogMode,
) -> Result<Arc<dyn RecordLog>, String> {
    // The name comes from the snapshot. Anything but a plain one names a file
    // that is not ours. Some backends split a path at `\` on every platform.
    let plain =
        !file.contains('\\') && Path::new(file).file_name().is_some_and(|name| name == file);
    if !plain || Path::new(file).extension().is_none_or(|end| end != "jsonl") {
        return Err(LOST.into());
    }
    let path = directory(transcript).join(file);
    let deadline = Instant::now() + LAG;
    loop {
        match fs.record_log(&path.to_string_lossy(), mode) {
            // A follower may not know a new stream yet.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && mode == RecordLogMode::Existing
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(PAUSE);
            }
            log => return log.map_err(|error| failed("open", &error)),
        }
    }
}

fn checked() -> MutexGuard<'static, BTreeMap<String, u64>> {
    CHECKED.lock().unwrap_or_else(PoisonError::into_inner)
}
