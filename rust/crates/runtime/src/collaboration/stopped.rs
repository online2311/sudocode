//! What the coordinator has to know about a run that the user stopped.
use super::{Binding, Phase, Run};
use crate::session_tasks::TaskStore;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The stop of a run by its user, not by its peer or by this program.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct UserStop {
    /// `finish` had accepted the work before.
    verified: bool,
    /// The model knows of the stop.
    told: bool,
}

impl Run {
    pub(super) fn stop_by_user(&mut self) {
        // Otherwise it ended before, and only the peer has to learn of it.
        if self.phase != Phase::Stopped {
            self.user_stop = Some(UserStop {
                verified: self.phase == Phase::Verified,
                told: false,
            });
        }
        self.phase = Phase::Stopped;
    }

    /// What the model does not know yet: the user stopped this run.
    pub(crate) fn stop_notice(&self) -> Option<(Uuid, String)> {
        let slash = self.mode.slash();
        let stop = self.user_stop.as_ref().filter(|stop| !stop.told)?;
        let work = if stop.verified {
            "its work was verified before"
        } else {
            "its work is not verified"
        };
        let text = format!("The user stopped the run with {slash} stop. Its members do not work any more, and {work}. Say that if you report on it, and do not go on with it unless the user asks you to.");
        Some((self.id, text))
    }
}

impl TaskStore {
    /// A turn told the model that the user stopped the run `id`.
    pub(crate) fn stop_told(&self, id: Uuid) -> Result<(), String> {
        self.update_run(|slot| {
            let run = slot.as_mut().filter(|run| run.id == id);
            if let Some(stop) = run.and_then(|run| run.user_stop.as_mut()) {
                stop.told = true;
            }
            Ok(())
        })
    }
}

impl Binding {
    /// Whether the user stopped this run or replaced it since, so that the end of its
    /// members is no news. If its peer ended it, that is news.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        let run = self.store.collaboration().ok().flatten();
        run.is_some_and(|run| run.id != self.id || run.user_stop.is_some())
    }
}
