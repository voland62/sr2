//! Opt-in, test-only transport fault injector for `net-lightyear` `ch0` input messages.
//!
//! Disabled by default (`LightyearSessionConfig::test_fault_injector == None`).
//! When explicitly enabled by a test or harness scenario, intercepts inbound
//! [`super::ledger::Sr2LockstepWireMsg`] packets on the Matchbox `ch0` receive path
//! without modifying simulation logic, recording a deterministic delivery timeline.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use lightyear_core::time::Instant;
use serde::{Deserialize, Serialize};
use sr2_protocol::PlayerId;

use super::ledger::Sr2LockstepWireMsg;

/// Default bounded capacity for per-packet delivery diagnostic records in test builds.
pub const DEFAULT_DELIVERY_LOG_CAP: usize = 1024;

/// Declarative fault rule applied to inbound `ch0` input traffic in tests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransportFaultRule {
    /// Holds EVERY inbound message containing any tick in `[from_tick, to_tick]`
    /// (including all redundant copies and NACK repairs) until `delay_ms` has elapsed
    /// from the first observed arrival of any tick in that range.
    DelayTicks {
        from_tick: u64,
        to_tick: u64,
        delay_ms: u64,
    },
    /// Drops inbound `InputBatch` messages whose highest tick falls in `[from_tick, to_tick]`,
    /// up to `max_drops` dropped packets. Models burst loss longer than `packet_redundancy`.
    DropBurstTicks {
        from_tick: u64,
        to_tick: u64,
        max_drops: u32,
    },
    /// Holds inbound messages containing `hold_tick` until a message containing a tick
    /// `>= release_after_newer_tick` has been delivered first, then releases the older
    /// message out of order.
    ReorderHoldTick {
        hold_tick: u64,
        release_after_newer_tick: u64,
    },
    /// Delivers `extra_copies` duplicate copies of the first inbound message carrying `tick`.
    DuplicateTick {
        tick: u64,
        extra_copies: u8,
    },
    /// Holds EVERY inbound `InputBatch` and `InputRepair` message containing any tick in
    /// `[from_tick, to_tick]` (including all redundant copies and NACK repairs) until the
    /// local peer's calculated gameplay tick reaches `release_when_local_calc_ge`.
    /// Deterministic alternative to wall-clock delay for exact prediction-depth tests (e.g. T+2).
    HoldUntilLocalCalculated {
        from_tick: u64,
        to_tick: u64,
        release_when_local_calc_ge: u64,
    },
    /// Test-only negative-control hook: corrupts `target_player`'s `LinearVelocity.x` by
    /// `delta_vx_mm_per_sec / 1000.0` m/s immediately after stock Lightyear restores
    /// `at_restore_tick` during `RollbackSystems::Prepare` (fires once).
    CorruptVelocityAfterRestore {
        target_player: PlayerId,
        at_restore_tick: u64,
        delta_vx_mm_per_sec: i32,
    },
    /// Seeded application-layer network impairment profile (Task 1.5.8 / 1.6.6) applied to
    /// EVERY inbound `ch0` message (`InputBatch`, `InputNack`, `InputRepair`) so repairs and
    /// redundant copies also undergo realistic one-way delay, uniform jitter, and packet loss.
    NetworkProfile {
        seed: u64,
        one_way_delay_ms: u32,
        jitter_ms: u32,
        /// Loss probability in hundredths of a percent (`50` = `0.5%`, `200` = `2.0%`, `500` = `5.0%`).
        loss_percent_x100: u32,
    },
}

/// Summary counters of seeded application-layer network impairment applied by [`TransportFaultInjector`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppImpairmentStats {
    pub packets_seen: u64,
    pub packets_dropped: u64,
    pub packets_delayed: u64,
    pub applied_delays_ms: Vec<u64>,
}

/// Simple deterministic SplitMix64 PRNG for zero-dependency seeded network profile impairment.
#[inline]
fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Configuration for the test-only transport fault injector.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportFaultConfig {
    pub rules: Vec<TransportFaultRule>,
}

impl TransportFaultConfig {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

/// Single recorded event in the test fault injector's delivery timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultDeliveryEvent {
    pub wall_ms: u64,
    #[serde(default)]
    pub local_calc_tick: u64,
    pub from_player: PlayerId,
    pub action: String,
    pub msg_kind: String,
    pub ticks: Vec<u64>,
    pub detail: String,
}

struct DelayedPacket {
    release_at: Instant,
    from_player: PlayerId,
    msg: Sr2LockstepWireMsg,
    ticks: Vec<u64>,
    reason: String,
}

