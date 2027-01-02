//! How the participants of a run write to each other. The runtime decides about
//! delivery, permissions and the finish without these rules.
use super::Mode;

const POSTS: &str = "Mention with @name only who has to act next, and say what to do and what you expect. A mention never starts a reviewer or verifier. Mention @coordinator only for the final delivery, a blocker, a decision, or if no worker has to act next. Write a name without @ if nobody has to act, and use @all only for rules, decisions or interface changes that concern everyone, never for progress. Refer to a post with #seq and do not repeat it. Do not answer a confirmation or thanks. In a final post, write [done] and one sentence after the mention.";

/// There is no board, so these are the rules that also hold for `handoff`.
const REQUESTS: &str = "Ask only who has to act, and say what you expect. Ask the coordinator only about a blocker or a decision. A request never starts a reviewer or verifier. Refer to a request with its number and do not repeat it. Do not send one for progress or thanks.";

impl Mode {
    /// The rules for everybody, in the start texts and in the tool for posts.
    #[must_use]
    pub fn conventions(self) -> &'static str {
        match self {
            Self::Teamwork => REQUESTS,
            Self::Swarm => POSTS,
        }
    }
}
