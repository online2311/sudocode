//! Calls of the coordinator on their way to it. The run keeps the posts and the
//! requests, so this only decides when a turn looks at them.
use super::{BackgroundTasks, Registry};
use crate::collaboration::{Binding, Called, ResultWaits};
use crate::turn_input::Brings;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{MutexGuard, PoisonError};

/// What the coordinator has to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    /// The number of a board post.
    Post(u64),
    /// The number of an event among those of all requests.
    Request(u64),
    /// The agent whose result the coordinator has not read.
    Result(String),
}

#[derive(Default)]
pub(super) struct Calls {
    /// The run of `raised`, only for as long as there are some. It keeps the
    /// session open for writing.
    run: Option<Binding>,
    raised: Vec<Event>,
    /// The IDs of the inputs for calls that no turn has yet, with their sessions.
    sent: BTreeMap<String, String>,
    /// The agents that were raised for their results, each only once.
    results: BTreeSet<String>,
    /// The agents whose results wait for a turn, with their runs. Until then the
    /// run keeps each one, because a closing session loses its inputs.
    queued: BTreeMap<String, Binding>,
    turn_runs: bool,
    /// The session that goes on here, once it is another one than at first.
    session: Option<String>,
    /// The agents and the IDs of calls whose inputs belong to a session that was
    /// left, with that session. An input can still come after the next change.
    left: BTreeMap<String, String>,
}

impl Calls {
    /// Whether the coordinator still gets a call without the user.
    pub(super) fn is_due(&self) -> bool {
        !self.raised.is_empty() || !self.sent.is_empty()
    }

    fn is_of(&self, run: &Binding) -> bool {
        self.run.as_ref().is_some_and(|known| known.is_same(run))
    }

    /// Whether the session of `run` no longer goes on here.
    fn is_left(&self, run: &Binding) -> bool {
        let session = self.session.as_deref();
        session.is_some_and(|session| session != run.sid())
    }
}

impl BackgroundTasks {
    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_journal(&self) -> bool {
        let journal = self.completion.lock();
        journal.unwrap_or_else(PoisonError::into_inner).is_some()
    }

    /// Whether this host turns a call into a coordinator turn by itself.
    #[must_use]
    pub fn starts_turns(&self) -> bool {
        self.registry().sink.is_some()
    }

    /// Where the results of members wait for the coordinator. `None` if a journal
    /// keeps them for its client.
    #[must_use]
    pub fn result_waits(&self) -> Option<ResultWaits> {
        if self.has_journal() {
            None
        } else if self.starts_turns() {
            Some(ResultWaits::InQueue)
        } else {
            Some(ResultWaits::InRun)
        }
    }

