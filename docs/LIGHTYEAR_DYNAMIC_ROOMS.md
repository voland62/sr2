# SR2 Lightyear Dynamic Rooms & Coordinator Migration (Phase 1.6 · Task 1.6.3)

This document summarizes the dynamic room membership, late-join catch-up, epoch transition, and coordinator (host) migration architecture implemented in `LightyearAvianSession`, together with reproducible verification commands and known limitations.

## 1. Architecture & Lightyear 0.31 P2P Constraint

Lightyear `0.31.0` `P2PSession` maintains an internal monotonic `generation` counter incremented on `P2PStart` and not reset on `P2PStop`, dropping packets from mismatched generations. Because a late-joining peer starts at `generation = 1` while existing peers would advance to `generation = 2`, calling `P2PStop` + `P2PStart` in-place cannot admit newcomers cleanly.

To solve this strictly within the single `LightyearAvianSession` backend (single Bevy ECS + Avian 3D world over real Matchbox WebRTC `ch0` + `ch1` DataChannels):

1. **Preserved WebRTC Transport (`ch0`/`ch1`)**:
   - `MatchboxP2PTransport` stays open across epoch transitions; established peer WebRTC DataChannels are never torn down when membership changes.
   - All `ch0` (unordered unreliable Lightyear `Link`) packets are framed with an explicit 10-byte epoch header `[b'S', b'E', epoch_le_u64]` (`wrap_ch0_epoch_packet` / `unwrap_ch0_epoch_packet`). Packets from stale epochs, non-roster peers, or disconnected `PeerId`s are dropped before reaching Lightyear and counted in `DynamicRoomStats`.
