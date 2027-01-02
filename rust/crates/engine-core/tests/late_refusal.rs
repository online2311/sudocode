//! A message sent while a turn ends runs once, also when the engine's refusal of
//! it arrives after the end of that turn.
use engine_core::input_queue::{QueuedInput, TurnInputCoordinator};

#[test]
fn a_late_refusal_leaves_the_input_with_the_turn_that_it_started() {
    let mut queue = TurnInputCoordinator::<()>::new();
    let first = queue.submit_when_idle(QueuedInput::human("first", "first"));
    queue.start_turn();
    let _ = queue.turn_started();
    queue.commit_for_turn(first.inputs[0].id, |()| false);
    // The engine refuses this one because the turn ends, and the end arrives first.
    let second = queue.steer(QueuedInput::human("second", "second")).id;
    queue.finish_turn();
    let next = queue.drain_next().expect("the refused input waits");
    assert_eq!(next.inputs[0].id, second);
    queue.start_turn();
    let _ = queue.turn_started();
    assert!(!queue.defer(second), "the refusal is of the turn before");
    queue.commit_for_turn(second, |()| false);
    queue.finish_turn();
    assert!(queue.drain_next().is_none(), "the input ran once");
}
