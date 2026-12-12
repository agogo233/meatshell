use super::{FreezeDecision, LiveResizeTracker};
use std::time::{Duration, Instant};

fn t0() -> Instant {
    Instant::now()
}

fn after(t: Instant, ms: u64) -> Instant {
    t + Duration::from_millis(ms)
}

#[test]
fn first_two_resized_events_pass() {
    let mut tr = LiveResizeTracker::default();
    let t = t0();
    assert_eq!(tr.on_resized(t), FreezeDecision::Pass);
    assert_eq!(tr.on_resized(after(t, 20)), FreezeDecision::Pass);
    // No settle owed: the app never froze.
    assert!(!tr.on_settled());
}

#[test]
fn third_event_in_burst_freezes() {
    let mut tr = LiveResizeTracker::default();
    let t = t0();
    tr.on_resized(t);
    tr.on_resized(after(t, 16));
    assert_eq!(tr.on_resized(after(t, 32)), FreezeDecision::Freeze);
    // And it stays frozen for the remainder of the drag.
    assert_eq!(tr.on_resized(after(t, 600)), FreezeDecision::Freeze);
    assert!(tr.on_settled());
}

#[test]
fn settle_owed_only_when_frozen() {
    let mut tr = LiveResizeTracker::default();
    let t = t0();
    tr.on_resized(t);
    tr.on_resized(after(t, 16));
    tr.on_resized(after(t, 32));
    assert!(tr.on_settled());
    // After the settle, single events (maximize/restore/snap) pass again.
    assert_eq!(tr.on_resized(after(t, 500)), FreezeDecision::Pass);
    assert!(!tr.on_settled());
}

#[test]
fn slow_events_never_freeze() {
    // Paused drag: each event is older than the burst window, so the burst
    // counter restarts and the normal per-event path keeps running.
    let mut tr = LiveResizeTracker::default();
    let t = t0();
    for i in 0..10 {
        assert_eq!(
            tr.on_resized(after(t, i as u64 * 300)),
            FreezeDecision::Pass
        );
    }
    assert!(!tr.on_settled());
}

#[test]
fn slow_pause_resets_a_started_burst() {
    let mut tr = LiveResizeTracker::default();
    let t = t0();
    tr.on_resized(t);
    tr.on_resized(after(t, 16));
    // Pause longer than the burst window, then two more events: the burst
    // restarted, so it has not reached the freeze threshold yet.
    assert_eq!(tr.on_resized(after(t, 500)), FreezeDecision::Pass);
    assert_eq!(tr.on_resized(after(t, 516)), FreezeDecision::Pass);
    assert_eq!(tr.on_resized(after(t, 532)), FreezeDecision::Freeze);
}
