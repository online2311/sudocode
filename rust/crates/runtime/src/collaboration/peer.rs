//! Versioned, explicitly accepted task offers over the existing peer inbox.
//! A transport receipt advances the mailbox only after durable intake. It
//! never grants permission to run tools, verify work, or stop a peer.
use super::evidence::{Artifacts, Deliverables};
use super::{exact, workspace, Member, Mode, Phase, Run, TaskStore};
use crate::fs_backend::FsBackend;
use crate::session_tasks::Intake;
use crate::{
    agent_mailbox::MailboxEnvelope,
    mailbox::{AssignmentOwner, Mailbox},
    turn_input::InputDelivery,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub const PEER_KIND: &str = "teamwork.v1";
const MAX_TEXT: usize = 16_384;
const MAX_BODY: usize = 100_000;

/// Whether `name` can be a peer. An unconfigured agent is named after its
/// workspace folder, so this accepts every name the mailbox can address.
pub(super) fn valid_address(name: &str) -> bool {
    (1..=255).contains(&name.len())
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\', '"'])
        && !name.chars().any(char::is_control)
}

/// Whether the agent `own` can offer work to `peer` and hear back.
pub fn check_peer(peer: &str, own: &str) -> Result<(), String> {
    if peer == own {
        return Err("Choose a different agent for --peer".into());
    }
    if !valid_address(own) {
        return Err(format!(
            "Peers cannot answer the agent name {own:?}. Change agentName in the settings"
        ));
    }
    Ok(())
}

/// The receiver refuses a payload that fails this, so the sender applies it
/// while the user can still correct the text.
pub(super) fn check_text(text: &str) -> Result<(), String> {
    if text.trim().is_empty() || text.len() > MAX_TEXT {
        return Err(format!("Expected a text of 1 to {MAX_TEXT} bytes"));
    }
    if has_control(text) {
        return Err("Remove the control characters from the text".into());
    }
    Ok(())
}

fn has_control(text: &str) -> bool {
    text.chars()
        .any(|ch| ch.is_control() && !ch.is_whitespace())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Event {
    Assign,
    Accept,
    Decline,
    Progress,
    Blocked,
    Result,
    CancelRequest,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    run: Uuid,
    event: Event,
    event_id: Uuid,
    assignment_id: Uuid,
    spec_revision: u32,
    attempt: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
    text: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum State {
    Offered,
    Incoming,
    Accepted,
    Blocked,
    CancelRequested,
    Executing,
    Declined,
    Delivered,
    Review,
    Confirmed,
    Cancelling,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Remote {
    state: State,
    pending: Option<(Uuid, Event)>,
    result: Option<String>,
    files: BTreeMap<String, String>,
    workspace: Option<String>,
    verified_sender: bool,
    received: Vec<Uuid>,
    dispatched: bool,
}

impl Remote {
    pub(super) fn incoming(&self) -> bool {
        self.state == State::Incoming
    }
    pub(super) fn cancel_requested(&self) -> bool {
        self.state == State::CancelRequested
    }
    pub(super) fn executing(&self) -> bool {
        self.state == State::Executing
    }
    pub(super) fn awaiting_reply(&self) -> bool {
        matches!(
            self.state,
            State::Cancelling | State::Executing | State::CancelRequested
        )
    }
    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }
    pub(super) fn outgoing() -> Self {
        Self {
            state: State::Offered,
            pending: None,
            result: None,
            files: BTreeMap::new(),
            workspace: None,
            verified_sender: false,
            received: Vec::new(),
            dispatched: false,
        }
    }
    pub(super) fn confirmed(&self) -> bool {
        self.state == State::Confirmed
    }
    pub(super) fn files(&self) -> impl Iterator<Item = &String> {
        self.files.keys()
    }
    pub(super) fn delivery_files(
        &self,
        fs: &dyn FsBackend,
    ) -> Result<&BTreeMap<String, String>, String> {
        if self.files.is_empty() {
            return Err(
                "Missing peer artifacts. Require a workspace-relative file delivery.".into(),
            );
        }
        if self.workspace.as_ref() != Some(&workspace::identity(fs)?) {
            return Err("Peer workspace or base revision mismatch".into());
        }
        Ok(&self.files)
    }
    pub(super) fn permits(&self) -> bool {
        self.state == State::Executing || self.confirmed()
    }
    pub(super) fn status(&self) -> String {
        let mut label = format!("{:?}", self.state);
        if self.pending.is_some() {
            label.push_str(" (delivery pending)");
        }
        if !self.verified_sender && matches!(self.state, State::Incoming | State::Review) {
            label.push_str(" (unverified sender)");
        }
        if let Some(text) = &self.result {
            label.push_str(" · ");
            label.push_str(&goal::code_span(&exact::line(text)));
        }
        for path in self.files.keys() {
            label.push_str("\nArtifact: ");
            label.push_str(&exact::line(path));
        }
        label
    }
    fn enqueue(&mut self, event: Event, state: State) {
        self.state = state;
        // Only stop can supersede an unacknowledged send. Its append may have
        // succeeded before a crash, so send cancellation even if Assign is pending.
        self.pending = Some((Uuid::new_v4(), event));
    }
    pub(super) fn command(
        &mut self,
        args: &str,
        phase: &mut Phase,
        start: bool,
    ) -> Result<bool, String> {
        if args == "abandon" {
            if *phase != Phase::Stopped || !(self.pending() || self.awaiting_reply()) {
                return Err(
                    "Only a stopped assignment waiting for its peer can be abandoned".into(),
                );
            }
            // The peer may be offline, misnamed or unable to answer. A reply
            // that still arrives is stale and cannot reopen the run.
            self.pending = None;
            self.state = State::Cancelled;
            return Ok(false);
        }
        if self.pending() && !matches!(args, "retry" | "status" | "stop") {
            return Err("Delivery pending. Use /teamwork retry before another update".into());
        }
        if let Some((kind @ ("progress" | "blocked"), text)) = args.split_once(' ') {
            if self.state != State::Executing || *phase != Phase::Running {
                return Err("No accepted peer assignment".into());
            }
            check_text(text)?;
            self.result = Some(text.trim().to_owned());
            let event = if kind == "blocked" {
                Event::Blocked
            } else {
                Event::Progress
            };
            self.enqueue(event, State::Executing);
            return Ok(false);
        }
        match (self.state, args) {
            (State::Incoming, "accept") => {
                self.enqueue(Event::Accept, State::Executing);
                *phase = Phase::Running;
                return Ok(true);
            }
            (State::Incoming, "decline") => {
                self.enqueue(Event::Decline, State::Declined);
                *phase = Phase::Stopped;
            }
            (State::Incoming, "approve") => {
                return Err("Review the peer request and use /teamwork accept or decline".into())
            }
            (State::CancelRequested, "approve") => {
                return Err(
                    "Peer requested cancellation. Use /teamwork stop to acknowledge.".into(),
                )
            }
            (State::Review, "confirm") if *phase == Phase::Running => {
                self.state = State::Confirmed;
                return Ok(true);
            }
            (State::Executing, arg) if arg.starts_with("deliver ") => {
                let text = arg[8..].trim();
                check_text(text)?;
                self.result = Some(text.to_owned());
                self.enqueue(Event::Result, State::Delivered);
                *phase = Phase::Stopped;
            }
            (State::Incoming | State::Executing | State::CancelRequested, "stop") => {
                self.enqueue(Event::Cancelled, State::Cancelled);
                *phase = Phase::Stopped;
            }
            (State::Offered, "stop") if !self.dispatched => {
                self.state = State::Cancelled;
                *phase = Phase::Stopped;
            }
            (State::Offered | State::Accepted | State::Blocked, "stop") => {
                self.enqueue(Event::CancelRequest, State::Cancelling);
                *phase = Phase::Stopped;
            }
            (_, "accept" | "decline" | "confirm") => {
                return Err("No matching peer decision pending".into())
            }
            (_, arg) if arg.starts_with("deliver ") => {
                return Err("No accepted peer assignment".into())
            }
            (State::Offered, _) if start && args != "resume" => {
                self.dispatched = true;
                self.enqueue(Event::Assign, State::Offered);
            }
            (State::Executing | State::Confirmed, _) => return Ok(start),
            _ => {}
        }
        Ok(false)
    }
}

impl TaskStore {
    /// Retry an interrupted dispatch with the original logical send id. The
    /// application transaction and the mailbox append never hold each other's locks.
    pub fn send_assignment(&self, mailbox: &Mailbox) -> Result<bool, String> {
        let Some(run) = self.collaboration()? else {
            return Ok(false);
        };
        let Some(remote) = &run.remote else {
            return Ok(false);
        };
        let Some((id, event)) = remote.pending else {
            return Ok(false);
        };
        if event == Event::Assign
            && (!run.enabled_in(self.workspace())
                || run.phase != Phase::Running
                || remote.state != State::Offered)
        {
            return Ok(false);
        }
        let target = run.peer.as_ref().ok_or("Missing peer address")?;
        check_peer(target, mailbox.self_id())?;
        if !mailbox.claim_assignment(target, run.id, &self.assignment_owner())? {
            return Err("Another session owns this teamwork assignment".into());
        }
        let text = match event {
            Event::Assign => run.request.clone(),
            Event::Progress | Event::Blocked | Event::Result => {
                remote.result.clone().ok_or("Missing result")?
            }
            _ => String::new(),
        };
        let mut payload = Payload::new(run.id, id, event, text);
        if event == Event::Result {
            payload.workspace.clone_from(&remote.workspace);
            payload.files.clone_from(&remote.files);
        }
        payload.send(mailbox, target)?;
        self.update_run(|slot| {
            if let Some(current) = slot
                .as_mut()
                .filter(|r| r.id == run.id)
                .and_then(|r| r.remote.as_mut())
            {
                if current.pending == Some((id, event)) {
                    current.pending = None;
                }
            }
            Ok(true)
        })
    }

    pub fn receive_assignment(
        &self,
        envelope: &MailboxEnvelope,
        mailbox: &Mailbox,
    ) -> Result<String, String> {
        let verified = mailbox.authenticates_senders();
        if envelope.kind != PEER_KIND
            || envelope.to != mailbox.self_id()
            || !valid_address(&envelope.from)
            || envelope.body.len() > MAX_BODY
        {
            return Ok("Unsupported teamwork offer".into());
        }
        let Ok(mut payload) = serde_json::from_str::<Payload>(&envelope.body) else {
            return Ok("Invalid teamwork event".into());
        };
        payload.text = exact::without_tags(&payload.text);
        if envelope.request_id.as_deref() != Some(&payload.run.to_string())
            || payload.assignment_id != payload.run
            || payload.spec_revision != 1
            || payload.attempt != 1
            || (payload.event == Event::Result
                && (payload.files.is_empty() || payload.workspace.is_none()))
            || (payload.event != Event::Result
                && (!payload.files.is_empty() || payload.workspace.is_some()))
            || !valid_files(&payload.files)
            || envelope.send_id.as_deref() != Some(&payload.event_id.to_string())
            || payload.text.len() > MAX_TEXT
            || has_control(&payload.text)
        {
            if payload.event == Event::Assign
                && mailbox
                    .assignment_owner(&envelope.from, payload.run)?
                    .is_none()
                && !mailbox.assignment_receipt(&envelope.from, payload.run, false)?
            {
                return match self.decline(
                    payload.run,
                    mailbox,
                    &envelope.from,
                    "Invalid assignment",
                    None,
                ) {
                    Err(error) if error == "Teamwork offer pending in another session" => {
                        Ok("Invalid teamwork payload".into())
                    }
                    other => other,
                };
            }
            return Ok("Invalid teamwork payload".into());
        }
        if payload.event == Event::Assign {
            return self.intake_offer(&payload, mailbox, &envelope.from, verified);
        }
        let (run, event) = (payload.run, payload.event);
        let reply = self.update_run(|slot| {
            let Some(run) = slot
                .as_mut()
                .filter(|r| r.id == payload.run && r.peer.as_ref() == Some(&envelope.from))
            else {
                if let Some(owner) = mailbox.assignment_owner(&envelope.from, payload.run)? {
                    if owner.sid != self.collaboration_sid()
                        && self.owner_awaits(&owner, payload.run)?
                    {
                        return Err(format!(
                            "Teamwork reply pending. Resume session {}",
                            owner.sid
                        ));
                    }
                }
                return Ok(None);
            };
            let message = run.receive_response(payload, verified)?;
            // The status has texts and file names of the peer.
            Ok(Some(exact::reveal(&message)))
        })?;
        if let Some(message) = reply {
            return Ok(message);
        }
        if event == Event::CancelRequest {
            // The offer never arrived or was declined, so nothing runs here.
            Payload::new(run, Uuid::new_v4(), Event::Cancelled, String::new())
                .send(mailbox, &envelope.from)?;
        }
        Ok("Unmatched teamwork response".into())
    }

    fn intake_offer(
        &self,
        payload: &Payload,
        mailbox: &Mailbox,
        sender: &str,
        verified: bool,
    ) -> Result<String, String> {
        let owner = mailbox.assignment_owner(sender, payload.run)?;
        let elsewhere = owner
            .as_ref()
            .filter(|owner| owner.sid != self.collaboration_sid());
        if mailbox.assignment_receipt(sender, payload.run, false)? {
            return Ok(if elsewhere.is_some() {
                "Duplicate teamwork offer bound to another session".into()
            } else {
                "Duplicate teamwork offer".into()
            });
        }
        if let Some(owner) = elsewhere {
            if !self.owner_exists(owner)? {
                return self.decline(
                    payload.run,
                    mailbox,
                    sender,
                    "Session was deleted",
                    Some(owner),
                );
            }
            return Err(format!(
                "Teamwork offer pending. Resume session {}",
                owner.sid
            ));
        }
        if owner.is_none() && !Mode::Teamwork.enabled_in(self.workspace()) {
            return self.decline(payload.run, mailbox, sender, "Teamwork is disabled", None);
        }
        let intake = self.receive_offer(payload.run, |slot| {
            if slot.as_ref().is_some_and(|r| r.id == payload.run) {
                return Ok(Intake::Settled("Duplicate teamwork offer".into()));
            }
            if let Some(current) = slot.as_mut() {
                self.clear_retired_stopping(current)?;
            }
            if slot.as_ref().is_some_and(Run::busy) {
                return Ok(Intake::Declined("Session has another assignment"));
            }
            if payload.text.trim().is_empty() {
                return Ok(Intake::Declined("Empty assignment"));
            }
            if !mailbox.claim_assignment(sender, payload.run, &self.assignment_owner())? {
                return Err("Teamwork offer pending in another session".into());
            }
            let mut run = super::task(Mode::Teamwork, &format!("-- {}", payload.text))?;
            run.id = payload.run;
            run.peer = Some(sender.to_owned());
            run.remote = Some(Remote {
                state: State::Incoming,
                verified_sender: verified,
                ..Remote::outgoing()
            });
            let message = run.approval_view();
            *slot = Some(run);
            Ok(Intake::Settled(message))
        })?;
        match intake {
            Intake::Settled(message) => {
                mailbox.assignment_receipt(sender, payload.run, true)?;
                Ok(message)
            }
            Intake::Declined(reason) => self.decline(payload.run, mailbox, sender, reason, None),
        }
    }

    /// Holding an offer unread would also hold every later message from that peer,
    /// including its cancellation. Answer at once and let the sender offer again.
    /// Mark it for every session of this agent: the sender has closed the run, so a
    /// redelivery must not revive it.
    fn decline(
        &self,
        run: Uuid,
        mailbox: &Mailbox,
        sender: &str,
        reason: &str,
        deleted_owner: Option<&AssignmentOwner>,
    ) -> Result<String, String> {
        let claim = match deleted_owner {
            Some(deleted) => {
                mailbox.claim_deleted_assignment(sender, run, deleted, &self.assignment_owner())
            }
            None => mailbox.claim_assignment(sender, run, &self.assignment_owner()),
        };
        match claim {
            Ok(true) => {}
            Ok(false) => {
                if mailbox.assignment_receipt(sender, run, false)? {
                    return Ok("Duplicate teamwork offer bound to another session".into());
                }
                return Err("Teamwork offer pending in another session".into());
            }
            Err(error) if error == "Teamwork claim busy" => {
                if mailbox.assignment_receipt(sender, run, false)? {
                    return Ok("Duplicate teamwork offer bound to another session".into());
                }
                return Err("Teamwork offer pending in another session".into());
            }
            Err(error) => return Err(error),
        }
        Payload::new(run, Uuid::new_v4(), Event::Decline, reason.to_owned())
            .send(mailbox, sender)?;
        mailbox.assignment_receipt(sender, run, true)?;
        Ok(format!("Declined teamwork offer from {sender}. {reason}"))
    }
}

impl Payload {
    fn new(run: Uuid, event_id: Uuid, event: Event, text: String) -> Self {
        Self {
            run,
            event,
            event_id,
            assignment_id: run,
            spec_revision: 1,
            attempt: 1,
            files: BTreeMap::new(),
            workspace: None,
            text,
        }
    }

    fn send(&self, mailbox: &Mailbox, to: &str) -> Result<(), String> {
        let body = serde_json::to_string(self).map_err(|e| e.to_string())?;
        if body.len() > MAX_BODY {
            return Err(format!("Peer event exceeds {MAX_BODY} bytes"));
        }
        mailbox.send(MailboxEnvelope {
            from: mailbox.self_id().to_owned(),
            to: to.to_owned(),
            delivery: InputDelivery::Queue,
            kind: PEER_KIND.into(),
            request_id: Some(self.run.to_string()),
            send_id: Some(self.event_id.to_string()),
            body,
            timestamp: 0,
            summary: Some(format!("Teamwork {:?}", self.event)),
            color: None,
        })
    }
}

fn valid_files(files: &BTreeMap<String, String>) -> bool {
    files.len() <= 64
        && files.iter().all(|(path, digest)| {
            !path.is_empty()
                && path.len() <= 512
                && !path.chars().any(char::is_control)
                && !path.contains(['\\', ':'])
                && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
                && digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// What the workspace says about a delivery, and the run that it was read for.
pub(super) struct Delivery {
    basis: Basis,
    files: BTreeMap<String, String>,
    workspace: Option<String>,
}

type Basis = (Uuid, u64, State, Deliverables, BTreeMap<String, String>);

impl Run {
    fn basis(&self, remote: &Remote) -> Basis {
        let files = remote.files.clone();
        (
            self.id,
            self.revision,
            remote.state,
            self.deliverables(),
            files,
        )
    }

    /// The remote whose files `args` has to check in this state.
    fn delivers(&self, args: &str) -> Option<&Remote> {
        self.remote.as_ref().filter(|remote| {
            (args == "confirm" && remote.state == State::Review)
                || (args.starts_with("deliver ") && remote.state == State::Executing)
        })
    }

    /// Git and large files answer here, before `accept_delivery` locks the session.
    pub(super) fn inspect_delivery(
        &self,
        args: &str,
        fs: &dyn FsBackend,
    ) -> Result<Option<Delivery>, String> {
        let Some(remote) = self.delivers(args) else {
            return Ok(None);
        };
        let basis = self.basis(remote);
        if remote.state == State::Review {
            let files = remote.delivery_files(fs)?;
            Artifacts::capture_files(fs, self.revision, Deliverables::new(), Some(files))?;
            return Ok(Some(Delivery {
                basis,
                files: files.clone(),
                workspace: remote.workspace.clone(),
            }));
        }
        self.check_workers_done()?;
        let files =
            Artifacts::capture_files(fs, self.revision, self.deliverables(), None)?.into_files();
        if files.is_empty() {
            return Err("Missing peer artifacts. Declare a worker file before delivery; use progress for text updates.".into());
        }
        if !valid_files(&files)
            || serde_json::to_vec(&files).map_err(|e| e.to_string())?.len() > 32768
        {
            return Err("Expected up to 64 relative artifact paths within 32 KiB".into());
        }
        Ok(Some(Delivery {
            basis,
            files,
            workspace: Some(workspace::identity(fs)?),
        }))
    }

    /// A result goes to the peer only when no worker has anything left to do. One
    /// that `finish` goes without does not count here either.
    fn check_workers_done(&self) -> Result<(), String> {
        let given_up = |m: &Member| !m.delivered() && !m.unresolved() && !m.holding();
        let done = |name: &str, m: &Member| given_up(m) || self.is_done(name, m, None);
        if self
            .members
            .iter()
            .any(|(name, m)| m.role == "worker" && !done(name, m))
        {
            return Err("Resolve unfinished workers before delivering".into());
        }
        Ok(())
    }

    pub(super) fn accept_delivery(
        &mut self,
        args: &str,
        delivery: Result<Option<Delivery>, String>,
    ) -> Result<(), String> {
        let Some(remote) = self.delivers(args) else {
            return Ok(());
        };
        let basis = self.basis(remote);
        let delivery = delivery?
            .filter(|delivery| delivery.basis == basis)
            .ok_or("The run changed while its files were checked. Repeat the command")?;
        // Work for a delivered worker does not change what was checked above.
        if remote.state == State::Executing {
            self.check_workers_done()?;
        }
        if let Some(remote) = &mut self.remote {
            remote.files = delivery.files;
            remote.workspace = delivery.workspace;
        }
        Ok(())
    }

    fn receive_response(&mut self, payload: Payload, verified: bool) -> Result<String, String> {
        let remote = self.remote.as_mut().ok_or("Missing peer binding")?;
        if remote.state == State::Offered && self.phase != Phase::Running {
            return Ok("Unapproved teamwork offer".into());
        }
        if remote.received.contains(&payload.event_id) {
            return Ok("Duplicate teamwork event".into());
        }
        // A full progress log must never block a terminal response.
        if remote.received.len() >= 1024 {
            if matches!(payload.event, Event::Progress | Event::Blocked) {
                return Ok("Peer event limit reached".into());
            }
        } else {
            remote.received.push(payload.event_id);
        }
        match (remote.state, payload.event) {
            (State::Offered, Event::Accept) => {
                remote.pending = None;
                remote.state = State::Accepted;
            }
            (State::Offered | State::Cancelling, Event::Decline) => {
                remote.pending = None;
                remote.state = State::Declined;
                remote.result = Some(payload.text).filter(|text| !text.trim().is_empty());
                self.phase = Phase::Stopped;
            }
            (State::Accepted | State::Blocked, Event::Progress | Event::Blocked) => {
                remote.state = if payload.event == Event::Blocked {
                    State::Blocked
                } else {
                    State::Accepted
                };
                remote.result = Some(payload.text);
                remote.verified_sender = verified;
            }
            (State::Accepted | State::Blocked | State::Cancelling, Event::Result)
                if !payload.text.trim().is_empty() =>
            {
                remote.result = Some(payload.text);
                remote.files = payload.files;
                remote.workspace = payload.workspace;
                remote.verified_sender = verified;
                if remote.state == State::Cancelling {
                    // The peer committed delivery before seeing our stop. Keep
                    // the evidence for inspection without reopening the run.
                    remote.pending = None;
                    remote.state = State::Delivered;
                    self.phase = Phase::Stopped;
                    return Ok(format!("{}\nDelivery crossed cancellation. Inspect the files; verification remains stopped.", self.status()));
                }
                remote.state = State::Review;
                return Ok(format!(
                    "{}\nInspect the result. Use /teamwork confirm to begin local verification.",
                    self.status()
                ));
            }
            (State::Incoming | State::Executing, Event::CancelRequest) => {
                remote.pending = None;
                remote.state = State::CancelRequested;
                return Ok("Peer requests cancellation. Use /teamwork stop to acknowledge and stop this assignment.".into());
            }
            (
                State::Cancelling | State::Accepted | State::Blocked | State::Offered,
                Event::Cancelled,
            ) => {
                remote.pending = None;
                remote.state = State::Cancelled;
                self.phase = Phase::Stopped;
            }
            _ => return Ok("Duplicate or stale teamwork response".into()),
        }
        Ok(self.status())
    }
}
