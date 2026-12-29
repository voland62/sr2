use std::collections::VecDeque;
use std::time::Duration;

use bevy_app::{App, FixedPreUpdate, FixedUpdate, Plugin};
use bevy_ecs::entity::{EntityMapper, MapEntities};
use bevy_ecs::prelude::*;
use lightyear_core::prelude::{LocalTimeline, Rollback, Tick};
use lightyear_inputs::client::{ClientInputPlugin, InputSystems};
use lightyear_inputs::config::InputConfig;
use lightyear_inputs::input_buffer::InputBuffer;
use lightyear_inputs::input_message::{
    ActionStateQueryData, ActionStateSequence, Compressed, InputSnapshot, message_start_tick,
};
use serde::{Deserialize, Serialize};
use sr2_arena_avian::{ArenaAvianSystems, ArenaUnitInput, LockstepTickGate};
use sr2_protocol::{MoveInput, TickInput, TickOrder};

/// Canonical per-tick player input transmitted over Lightyear's `InputChannel`.
///
/// Wraps [`sr2_protocol::TickInput`] directly so held axes, one-shot `Move`/`Cancel` orders,
/// and variable-length `UnitId` selections share one protocol definition across Lockstep & Rollback.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sr2TickInput(pub TickInput);

impl Sr2TickInput {
    pub fn from_held_and_orders(held: MoveInput, orders: Vec<TickOrder>) -> Self {
        let (bounded, _stats) = TickInput {
            held: held.clamped(),
            orders,
        }
        .into_bounded();
        Self(bounded)
    }

    pub fn to_arena_unit_input(&self) -> ArenaUnitInput {
        ArenaUnitInput::from_tick_input(self.0.clone())
    }
}

/// Action state component stored on every player unit (local and remote).
#[derive(Component, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sr2ActionState(pub Sr2TickInput);

impl ActionStateQueryData for Sr2ActionState {
    type Mut = &'static mut Self;
    type MutItemInner<'w> = &'w mut Self;
    type Main = Self;
    type Bundle = Self;

    fn as_read_only<'a, 'w: 'a, 's>(
        state: &'a <&'static mut Self as bevy_ecs::query::QueryData>::Item<'w, 's>,
    ) -> <&'static Self as bevy_ecs::query::QueryData>::Item<'a, 's> {
        state
    }

    fn into_inner<'w, 's>(
        mut_item: <Self::Mut as bevy_ecs::query::QueryData>::Item<'w, 's>,
    ) -> Self::MutItemInner<'w> {
        mut_item.into_inner()
    }

    fn as_mut(bundle: &mut Self::Bundle) -> Self::MutItemInner<'_> {
        bundle
    }

    fn base_value() -> Self::Bundle {
        Self::default()
    }
}

impl InputSnapshot for Sr2ActionState {
    fn decay_tick(&mut self, _tick_duration: Duration) {
        // Keep held movement input across predicted missing ticks, but clear one-shot orders
        // so predicted frames never re-issue an order that happened on an earlier tick.
        self.0.0.orders.clear();
    }
}

/// Marker component placed exclusively on the locally controlled player unit.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalInputMarker;

pub type Sr2InputBuffer = InputBuffer<Sr2ActionState, Sr2TickInput>;

/// Run-length compressed sequence of [`Sr2TickInput`] ticks serialized inside Lightyear `InputMessage`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sr2InputSequence {
    states: Vec<Compressed<Sr2TickInput>>,
}

impl MapEntities for Sr2InputSequence {
    fn map_entities<E: EntityMapper>(&mut self, _entity_mapper: &mut E) {}
}

impl ActionStateSequence for Sr2InputSequence {
    type Action = Sr2TickInput;
    type Snapshot = Sr2ActionState;
    type State = Sr2ActionState;
    type Marker = LocalInputMarker;

    fn len(&self) -> usize {
        self.states.len()
    }

    fn get_snapshots_from_message(
        self,
        _tick_duration: Duration,
    ) -> impl Iterator<Item = Compressed<Self::Snapshot>> {
        self.states.into_iter().map(|entry| match entry {
            Compressed::Absent => Compressed::Absent,
            Compressed::SameAsPrecedent => Compressed::SameAsPrecedent,
            Compressed::Input(input) => Compressed::Input(Sr2ActionState(input)),
        })
    }

