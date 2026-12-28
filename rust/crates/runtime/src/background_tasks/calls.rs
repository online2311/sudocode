//! Calls of the coordinator on their way to it. The run keeps the posts and the
//! requests, so this only decides when a turn looks at them.
use super::{BackgroundTasks, Registry};
use crate::collaboration::{Binding, Called};
use std::collections::BTreeSet;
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
    /// The IDs of the inputs for calls that no turn has yet.
    sent: BTreeSet<String>,
    /// The agents that were raised for their results, each only once.
    results: BTreeSet<String>,
}

impl Calls {
    /// Whether the coordinator still gets a call without the user.
    pub(super) fn is_due(&self) -> bool {
        !self.raised.is_empty() || !self.sent.is_empty()
    }

    fn is_of(&self, run: &Binding) -> bool {
        self.run.as_ref().is_some_and(|known| known.is_same(run))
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

    /// Whether the coordinator or the client gets the result of a member.
    #[must_use]
    pub fn delivers_results(&self) -> bool {
        self.starts_turns() || self.has_journal()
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
        if calls.is_of(&run) {
            calls.raised.drain(..raised.len());
            if calls.raised.is_empty() {
                calls.run = None;
            }
            if let Some(called) = called.as_ref().filter(|_| starts_turn) {
                calls.sent.insert(called.id.clone());
            }
        }
        called
    }

    /// A turn has the input for the calls `id`.
    pub fn call_taken(&self, id: &str) {
        self.registry().calls.sent.remove(id);
    }

    /// The input for the calls waits until the user acts, so it is not on its way.
    pub fn hold_calls(&self) {
        self.registry().calls.sent.clear();
    }

    /// The agent `pid` of `run` has ended. Returns true if its result needs no
    /// turn, because the coordinator still has to deal with a call of that agent.
    /// The run then keeps the result as unread. A journal keeps every result for
    /// its client.
    #[must_use]
    pub fn merge_result(&self, run: &Binding, pid: &str) -> bool {
        self.starts_turns()
            && !self.has_journal()
            && run.merge_result(pid).unwrap_or_else(|error| {
                tracing::warn!(%error, "a result gets a turn of its own");
                false
            })
    }
}