    /// What an agent that calls the coordinator can know about that.
    pub(crate) fn call_outcome(&self) -> &'static str {
        if !self.starts_turns() {
            "This client starts no coordinator turn for it. The coordinator sees it in its next turn."
        } else if self.is_paused() {
            "The user controls the tools. The coordinator gets it after they are returned."
        } else {
            "The coordinator gets it in its current turn, or in the next one. That starts by itself, unless the user paused the inputs."
        }
    }

    /// Something in `run` needs its coordinator. The event is saved.
    pub(crate) fn call_coordinator(&self, run: &Binding, event: Event) {
        let mut registry = self.registry();
        if registry.closing {
            return;
        }
        let calls = &mut registry.calls;
        if calls.is_left(run) {
            return;
        }
        if let Event::Result(pid) = &event {
            if !calls.results.insert(pid.clone()) {
                return;
            }
        }
        if !calls.is_of(run) {
            calls.raised.clear();
            calls.run = Some(run.clone());
        }
        calls.raised.push(event);
        registry.control_changed.notify_one();
    }

    /// Whether there are calls that a turn may get now. While the user has
    /// control, they wait.
    #[must_use]
    pub fn has_call(&self) -> bool {
        let registry = self.registry();
        !registry.paused && registry.returning == 0 && !registry.calls.raised.is_empty()
    }

    /// A turn of the coordinator begins or ends.
    pub fn set_turn_running(&self, running: bool) {
        self.registry().calls.turn_runs = running;
    }

    /// Whether the present turn still gets a call.
    pub(crate) fn call_reaches_turn(&self) -> bool {
        let calls = &self.registry().calls;
        calls.turn_runs && calls.is_due()
    }

    /// Take the calls so far as one input. `None` if the coordinator has dealt
    /// with them or the run does not go on. If the run cannot be read, the calls
    /// stay.
    #[must_use]
    pub fn take_call(&self) -> Option<Called> {
        let starts_turn = self.starts_turns();
        // The run is read without this lock, and meanwhile the calls stay due.
        let (run, raised) = {
            let calls = &self.registry().calls;
            (calls.run.clone()?, calls.raised.clone())
        };
        let called = match run.called(&raised, starts_turn) {
            Ok(called) => called,
            Err(error) => {
                tracing::warn!(%error, "could not look for calls of the coordinator");
                return None;
            }
        };
        let calls = &mut self.registry().calls;
        if !calls.is_of(&run) {
            return None;
        }
        // The run can be raised anew meanwhile, after its session was loaded again.
        calls.raised.retain(|event| !raised.contains(event));
        if calls.raised.is_empty() {
            calls.run = None;
        }
        if let Some(called) = called.as_ref().filter(|_| starts_turn) {
            calls.sent.insert(called.id.clone(), run.sid().to_owned());
        }
        called
    }

    /// `run` keeps the result of the agent `pid` until a turn has it.
    pub fn result_queued(&self, run: &Binding, pid: &str) {
        let mut registry = self.registry();
        if registry.closing {
            return;
        }
        let calls = &mut registry.calls;
        if calls.is_left(run) {
            calls.left.insert(pid.to_owned(), run.sid().to_owned());
        } else {
            calls.queued.insert(pid.to_owned(), run.clone());
        }
    }

    /// The session `sid` goes on here instead of the one before. The runs of that
    /// one keep what waits for their coordinator, and name it once they go on.
    pub fn enter_session(&self, sid: &str) {
        let mut registry = self.registry();
        let before = std::mem::take(&mut registry.calls);
        registry.calls.session = Some(sid.to_owned());
        let queued = before.queued.iter();
        let queued = queued.map(|(pid, run)| (pid.clone(), run.sid().to_owned()));
        registry.calls.left = before.left;
        registry.calls.left.extend(before.sent);
        registry.calls.left.extend(queued);
        drop(registry);
        // The runs can own this registry, so they are dropped without its lock.
        drop((before.run, before.queued));
    }

    /// Whether no turn may get an input with this, because its session was left.
    /// Calls count again once that session goes on. A result does not, because
    /// the run names it as unread then.
    #[must_use]
    pub fn has_left(&self, brings: &Brings) -> bool {
        let calls = &self.registry().calls;
        match brings {
            Brings::Result(pid) => calls.left.contains_key(pid),
            Brings::Calls(id) => {
                let of = calls.left.get(id);
                of.is_some_and(|of| calls.session.as_ref() != Some(of))
            }
        }
    }

    /// A turn has the input for this.
    pub fn taken(&self, brings: &Brings) {
        let pid = match brings {
            Brings::Calls(id) => {
                let calls = &mut self.registry().calls;
                calls.sent.remove(id);
                calls.left.remove(id);
                return;
            }
            Brings::Result(pid) => pid,
        };
        // The run is saved without this lock.
        let run = self.registry().calls.queued.remove(pid);
        if let Some(Err(error)) = run.map(|run| run.result_read(pid)) {
            tracing::warn!(%error, "a result stays marked as unread");
        }
    }

    /// The input for the calls waits until the user acts, so it is not on its way.
    pub fn hold_calls(&self) {
        self.registry().calls.sent.clear();
    }
}