    fn build_from_input_buffer(
        input_buffer: &InputBuffer<Self::Snapshot, Self::Action>,
        num_ticks: usize,
        end_tick: Tick,
    ) -> Option<Self> {
        let buffer_start_tick = input_buffer.start_tick?;
        let start_tick = core::cmp::max(message_start_tick(end_tick, num_ticks), buffer_start_tick);

        let start_state = input_buffer
            .get(start_tick)
            .map_or(Compressed::Absent, |snap| Compressed::Input(snap.0.clone()));

        let mut states =
            Vec::with_capacity((end_tick - start_tick).saturating_add(1).max(0) as usize);
        states.push(start_state);

        let mut tick = start_tick + 1;
        while tick <= end_tick {
            let state = match input_buffer.get(tick) {
                None => Compressed::Absent,
                Some(value) => match input_buffer.get(tick - 1u32) {
                    Some(prev) if prev == value => Compressed::SameAsPrecedent,
                    _ => Compressed::Input(value.0.clone()),
                },
            };
            states.push(state);
            tick = tick + 1;
        }

        Some(Self { states })
    }

    fn to_snapshot(state: &Sr2ActionState) -> Self::Snapshot {
        state.clone()
    }

    fn from_snapshot(state: &mut Sr2ActionState, snapshot: &Self::Snapshot) {
        *state = snapshot.clone();
    }
}

/// Queue of external `GameSession::submit` commands waiting to enter the next local tick.
#[derive(Resource, Clone, Debug, Default)]
pub struct LocalCommandInbox {
    pub held_input: MoveInput,
    pub pending_orders: VecDeque<TickOrder>,
    /// Wall-clock submissions in a paired experiment must retain the same target tick
    /// even when one simulation is stalled. Never used by normal client input.
    #[cfg(feature = "test-hooks")]
    pub scheduled: std::collections::BTreeMap<u64, sr2_protocol::session::Command>,
}

impl LocalCommandInbox {
    /// Captures the current held state and drains queued one-shot orders into one canonical [`TickInput`].
    pub fn take_tick_input(&mut self) -> TickInput {
        let orders: Vec<TickOrder> = self.pending_orders.drain(..).collect();
        let (bounded, _overflow) = TickInput {
            held: self.held_input.clamped(),
            orders,
        }
        .into_bounded();
        bounded
    }
}

/// Installs SR2's custom Lightyear input pipeline and bridges `Sr2ActionState` into `ArenaUnitInput`.
pub struct Sr2InputPlugin {
    pub packet_redundancy: u16,
}

impl Default for Sr2InputPlugin {
    fn default() -> Self {
        Self {
            packet_redundancy: 10,
        }
    }
}

impl Plugin for Sr2InputPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<LocalCommandInbox>();
        app.add_plugins(ClientInputPlugin::<Sr2InputSequence>::new(InputConfig {
            rebroadcast_inputs: false,
            packet_redundancy: self.packet_redundancy,
            send_interval: Duration::ZERO,
            ..Default::default()
        }));

        app.add_systems(
            FixedPreUpdate,
            write_local_commands_to_action_state.in_set(InputSystems::WriteClientInputs),
        );
        app.add_systems(
            FixedUpdate,
            copy_action_states_to_arena_inputs.in_set(ArenaAvianSystems::ApplyInputs),
        );
    }
}

fn write_local_commands_to_action_state(
    rollback: Option<Res<Rollback>>,
    gate: Option<Res<LockstepTickGate>>,
    mut inbox: ResMut<LocalCommandInbox>,
    mut local_units: Query<&mut Sr2ActionState, With<LocalInputMarker>>,
) {
    // In strict Lockstep mode, local inputs are produced & stamped once by the Lockstep
    // input ledger independently of FixedUpdate stepping to prevent deadlocks and re-reads.
    if rollback.is_some() || gate.is_some_and(|g| g.enabled) {
        return;
    }
    let Ok(mut action_state) = local_units.single_mut() else {
        return;
    };
    let next_order: Vec<TickOrder> = inbox.pending_orders.pop_front().into_iter().collect();
    action_state.0 = Sr2TickInput::from_held_and_orders(inbox.held_input, next_order);
}

fn copy_action_states_to_arena_inputs(
    local_timeline: Res<LocalTimeline>,
    origin_tick: Option<Res<crate::lightyear_session::SessionOriginTick>>,
    gate: Option<Res<LockstepTickGate>>,
    mut step_tick: ResMut<sr2_arena_avian::ArenaStepTick>,
    mut units: Query<(&Sr2ActionState, &mut ArenaUnitInput)>,
) {
    // In strict Lockstep mode, ArenaUnitInput and ArenaStepTick are written explicitly
    // from ContiguousInputLedger before admitting each verified tick.
    if gate.is_some_and(|g| g.enabled) {
        return;
    }
    if let Some(origin) = origin_tick {
        let raw = local_timeline.tick();
        step_tick.0 = origin.raw_to_gameplay(raw);
    }
    for (action_state, mut unit_input) in &mut units {
        *unit_input = action_state.0.to_arena_unit_input();
    }
}
