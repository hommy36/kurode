//! Lightweight AI CLI activity state machine.

use std::time::{Duration, Instant};

/// Time window after the latest output during which a session is Active.
pub const ACTIVE_WINDOW: Duration = Duration::from_millis(600);

/// Visual activity state of a PTY session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ActivityState {
    /// Idle at the prompt (`○`).
    #[default]
    Ready,
    /// Recent streaming output (`●`).
    Active,
    /// BEL or OSC 9/99/777 notification awaiting focus (`◆`).
    Attention,
}

impl ActivityState {
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Ready => "○",
            Self::Active => "●",
            Self::Attention => "◆",
        }
    }
}

/// Pure, clock-injected state tracker for one PTY session.
#[derive(Debug, Clone)]
pub struct ActivityTracker {
    active_window: Duration,
    last_output: Option<Instant>,
    attention: bool,
}

impl Default for ActivityTracker {
    fn default() -> Self {
        Self::new(ACTIVE_WINDOW)
    }
}

impl ActivityTracker {
    pub fn new(active_window: Duration) -> Self {
        Self {
            active_window,
            last_output: None,
            attention: false,
        }
    }

    pub fn record_output(&mut self, now: Instant) {
        self.last_output = Some(now);
    }

    pub fn record_attention(&mut self) {
        self.attention = true;
    }

    pub fn clear_attention(&mut self) {
        self.attention = false;
    }

    pub fn state(&self, now: Instant) -> ActivityState {
        if self.attention {
            return ActivityState::Attention;
        }
        if let Some(last) = self.last_output
            && now.saturating_duration_since(last) < self.active_window
        {
            return ActivityState::Active;
        }
        ActivityState::Ready
    }

    /// Instant at which the current Active state expires, if any. Attention
    /// has no timer because it is cleared only by focusing the tab.
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        if self.attention {
            return None;
        }
        let last = self.last_output?;
        let deadline = last.checked_add(self.active_window)?;
        (deadline > now).then_some(deadline)
    }

    pub fn active_window(&self) -> Duration {
        self.active_window
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_becomes_active_then_ready_after_window() {
        let base = Instant::now();
        let window = Duration::from_millis(300);
        let mut tracker = ActivityTracker::new(window);
        assert_eq!(tracker.state(base), ActivityState::Ready);
        assert!(tracker.deadline(base).is_none());

        tracker.record_output(base);
        assert_eq!(tracker.state(base), ActivityState::Active);
        assert_eq!(
            tracker.state(base + Duration::from_millis(299)),
            ActivityState::Active
        );
        assert_eq!(
            tracker.deadline(base),
            Some(base + Duration::from_millis(300))
        );
        assert_eq!(
            tracker.state(base + Duration::from_millis(300)),
            ActivityState::Ready
        );
        assert!(
            tracker
                .deadline(base + Duration::from_millis(300))
                .is_none()
        );

        tracker.record_output(base + Duration::from_millis(250));
        assert_eq!(
            tracker.deadline(base + Duration::from_millis(260)),
            Some(base + Duration::from_millis(550))
        );
    }

    #[test]
    fn attention_overrides_active_and_clears_by_focus() {
        let base = Instant::now();
        let mut tracker = ActivityTracker::new(Duration::from_millis(500));
        tracker.record_output(base);
        tracker.record_attention();
        assert_eq!(tracker.state(base), ActivityState::Attention);
        assert!(tracker.deadline(base).is_none());
        assert_eq!(
            tracker.state(base + Duration::from_secs(10)),
            ActivityState::Attention
        );

        // Clearing while output is still recent falls back to Active.
        tracker.clear_attention();
        assert_eq!(
            tracker.state(base + Duration::from_millis(100)),
            ActivityState::Active
        );
        assert_eq!(
            tracker.state(base + Duration::from_secs(1)),
            ActivityState::Ready
        );

        // Clearing with no recent output returns to Ready.
        tracker.record_attention();
        tracker.clear_attention();
        assert_eq!(
            tracker.state(base + Duration::from_secs(1)),
            ActivityState::Ready
        );
    }

    #[test]
    fn glyphs_match_design_contract() {
        assert_eq!(ActivityState::Active.glyph(), "●");
        assert_eq!(ActivityState::Attention.glyph(), "◆");
        assert_eq!(ActivityState::Ready.glyph(), "○");
    }
}
