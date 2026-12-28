//! The durable record of a run, one event per line, beside the transcript.
//!
//! The task snapshot is the only authority. An event is written first and the
//! snapshot that refers to it second, under the session's write lock. An event
//! without such a reference was interrupted in between and has no effect.
use super::{Run, TaskStore};
use crate::fs_backend::{FsBackend, RecordLog, RecordLogMode};
use crate::ToolDispatchContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

/// The records of all runs of a session.
pub(crate) fn directory(transcript: &Path) -> PathBuf {
    transcript.with_extension("runs")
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
        let digest = format!("{:x}", Sha256::digest(identity.to_string().as_bytes()));
        Event {
            id: digest[..32].to_owned(),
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
            self.end = log
                .append(&line)
                .map_err(|error| format!("Cannot write the run record: {error}"))?;
        }
        Ok(())
    }

    /// The events that `references` name, in their order.
    fn read(
        &self,
        fs: &dyn FsBackend,
        transcript: &Path,
        references: &[&EventRef],
    ) -> Result<Vec<Event>, String> {
        let Some(mut cursor) = references.iter().map(|reference| reference.from).min() else {
            return Ok(Vec::new());
        };
        let file = self.file.as_deref().ok_or("The run has no record")?;
        let log = open(fs, transcript, file, RecordLogMode::Existing)?;
        let mut found: BTreeMap<&str, Option<Event>> = references
            .iter()
            .map(|reference| (reference.id.as_str(), None))
            .collect();
        while cursor < self.end {
            let (lines, next) = log
                .read(cursor)
                .map_err(|error| format!("Cannot read the run record: {error}"))?;
            if lines.is_empty() {
                break;
            }
            cursor = next;
            for line in lines.split(|byte| *byte == b'\n') {
                let Ok(event) = serde_json::from_slice::<Event>(line) else {
                    continue;
                };
                match found.get_mut(event.id.as_str()) {
                    None => {}
                    Some(slot @ None) => *slot = Some(event),
                    Some(Some(first)) if first.same_content(&event) => {}
                    Some(Some(_)) => {
                        return Err(format!(
                            "The run record holds different content for event {}",
                            event.id
                        ))
                    }
                }
            }
        }
        references
            .iter()
            .map(|reference| {
                let event = found.get(reference.id.as_str()).cloned().flatten();
                event.ok_or_else(|| format!("The run record has no event {}", reference.id))
            })
            .collect()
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
        record.read(self.collaboration_fs(), self.transcript(), references)
    }
}

fn open(
    fs: &dyn FsBackend,
    transcript: &Path,
    file: &str,
    mode: RecordLogMode,
) -> Result<Arc<dyn RecordLog>, String> {
    let path = directory(transcript).join(file);
    fs.record_log(&path.to_string_lossy(), mode)
        .map_err(|error| format!("Cannot open the run record: {error}"))
}
