//! Detects an OS-driven live window-border drag from the burst of winit
//! `Resized` events it produces, so the expensive pane/dock relayouts can be
//! frozen for the duration of the drag and run once, settled, instead of on
//! every event. A single `Resized` (maximize/restore buttons, Aero snap, the
//! startup size restore) must pass through the normal path untouched; only a
//! rapid burst marks an interactive drag.

use std::time::{Duration, Instant};

/// Quiet window after the last `Resized` event at which a drag is considered
/// over and the owed settled refresh runs.
pub const SETTLE_MS: u64 = 150;
/// A `Resized` event older than this restarts the burst counter: a slow,
/// paused drag stays on the normal (per-event) path.
pub const BURST_MS: u64 = 200;
/// Resized events inside the burst window needed before the drag is assumed.
/// Below it, discrete window-state transitions (maximize, snap, restore)
/// would be wrongly frozen for a settle interval.
const FREEZE_THRESHOLD: u32 = 3;

/// Whether one `Resized` event should take effect through the normal path or
/// from here on skip the heavy relayouts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FreezeDecision {
    /// Process this event normally; the drag is not (yet) in progress.
    #[default]
    Pass,
    /// A live drag is in progress; skip the heavy relayouts until settled.
    Freeze,
}

/// Per-window state fed by winit `Resized` events. Pure logic, no I/O, so it
/// is unit-testable with synthetic timestamps.
#[derive(Debug, Default, Clone)]
pub(crate) struct LiveResizeTracker {
    burst: u32,
    frozen: bool,
    last: Option<Instant>,
}

impl LiveResizeTracker {
    /// Record one `Resized` event. Callers re-arm the settle timer (see
    /// `SETTLE_MS`) on every event regardless of the decision.
    pub(crate) fn on_resized(&mut self, now: Instant) -> FreezeDecision {
        let in_burst = self
            .last
            .is_some_and(|last| now.duration_since(last) <= Duration::from_millis(BURST_MS));
        self.last = Some(now);
        self.burst = if in_burst { self.burst.saturating_add(1) } else { 1 };
        if self.burst >= FREEZE_THRESHOLD {
            self.frozen = true;
        }
        if self.frozen {
            FreezeDecision::Freeze
        } else {
            FreezeDecision::Pass
        }
    }

    /// The quiet window after the last event has elapsed. Resets the burst
    /// state and reports whether a settled refresh is owed, i.e. the app had
    /// been frozen at some point since the last settle.
    pub(crate) fn on_settled(&mut self) -> bool {
        let owed = self.frozen;
        self.burst = 0;
        self.frozen = false;
        self.last = None;
        owed
    }
}

#[cfg(test)]
#[path = "../../tests/app/live_resize/mod.rs"]
mod live_resize_tests;