struct ReorderHeldPacket {
    release_after_newer_tick: u64,
    from_player: PlayerId,
    msg: Sr2LockstepWireMsg,
    ticks: Vec<u64>,
}

struct LocalCalcHeldPacket {
    release_when_local_calc_ge: u64,
    from_player: PlayerId,
    msg: Sr2LockstepWireMsg,
    ticks: Vec<u64>,
    reason: String,
}

/// Runtime state of the opt-in transport fault injector.
pub struct TransportFaultInjector {
    config: TransportFaultConfig,
    origin: Instant,
    /// First-seen timestamp per `DelayTicks` rule index so all copies/repairs release together.
    delay_rule_first_seen: BTreeMap<usize, Instant>,
    /// Drop counters per `DropBurstTicks` rule index.
    drop_rule_counts: BTreeMap<usize, u32>,
    /// Whether each `ReorderHoldTick` rule has already been released.
    reorder_rule_released: BTreeMap<usize, bool>,
    /// Whether each `DuplicateTick` rule has already fired.
    dup_rule_fired: BTreeMap<usize, bool>,
    delayed_queue: VecDeque<DelayedPacket>,
    local_calc_held: VecDeque<LocalCalcHeldPacket>,
    reorder_held: Vec<ReorderHeldPacket>,
    delivery_log: VecDeque<FaultDeliveryEvent>,
    delivery_log_cap: usize,
    delivery_log_dropped: u64,
    profile_rng_state: u64,
    app_impairment_stats: AppImpairmentStats,
}

impl TransportFaultInjector {
    pub fn new(config: TransportFaultConfig, origin: Instant) -> Self {
        Self::with_log_cap(config, origin, DEFAULT_DELIVERY_LOG_CAP)
    }

    pub fn with_log_cap(config: TransportFaultConfig, origin: Instant, log_cap: usize) -> Self {
        let initial_seed = config
            .rules
            .iter()
            .find_map(|r| match r {
                TransportFaultRule::NetworkProfile { seed, .. } => Some(*seed),
                _ => None,
            })
            .unwrap_or(0x5EED_1580);
        Self {
            config,
            origin,
            delay_rule_first_seen: BTreeMap::new(),
            drop_rule_counts: BTreeMap::new(),
            reorder_rule_released: BTreeMap::new(),
            dup_rule_fired: BTreeMap::new(),
            delayed_queue: VecDeque::new(),
            local_calc_held: VecDeque::new(),
            reorder_held: Vec::new(),
            delivery_log: VecDeque::new(),
            delivery_log_cap: log_cap.max(1),
            delivery_log_dropped: 0,
            profile_rng_state: initial_seed,
            app_impairment_stats: AppImpairmentStats::default(),
        }
    }

    pub fn app_impairment_stats(&self) -> &AppImpairmentStats {
        &self.app_impairment_stats
    }

    pub fn config(&self) -> &TransportFaultConfig {
        &self.config
    }

    pub fn delivery_log(&self) -> &VecDeque<FaultDeliveryEvent> {
        &self.delivery_log
    }

    pub fn drain_delivery_log(&mut self) -> Vec<FaultDeliveryEvent> {
        self.delivery_log.drain(..).collect()
    }

    pub fn delivery_log_dropped(&self) -> u64 {
        self.delivery_log_dropped
    }

