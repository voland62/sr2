//! Shared black-box checks for one peer. The caller supplies a fresh idle session,
//! a room and a bounded sequence of time slices. A real fixture can service the
//! other peers between slices. Never use a backend-specific handle in a check.

use std::time::Duration;

use sr2_protocol::session::{
    Command, GameEvent, GameSession, Progress, SessionError, SessionState, SyncMode,
};

/// Use a stationary player far from this point and keep the room roster fixed.
pub const ORDER: Command = Command::MoveOrder {
    id: 17,
    target: [8.0, -6.0],
};

/// Each check consumes its fixture. The caller sets the deadline by ending the
/// iterator. No sleeps or wall clock reads are hidden in the assertions.
pub struct Case<'a> {
    pub session: &'a mut dyn GameSession,
    pub room: &'a str,
    pub steps: &'a mut dyn Iterator<Item = Duration>,
}

impl Case<'_> {
    fn next_step(&mut self) -> Duration {
        self.steps.next().expect("session check timed out")
    }

    fn connect(&mut self) {
        assert_eq!(self.session.state(), SessionState::Idle);
        self.session.join(self.room).expect("join");
        if self.session.state() == SessionState::Connecting {
            self.assert_inactive();
        }
        while self.session.state() == SessionState::Connecting {
            self.next_step();
            self.session.poll().expect("poll while connecting");
        }
        assert_eq!(self.session.state(), SessionState::Ready);
        let local = self.session.local_player_id().expect("local player");
        let snapshot = self.session.snapshot().expect("ready snapshot");
        assert_eq!(snapshot.players.iter().filter(|p| p.id == local).count(), 1);
        self.progress();
    }

    fn progress(&self) -> Progress {
        let p = self.session.progress().expect("ready progress");
        assert_eq!(self.session.snapshot().unwrap().tick, p.calculated);
        if let Some(tick) = p.confirmed {
            assert!(
                tick <= p.calculated,
                "confirmation ahead of simulation: {p:?}"
            );
        }
        p
    }

    fn step(&mut self) -> Progress {
        let elapsed = self.next_step();
        self.session.poll().expect("poll");
        self.session.advance(elapsed).expect("advance");
        self.progress()
    }

    fn assert_inactive(&mut self) {
        assert_eq!(self.session.submit(ORDER), Err(SessionError::NotReady));
        assert_eq!(
            self.session.advance(Duration::from_secs(1)),
            Err(SessionError::NotReady)
        );
        assert_eq!(self.session.local_player_id(), None);
        assert_eq!(self.session.snapshot(), None);
        assert_eq!(self.session.progress(), None);
    }

    /// SESSION-01. Joining, readiness, leaving and isolation from old work.
    pub fn lifecycle(mut self) {
        self.assert_inactive();
        self.connect();
        assert_eq!(
            self.session.join(self.room),
            Err(SessionError::AlreadyJoined)
        );
        self.session.submit(ORDER).unwrap();
        self.session.leave();
        assert_eq!(self.session.state(), SessionState::Idle);
        self.assert_inactive();
        assert!(self.session.drain_events().is_empty());
    }

    /// SESSION-02. One local order, visible state and exactly one final event.
    pub fn move_order(mut self) {
        self.connect();
        let local = self.session.local_player_id().unwrap();
        let start = self.progress();
        let Command::MoveOrder { id, target } = ORDER else {
            unreachable!()
        };
        let read_target = |s: &dyn GameSession| {
            s.snapshot()
                .unwrap()
                .players
                .iter()
                .find(|p| p.id == local)
                .unwrap()
                .move_target
        };
        assert_ne!(
            read_target(self.session),
            Some(target),
            "order already active at start"
        );
        self.session.submit(ORDER).unwrap();
        let mut observed = false;
        let mut delivered_at = None;
        loop {
            let p = self.step();
            assert_eq!(p.epoch, start.epoch);
            let snapshot = self.session.snapshot().unwrap().clone();
            observed |= read_target(self.session) == Some(target);
            assert_eq!(self.session.snapshot(), Some(&snapshot));
            assert_eq!(self.progress(), p);
            for GameEvent::OrderApplied {
                epoch,
                tick,
                player,
                id: event_id,
            } in self.session.drain_events()
            {
                if player != local {
                    continue;
                }
                assert_eq!((epoch, event_id), (start.epoch, id));
                assert!(tick > start.calculated && tick <= p.calculated);
                if self.session.capabilities().mode != SyncMode::StateSync {
                    assert!(p.confirmed.is_some_and(|t| t >= tick), "speculative event");
                }
                assert!(
                    delivered_at.replace(p.calculated).is_none(),
                    "duplicate order event"
                );
            }
            assert!(
                self.session.drain_events().is_empty(),
                "event delivered twice"
            );
            // Even a late confirmation must be followed by another observation.
            if delivered_at.is_some_and(|t| p.calculated > t) {
                assert!(observed, "order event without visible move target");
                return;
            }
        }
    }

    /// SESSION-03. The fixture induces a prediction gap and then releases input.
    /// A stationary clock or permanently unconfirmed prediction cannot pass.
    pub fn confirmation(mut self) {
        self.connect();
        assert_eq!(self.session.capabilities().mode, SyncMode::Rollback);
        let start = self.progress();
        let mut last = start.confirmed;
        let mut predicted = None;
        loop {
            let p = self.step();
            assert_eq!(p.epoch, start.epoch, "fixture must keep a fixed roster");
            assert!(
                p.confirmed >= last,
                "confirmation regressed: {last:?} -> {p:?}"
            );
            last = p.confirmed;
            if let Some(tick) = predicted {
                if p.confirmed.is_some_and(|t| t >= tick) {
                    return;
                }
            } else if p.calculated > start.calculated
                && p.confirmed.is_some_and(|t| t < p.calculated)
            {
                predicted = Some(p.calculated);
            }
        }
    }
}
