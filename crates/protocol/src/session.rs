//! In-process SR2 session boundary. Transport, clock origin and backend selection
//! belong to the factory. These types are not a wire format or a rollback save.

use std::time::Duration;

use crate::{ArenaSnapshot, MoveInput, PlayerId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    Connecting,
    Ready,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    StateSync,
    Lockstep,
    Rollback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub mode: SyncMode,
    pub late_join: bool,
    pub host_migration: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    NotReady,
    AlreadyJoined,
    Connection(String),
    Rejected(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    /// Replace held input. The session assigns the execution tick.
    Input(MoveInput),
    /// One-shot order. The caller chooses an ID unique for this player and epoch.
    MoveOrder { id: u64, target: [f32; 2] },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub epoch: u64,
    /// Latest calculated tick, including prediction. Equals the visible snapshot tick.
    pub calculated: u64,
    /// Contiguous final history after replay. None until known, and for StateSync.
    /// Within an epoch this cannot regress, disappear or exceed calculated.
    pub confirmed: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameEvent {
    /// Published once after execution is final, never for a speculative replay.
    /// StateSync reports local application without inventing a confirmed tick.
    OrderApplied {
        epoch: u64,
        tick: u64,
        player: PlayerId,
        id: u64,
    },
}

/// A single session for both the client and an external headless consumer.
/// Implementations may use a thread-local event loop (including on WASM).
pub trait GameSession {
    fn capabilities(&self) -> Capabilities;
    fn state(&self) -> SessionState;

    /// Begin joining. Only Ready accepts commands. Poll while Connecting.
    fn join(&mut self, room: &str) -> Result<(), SessionError>;
    /// Return to Idle, including after failure. Drop pending work and unread events.
    fn leave(&mut self);
    /// Nonblocking. A terminal connection error moves the session to Failed.
    fn poll(&mut self) -> Result<(), SessionError>;
    fn submit(&mut self, command: Command) -> Result<(), SessionError>;
    /// Advance by elapsed time, possibly taking zero or several steps.
    /// Outside Ready, return NotReady without advancing the match.
    fn advance(&mut self, elapsed: Duration) -> Result<(), SessionError>;

    /// These three reads are present exactly while Ready. Reading never advances time.
    fn local_player_id(&self) -> Option<PlayerId>;
    fn progress(&self) -> Option<Progress>;
    /// Read-only gameplay projection. A full backend checkpoint can contain more data.
    fn snapshot(&self) -> Option<&ArenaSnapshot>;
    /// Take unread final events in delivery order. A second drain without work is empty.
    fn drain_events(&mut self) -> Vec<GameEvent>;
}
