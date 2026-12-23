//! Replies no command was waiting for and the count of dropped events, on
//! their way to [`EslEventStream::recv`](super::EslEventStream::recv) beside
//! the event queue.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use tokio::sync::Notify;

use crate::error::EslError;

#[derive(Default)]
pub(super) struct SideLane {
    state: Mutex<LaneState>,
    /// `notify_one` only: its stored permit covers a push landing between the
    /// consumer's look at the lane and its wait.
    changed: Notify,
}

#[derive(Default)]
struct LaneState {
    replies: VecDeque<EslError>,
    reported_drops: u64,
    closed: bool,
}

impl SideLane {
    fn state(&self) -> MutexGuard<'_, LaneState> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// `false` when the lane is closed and nobody can receive `reply`.
    #[must_use]
    pub(super) fn push_reply(&self, reply: EslError) -> bool {
        {
            let mut state = self.state();
            if state.closed {
                return false;
            }
            state
                .replies
                .push_back(reply);
        }
        self.changed
            .notify_one();
        true
    }

    pub(super) fn pop_reply(&self) -> Option<EslError> {
        self.state()
            .replies
            .pop_front()
    }

    /// Wakes a consumer waiting in `recv()` to report a dropped event.
    pub(super) fn wake(&self) {
        self.changed
            .notify_one();
    }

    /// Resolves once something changed since the last time it resolved.
    pub(super) async fn changed(&self) {
        self.changed
            .notified()
            .await
    }

    /// The part of `total` dropped events not reported yet, as `QueueFull`.
    pub(super) fn take_drops(&self, total: u64) -> Option<EslError> {
        self.state()
            .take_drops(total)
    }

    /// What is left once the event queue has ended, closing the lane when
    /// that is nothing.
    pub(super) fn take_last(&self, total: u64) -> Option<EslError> {
        let mut state = self.state();
        let last = state
            .replies
            .pop_front()
            .or_else(|| state.take_drops(total));
        state.closed = last.is_none();
        last
    }

    pub(super) fn close(&self) {
        self.state()
            .closed = true;
    }
}

impl LaneState {
    fn take_drops(&mut self, total: u64) -> Option<EslError> {
        let dropped = total.saturating_sub(self.reported_drops);
        if dropped == 0 {
            return None;
        }
        self.reported_drops = total;
        Some(EslError::QueueFull { dropped })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A drop counted after the consumer's last look at the count, with the
    /// queue already empty, is only seen once the queue has ended.
    #[test]
    fn the_last_look_reports_what_is_left_then_closes_the_lane() {
        let lane = SideLane::default();
        assert!(lane
            .take_drops(0)
            .is_none());
        assert!(lane.push_reply(EslError::ConnectionClosed));
        assert!(matches!(
            lane.take_last(3),
            Some(EslError::ConnectionClosed)
        ));
        assert!(matches!(
            lane.take_last(3),
            Some(EslError::QueueFull { dropped: 3 })
        ));
        assert!(lane
            .take_last(3)
            .is_none());
        assert!(!lane.push_reply(EslError::ConnectionClosed));
    }
}
