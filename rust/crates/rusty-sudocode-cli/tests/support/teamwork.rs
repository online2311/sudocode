//! Raw peer events, as another agent's transport would deliver them.
use runtime::agent_mailbox::MailboxEnvelope;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(1);

/// An event from `lead` to `author` with its own send identity.
pub fn event(run: &str, event: &str, text: &str) -> MailboxEnvelope {
    let id = format!(
        "0b1f7a52-3c1e-4d0a-9f55-{:012x}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    MailboxEnvelope {
        from: "lead".into(),
        to: "author".into(),
        kind: runtime::collaboration::PEER_KIND.into(),
        request_id: Some(run.into()),
        send_id: Some(id.clone()),
        timestamp: 0,
        summary: None,
        color: None,
        delivery: runtime::turn_input::InputDelivery::Queue,
        body: serde_json::json!({
            "run":run, "event":event, "event_id":id, "assignment_id":run,
            "spec_revision":1, "attempt":1, "text":text
        })
        .to_string(),
    }
}