    fn wall_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.origin).as_millis() as u64
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        now: Instant,
        local_calc_tick: u64,
        from_player: PlayerId,
        action: &str,
        msg: &Sr2LockstepWireMsg,
        ticks: Vec<u64>,
        detail: String,
    ) {
        if self.delivery_log.len() >= self.delivery_log_cap {
            self.delivery_log.pop_front();
            self.delivery_log_dropped += 1;
        }
        self.delivery_log.push_back(FaultDeliveryEvent {
            wall_ms: self.wall_ms(now),
            local_calc_tick,
            from_player,
            action: action.to_string(),
            msg_kind: msg.kind_label().to_string(),
            ticks,
            detail,
        });
    }

    /// Processes a batch of newly arrived `ch0` wire messages, returning messages ready
    /// for delivery now (including any previously delayed/reordered packets now due).
    pub fn process(
        &mut self,
        now: Instant,
        local_calc_tick: u64,
        incoming: Vec<(PlayerId, Sr2LockstepWireMsg)>,
    ) -> Vec<(PlayerId, Sr2LockstepWireMsg)> {
        let mut ready: Vec<(PlayerId, Sr2LockstepWireMsg)> = Vec::new();

        // 1. Release any time-delayed packets whose release deadline has passed.
        let mut still_delayed = VecDeque::new();
        while let Some(pkt) = self.delayed_queue.pop_front() {
            if now >= pkt.release_at {
                self.record(
                    now,
                    local_calc_tick,
                    pkt.from_player,
                    "released",
                    &pkt.msg,
                    pkt.ticks.clone(),
                    pkt.reason,
                );
                ready.push((pkt.from_player, pkt.msg));
            } else {
                still_delayed.push_back(pkt);
            }
        }
        self.delayed_queue = still_delayed;

        // 1b. Release any local-calculated-tick-held packets once local_calc_tick reaches threshold.
        let mut still_calc_held = VecDeque::new();
        while let Some(pkt) = self.local_calc_held.pop_front() {
            if local_calc_tick >= pkt.release_when_local_calc_ge {
                self.record(
                    now,
                    local_calc_tick,
                    pkt.from_player,
                    "released",
                    &pkt.msg,
                    pkt.ticks.clone(),
                    format!("{} (released at local_calc={local_calc_tick})", pkt.reason),
                );
                ready.push((pkt.from_player, pkt.msg));
            } else {
                still_calc_held.push_back(pkt);
            }
        }
        self.local_calc_held = still_calc_held;

        // 2. Evaluate newly arrived packets against configured fault rules.
        let profile_params = self.config.rules.iter().find_map(|r| match r {
            TransportFaultRule::NetworkProfile {
                one_way_delay_ms,
                jitter_ms,
                loss_percent_x100,
                ..
            } => Some((*one_way_delay_ms, *jitter_ms, *loss_percent_x100)),
            _ => None,
        });

        for (from_player, msg) in incoming {
            let ticks = msg.contained_ticks();
            let is_input_payload = matches!(
                msg,
                Sr2LockstepWireMsg::InputBatch { .. } | Sr2LockstepWireMsg::InputRepair { .. }
            );

            // Seeded application-layer network profile (applies to InputBatch, InputNack, and InputRepair).
            if let Some((base_delay_ms, jitter_ms, loss_x100)) = profile_params {
                self.app_impairment_stats.packets_seen += 1;
                if loss_x100 > 0 {
                    let roll = (splitmix64_next(&mut self.profile_rng_state) % 10_000) as u32;
                    if roll < loss_x100 {
                        self.app_impairment_stats.packets_dropped += 1;
                        self.record(
                            now,
                            local_calc_tick,
                            from_player,
                            "profile_dropped",
                            &msg,
                            ticks.clone(),
                            format!("app profile drop (loss={:.2}%)", f64::from(loss_x100) / 100.0),
                        );
                        continue;
                    }
                }
                let applied_delay_ms = if base_delay_ms > 0 || jitter_ms > 0 {
                    let span = i64::from(jitter_ms) * 2 + 1;
                    let jitter_offset = if jitter_ms > 0 {
                        (splitmix64_next(&mut self.profile_rng_state) % (span as u64)) as i64
                            - i64::from(jitter_ms)
                    } else {
                        0
                    };
                    (i64::from(base_delay_ms) + jitter_offset).max(0) as u64
                } else {
                    0
                };
                if self.app_impairment_stats.applied_delays_ms.len() < 4096 {
                    self.app_impairment_stats.applied_delays_ms.push(applied_delay_ms);
                }
                if applied_delay_ms > 0 {
                    self.app_impairment_stats.packets_delayed += 1;
                    let release_at = now + Duration::from_millis(applied_delay_ms);
                    let reason = format!(
                        "app profile delay {applied_delay_ms}ms (base={base_delay_ms}ms jitter=+-{jitter_ms}ms)"
                    );
                    self.record(
                        now,
                        local_calc_tick,
                        from_player,
                        "profile_delayed",
                        &msg,
                        ticks.clone(),
                        reason.clone(),
                    );
                    self.delayed_queue.push_back(DelayedPacket {
                        release_at,
                        from_player,
                        msg,
                        ticks,
                        reason,
                    });
                    continue;
                }
            }

            // Check DropBurstTicks (applies to InputBatch so NACK InputRepair can recover after burst).
            if matches!(msg, Sr2LockstepWireMsg::InputBatch { .. })
                && let Some(&max_tick) = ticks.iter().max()
            {
                let mut dropped = false;
                for (rule_idx, rule) in self.config.rules.iter().enumerate() {
                    if let TransportFaultRule::DropBurstTicks {
                        from_tick,
                        to_tick,
                        max_drops,
                    } = rule
                        && max_tick >= *from_tick
                        && max_tick <= *to_tick
                    {
                        let count = self.drop_rule_counts.entry(rule_idx).or_insert(0);
                        if *count < *max_drops {
                            *count += 1;
                            let drop_num = *count;
                            self.record(
                                now,
                                local_calc_tick,
                                from_player,
                                "dropped",
                                &msg,
                                ticks.clone(),
                                format!(
                                    "burst drop #{drop_num}/{max_drops} for max_tick={max_tick} in [{from_tick}..={to_tick}]"
                                ),
                            );
                            dropped = true;
                            break;
                        }
                    }
                }
                if dropped {
                    continue;
                }
            }

            // Check HoldUntilLocalCalculated (holds BOTH InputBatch and InputRepair so ALL copies
            // and NACK repairs of [from_tick..=to_tick] wait until local_calc_tick reaches threshold).
            if is_input_payload {
                let mut matched_hold: Option<(u64, u64, u64)> = None;
                for rule in &self.config.rules {
                    if let TransportFaultRule::HoldUntilLocalCalculated {
                        from_tick,
                        to_tick,
                        release_when_local_calc_ge,
                    } = rule
                        && local_calc_tick < *release_when_local_calc_ge
                        && ticks.iter().any(|&t| t >= *from_tick && t <= *to_tick)
                    {
                        matched_hold = Some((*from_tick, *to_tick, *release_when_local_calc_ge));
                        break;
                    }
                }
                if let Some((from_tick, to_tick, release_when_local_calc_ge)) = matched_hold {
                    let reason = format!(
                        "held ticks [{from_tick}..={to_tick}] until local_calc >= {release_when_local_calc_ge} (seen at local_calc={local_calc_tick})"
                    );
                    self.record(
                        now,
                        local_calc_tick,
                        from_player,
                        "delayed",
                        &msg,
                        ticks.clone(),
                        reason.clone(),
                    );
                    self.local_calc_held.push_back(LocalCalcHeldPacket {
                        release_when_local_calc_ge,
                        from_player,
                        msg: msg.clone(),
                        ticks: ticks.clone(),
                        reason,
                    });
                    continue;
                }
            }

            // Check DelayTicks (holds BOTH InputBatch and InputRepair so ALL copies are delayed).
            if is_input_payload {
                let mut delayed = false;
                for (rule_idx, rule) in self.config.rules.iter().enumerate() {
                    if let TransportFaultRule::DelayTicks {
                        from_tick,
                        to_tick,
                        delay_ms,
                    } = rule
                        && ticks.iter().any(|&t| t >= *from_tick && t <= *to_tick)
                    {
                        let first_seen = *self.delay_rule_first_seen.entry(rule_idx).or_insert(now);
                        let release_at = first_seen + Duration::from_millis(*delay_ms);
                        if now < release_at {
                            let reason = format!(
                                "delayed ticks [{from_tick}..={to_tick}] by {delay_ms}ms (release_at={}ms)",
                                self.wall_ms(release_at)
                            );
                            self.record(
                                now,
                                local_calc_tick,
                                from_player,
                                "delayed",
                                &msg,
                                ticks.clone(),
                                reason.clone(),
                            );
                            self.delayed_queue.push_back(DelayedPacket {
                                release_at,
                                from_player,
                                msg: msg.clone(),
                                ticks: ticks.clone(),
                                reason,
                            });
                            delayed = true;
                            break;
                        }
                    }
                }
                if delayed {
                    continue;
                }
            }

            // Check ReorderHoldTick (holds packets containing hold_tick until a strictly newer packet delivers).
            if is_input_payload {
                let mut matched_reorder: Option<(u64, u64)> = None;
                for (rule_idx, rule) in self.config.rules.iter().enumerate() {
                    if let TransportFaultRule::ReorderHoldTick {
                        hold_tick,
                        release_after_newer_tick,
                    } = rule
                    {
                        let already_released =
                            self.reorder_rule_released.get(&rule_idx).copied().unwrap_or(false);
                        if !already_released
                            && ticks.contains(hold_tick)
                            && ticks.iter().all(|&t| t < *release_after_newer_tick)
                        {
                            matched_reorder = Some((*hold_tick, *release_after_newer_tick));
                            break;
                        }
                    }
                }
                if let Some((hold_tick, release_after_newer_tick)) = matched_reorder {
                    self.record(
                        now,
                        local_calc_tick,
                        from_player,
                        "reordered_held",
                        &msg,
                        ticks.clone(),
                        format!(
                            "holding older packet with tick {hold_tick} until tick >= {release_after_newer_tick} arrives first"
                        ),
                    );
                    self.reorder_held.push(ReorderHeldPacket {
                        release_after_newer_tick,
                        from_player,
                        msg: msg.clone(),
                        ticks: ticks.clone(),
                    });
                    continue;
                }
            }

            // Deliver this message (and if it triggers a ReorderHoldTick release, strip the held
            // tick from this newer batch's redundant copy so the held older packet genuinely fills
            // an out-of-order hole when released right after).
            let mut msg_to_deliver = msg.clone();
            let mut stripped_ticks: Vec<u64> = Vec::new();
            if let Some(&max_tick) = ticks.iter().max()
                && !self.reorder_held.is_empty()
                && let Sr2LockstepWireMsg::InputBatch { entries, .. } = &mut msg_to_deliver
            {
                let ticks_to_strip: Vec<u64> = self
                    .config
                    .rules
                    .iter()
                    .enumerate()
                    .filter_map(|(rule_idx, rule)| match rule {
                        TransportFaultRule::ReorderHoldTick {
                            hold_tick,
                            release_after_newer_tick,
                        } if !self
                            .reorder_rule_released
                            .get(&rule_idx)
                            .copied()
                            .unwrap_or(false)
                            && max_tick >= *release_after_newer_tick =>
                        {
                            Some(*hold_tick)
                        }
                        _ => None,
                    })
                    .collect();
                if !ticks_to_strip.is_empty() {
                    entries.retain(|(t, _)| {
                        if ticks_to_strip.contains(t) {
                            stripped_ticks.push(*t);
                            false
                        } else {
                            true
                        }
                    });
                }
            }
            let delivered_ticks = msg_to_deliver.contained_ticks();

            let mut extra_dups = 0u8;
            if is_input_payload {
                for (rule_idx, rule) in self.config.rules.iter().enumerate() {
                    if let TransportFaultRule::DuplicateTick { tick, extra_copies } = rule
                        && ticks.contains(tick)
                        && !self.dup_rule_fired.get(&rule_idx).copied().unwrap_or(false)
                    {
                        self.dup_rule_fired.insert(rule_idx, true);
                        extra_dups = *extra_copies;
                        break;
                    }
                }
            }

            let delivery_detail = if stripped_ticks.is_empty() {
                "normal delivery".to_string()
            } else {
                format!(
                    "newer packet delivered before older held tick(s) {stripped_ticks:?}"
                )
            };
            self.record(
                now,
                local_calc_tick,
                from_player,
                "delivered",
                &msg_to_deliver,
                delivered_ticks.clone(),
                delivery_detail,
            );
            ready.push((from_player, msg_to_deliver.clone()));

            for copy_idx in 1..=extra_dups {
                self.record(
                    now,
                    local_calc_tick,
                    from_player,
                    "duplicated",
                    &msg_to_deliver,
                    delivered_ticks.clone(),
                    format!("injected duplicate #{copy_idx}/{extra_dups}"),
                );
                ready.push((from_player, msg_to_deliver.clone()));
            }

            // If this delivered packet satisfies any ReorderHoldTick trigger, release held older packets AFTER it.
            if let Some(&max_delivered_tick) = ticks.iter().max()
                && !self.reorder_held.is_empty()
            {
                let held_items = std::mem::take(&mut self.reorder_held);
                let mut remaining = Vec::new();
                for held in held_items {
                    if max_delivered_tick >= held.release_after_newer_tick {
                        // Mark matching rules released so future packets are not re-held.
                        for (rule_idx, rule) in self.config.rules.iter().enumerate() {
                            if let TransportFaultRule::ReorderHoldTick {
                                release_after_newer_tick,
                                ..
                            } = rule
                                && *release_after_newer_tick == held.release_after_newer_tick
                            {
                                self.reorder_rule_released.insert(rule_idx, true);
                            }
                        }
                        self.record(
                            now,
                            local_calc_tick,
                            held.from_player,
                            "reordered_released",
                            &held.msg,
                            held.ticks.clone(),
                            format!(
                                "released older packet AFTER newer tick {max_delivered_tick} was delivered"
                            ),
                        );
                        ready.push((held.from_player, held.msg));
                    } else {
                        remaining.push(held);
                    }
                }
                self.reorder_held = remaining;
            }
        }

        ready
    }
}
