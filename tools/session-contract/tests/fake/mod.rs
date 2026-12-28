use std::{collections::VecDeque, time::Duration};

use sr2_protocol::session::{
    Capabilities, Command, GameEvent, GameSession, Progress, SessionError, SessionState, SyncMode,
};
use sr2_protocol::{ArenaSnapshot, PlayerCubeState, PlayerId};

pub const LOCAL: PlayerId = 501;
pub type Frame = (ArenaSnapshot, Option<u64>);

pub fn frame(tick: u64, confirmed: Option<u64>) -> Frame {
    (
        ArenaSnapshot {
            tick,
            tick_rate_hz: 20,
            room_seed: 99,
            arena_half_extent: 30.0,
            players: vec![PlayerCubeState {
                id: LOCAL,
                color_index: 0,
                position: [0.0, 0.6, 0.0],
                velocity: [0.0; 3],
                yaw: 0.0,
                input: Default::default(),
                move_target: None,
            }],
        },
        confirmed,
    )
}

/// A scripted source of frames. No network, motion integration or rollback.
pub struct FakeSession {
    state: SessionState,
    elapsed: Duration,
    current: Frame,
    frames: VecDeque<(Duration, Frame)>,
    failure: Option<(Duration, String)>,
    pub accepted: Vec<Command>,
    pending: Vec<Command>,
    events: VecDeque<GameEvent>,
}

impl FakeSession {
    pub fn new(current: Frame) -> Self {
        Self {
            state: SessionState::Idle,
            elapsed: Duration::ZERO,
            current,
            frames: VecDeque::new(),
            failure: None,
            accepted: vec![],
            pending: vec![],
            events: VecDeque::new(),
        }
    }

    pub fn at(&mut self, at: Duration, frame: Frame) {
        assert!(self.frames.back().is_none_or(|(last, _)| *last <= at));
        self.frames.push_back((at, frame));
    }

    pub fn fail_at(&mut self, at: Duration, reason: &str) {
        self.failure = Some((at, reason.into()));
    }

    fn require_ready(&self) -> Result<(), SessionError> {
        if self.state == SessionState::Ready {
            Ok(())
        } else {
            Err(SessionError::NotReady)
        }
    }

    fn show(&mut self, mut frame: Frame) {
        // The fixture provides all world state. Only project accepted local
        // commands onto their first new frame, without simulating their effects.
        if frame.0.tick > self.current.0.tick {
            let player = frame
                .0
                .players
                .iter_mut()
                .find(|p| p.id == LOCAL)
                .expect("fixture local player");
            for command in self.pending.drain(..) {
                match command {
                    Command::Input(input) => player.input = input,
                    Command::MoveOrder { id, target } => {
                        player.move_target = Some(target);
                        self.events.push_back(GameEvent::OrderApplied {
                            epoch: 1,
                            tick: frame.0.tick,
                            player: LOCAL,
                            id,
                        });
                    }
                }
            }
        }
        self.current = frame;
    }
}

impl GameSession for FakeSession {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            mode: SyncMode::Rollback,
            late_join: false,
            host_migration: false,
        }
    }

    fn state(&self) -> SessionState {
        self.state
    }

    fn join(&mut self, _: &str) -> Result<(), SessionError> {
        if self.state != SessionState::Idle {
            return Err(SessionError::AlreadyJoined);
        }
        self.state = SessionState::Connecting;
        Ok(())
    }

    fn leave(&mut self) {
        self.state = SessionState::Idle;
        self.elapsed = Duration::ZERO;
        self.pending.clear();
        self.events.clear();
        self.frames.clear();
        self.failure = None;
    }

    fn poll(&mut self) -> Result<(), SessionError> {
        if self.state == SessionState::Connecting {
            self.state = SessionState::Ready;
        }
        if self
            .failure
            .as_ref()
            .is_some_and(|(at, _)| *at <= self.elapsed)
        {
            self.state = SessionState::Failed;
            let (_, reason) = self.failure.take().unwrap();
            return Err(SessionError::Connection(reason));
        }
        Ok(())
    }

    fn submit(&mut self, command: Command) -> Result<(), SessionError> {
        self.require_ready()?;
        self.accepted.push(command);
        self.pending.push(command);
        Ok(())
    }

    fn advance(&mut self, elapsed: Duration) -> Result<(), SessionError> {
        self.require_ready()?;
        self.elapsed += elapsed;
        while self
            .frames
            .front()
            .is_some_and(|(at, _)| *at <= self.elapsed)
        {
            let (_, next) = self.frames.pop_front().unwrap();
            self.show(next);
        }
        Ok(())
    }

    fn local_player_id(&self) -> Option<PlayerId> {
        (self.state == SessionState::Ready).then_some(LOCAL)
    }

    fn progress(&self) -> Option<Progress> {
        Some(Progress {
            epoch: 1,
            calculated: self.snapshot()?.tick,
            confirmed: self.current.1,
        })
    }

    fn snapshot(&self) -> Option<&ArenaSnapshot> {
        (self.state == SessionState::Ready).then_some(&self.current.0)
    }

    fn drain_events(&mut self) -> Vec<GameEvent> {
        let Some(confirmed) = self.progress().and_then(|p| p.confirmed) else {
            return vec![];
        };
        let count = self
            .events
            .iter()
            .take_while(|GameEvent::OrderApplied { tick, .. }| *tick <= confirmed)
            .count();
        self.events.drain(..count).collect()
    }
}