2. **Deterministic Coordinator Election & Anti-Usurpation**:
   - The active room coordinator (host) is deterministically `elect_room_coordinator(roster) = roster.iter().min().copied()`.
   - Newcomers cannot appoint themselves coordinator or spoof `from_player` identities (`ch1` control handlers verify `from_player == player_id` against the peer's negotiated `PeerId -> PlayerId` binding and reject unauthorized proposals/commits).
3. **Self-Verifying `ArenaWorldCheckpoint` & Markovian Avian Stepping**:
   - `crates/arena-avian/src/checkpoint.rs` captures and restores the full deterministic gameplay/physics state: tick, tick rate, room seed, next order sequence, per-player `PlayerId`, slot, `color_index`, position, rotation, linear/angular velocity, active RTS move target, and order deduplication state, verified by both `state_hash` and `extended_state_hash`.
   - `SolverConfig { warm_start_coefficient: 0.0, .. }` and planar `LockedAxes::ROTATION_LOCKED.lock_translation_y()` make Avian 3D stepping strictly Markovian across checkpoint restores, guaranteeing bit-exact `state_hash` and `extended_state_hash` parity between continuous simulation and restored + tail-replayed worlds.
4. **Non-Blocking Late-Join Catch-Up & Agreed Activation Tick (`T_activate`)**:
   - Existing peers continue advancing normally while a newcomer catches up.
   - The coordinator serves a `JoinCatchupBundle` containing a bounded confirmed checkpoint (`snapshot_tick`) plus the immutable confirmed command tail up to `tail_tick`, along with expected `state_hash` and `extended_state_hash`.
   - The newcomer verifies the checkpoint, deterministically replays the command tail through Bevy + Avian (`replay_checkpoint_tail`), validates bit-exact hashes, and replies `JoinCatchupReady`.
   - The coordinator proposes a single agreed activation tick `T_activate` for `epoch + 1` (`EpochProposal`). Existing peers reach `confirmed >= T_activate` (re-proposing if already ahead), report `EpochReady` with their verified pre-change hashes, and transition atomically on `EpochCommit` by recreating the headless Bevy + Avian + Lightyear `App` from the verified `T_activate` checkpoint with the updated roster and `generation = 1`.
   - Pending user inputs and RTS orders submitted during the brief activation barrier are buffered and executed exact-once in the new epoch without duplicating pre-transition `GameEvent::OrderApplied` events.
5. **Graceful Leave, Crash Detection, Split-Brain Quorum Protection, & Host Migration**:
   - Graceful departures send `ControlMessage::Leaving { epoch, player_id }` (only accepted for `epoch == self.epoch` from the departing player itself; past/future epochs are dropped).
   - Abrupt crashes (`SIGKILL`) trigger local `MatchboxTransportEvent::PeerDisconnected`. Remote claims in `RecoveryState` or `EpochCommit` never overwrite locally observed connection truth; an incoming removal `EpochCommit` that races ahead of local `PeerDisconnected` is deferred briefly without mutating state or publishing events, and is dropped as unauthorized if the supposedly removed peer remains live past the grace window.
   - **Split-Brain Quorum Rule (`evaluate_recovery_quorum`)**:
     - If **all** departed players are locally proven graceful exits (`ControlMessage::Leaving` for the current epoch), any non-empty surviving subset—including `2 -> 1` solo continuation—may advance to `epoch + 1`.
     - If **any** departure is ungraceful / unclear link loss, migrating to `epoch + 1` requires a **strict majority** of the non-gracefully-departed roster (`surviving_count * 2 > effective_base_count`). Thus `2 of 3`, `3 of 4`, and `5 of 6` recover cleanly, whereas `1+1` disconnects, `2+2` partitions, and minorities fail closed (`SessionState::Failed`) with explicit diagnostics rather than creating two competing epochs.
   - Surviving peers require **exact agreement** on `departed_players`, **mandatory presence and bit-exact equality** of both `state_hash` and `extended_state_hash` at `T_common` across **every** survivor, verified donor checkpoint + contiguous deterministic replay up to `T_recover >= local_confirmed` (never rolling back confirmed ticks), and complete commit validation before publishing any recovery tail events.
6. **Signaling Loss Resilience (NET-12)**:
   - `MatchboxP2PTransport` uses `ObservedSignallerBuilder` to track auxiliary signaling WebSocket status (`SignalingStatus::Connected` -> `SignalingStatus::Lost` + diagnostic `signaling_error`) independently from established WebRTC DataChannels.
   - Active rooms continue exchanging inputs/orders and advancing confirmed ticks after `sr2-signaling` terminates; newcomers attempting to join fail cleanly with `SessionState::Failed` and `SignalingStatus::Lost`.

## 2. Verification Commands

### Unit & Integration Tests (`sr2-arena-avian`, `sr2-networking`, `sr2-p2p-harness`)

```bash
CARGO_INCREMENTAL=0 cargo test --locked -p sr2-arena-avian
CARGO_INCREMENTAL=0 cargo test --locked -p sr2-networking --no-default-features --features "net-lightyear,test-hooks"
CARGO_INCREMENTAL=0 cargo test --locked -p sr2-p2p-harness --no-default-features --features net-lightyear
```

### Multi-Process NET-01…NET-12 Matrices (Real OS Processes + `sr2-signaling` + Matchbox WebRTC)

List scenarios:
```bash
./target/debug/sr2-p2p-harness --provider lightyear --mode process --sync rollback --suite net --list
./target/debug/sr2-p2p-harness --provider lightyear --mode process --sync lockstep --suite net --list
```

Full **Rollback** NET-01…NET-12 matrix:
```bash
./target/debug/sr2-p2p-harness \
  --provider lightyear --mode process --sync rollback --suite net \
  --tick-rate 30 --input-delay 1 --prediction-window 4 --seed 12345 \
  --save-artifacts --artifacts-dir target/test-artifacts/p2p/kp4-final-net-rollback
```

Full **Lockstep** NET-01…NET-12 matrix:
```bash
./target/debug/sr2-p2p-harness \
  --provider lightyear --mode process --sync lockstep --suite net \
  --tick-rate 30 --input-delay 1 --prediction-window 0 --seed 12345 \
  --save-artifacts --artifacts-dir target/test-artifacts/p2p/kp4-final-net-lockstep
```

Single scenario filter (e.g., `NET-12` or `NET-08`):
```bash
./target/debug/sr2-p2p-harness \
  --provider lightyear --mode process --sync rollback --suite net --scenario NET-12 \
  --tick-rate 30 --input-delay 1 --prediction-window 4 --seed 12345 --save-artifacts
```

## 3. Observed Scope & Limitations

- **Brief Activation Barrier Pause**: While existing peers continue advancing during newcomer catch-up replay, stepping pauses briefly once `confirmed == T_activate` while `EpochReady` / `EpochCommit` and the synchronized `P2PStart` barrier complete (typically ~50–105 ms on local WebRTC crash/migration and ~640–1390 ms on multi-peer late-join catch-up).
- **No Speculative Stepping Across Epoch Boundaries**: Predictions are never extrapolated across an epoch boundary; every epoch transition starts cleanly from a verified confirmed checkpoint.
- **No Automatic Signaling Reconnect**: Consistent with Phase 1.5/1.6 requirements, after `sr2-signaling` dies existing WebRTC DataChannels remain active while new peers cannot join until signaling is restored and peers reconnect.
- **Bounded History Window**: `ConfirmedWorldHistory` retains a bounded rolling window of confirmed checkpoints and confirmed per-tick input tails (default 128 ticks, checkpoint stride 8). A peer that cannot be caught up within the bounded window or diverges on hash verification fails closed with an explicit `SessionError::Rejected` / `SessionError::Connection` rather than silently forking.
- **Split-Brain Guarantee Boundary**: Strict-majority recovery prevents silent split-brain on clean network partitions (`1+1`, `2+2`, minorities) and rejects forged removals of live peers by requiring local disconnect proof and hash-verified state continuity. It is a room-coordination protocol for cooperative P2P matches, **not** a full Byzantine or arbitrary-fault distributed consensus protocol (such as Raft/PBFT): asymmetric/flapping partial connectivity where survivors permanently disagree on membership fails closed via timeout rather than guaranteeing liveness.
- **Default Backend Unchanged**: `net-reference` remains the default game client backend; dynamic rooms are enabled via `LightyearSessionConfig::dynamic_membership` on `net-lightyear`.
