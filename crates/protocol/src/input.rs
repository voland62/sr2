//! Deterministic per-tick input contract for Phase 1.6 Lockstep and Rollback sessions.
//!
//! Separates continuous held actions ([`MoveInput`]) from discrete one-shot orders
//! ([`TickOrder`]), distinguishes explicit empty input from missing remote input
//! ([`TickInputSlot`]), and enforces canonical ordering, duplicate suppression, and
//! hard size/count bounds.

use serde::{Deserialize, Serialize};

use crate::MoveInput;

/// Stable gameplay identifier for a controllable unit (independent of ECS `Entity` IDs).
pub type UnitId = u64;

/// Maximum number of one-shot orders accepted in a single player's tick input.
pub const MAX_ORDERS_PER_TICK: usize = 8;

/// Maximum number of target `UnitId`s allowed inside a single group RTS order.
pub const MAX_UNITS_PER_ORDER: usize = 64;

/// Maximum estimated encoded payload byte budget of a single player's [`TickInput`].
pub const MAX_TICK_INPUT_BYTES: usize = 2048;

/// Discrete one-shot order payload carried inside [`TickOrder`].
///
/// Uses standard externally-tagged `serde` representation so it round-trips cleanly
/// across both JSON and non-self-describing binary codecs (such as Lightyear's `postcard`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OneShotOrderKind {
    /// Navigate selected unit(s) to arena XZ coordinates.
    Move { target: [f32; 2] },
    /// Cancel any active navigation/order on selected unit(s).
    Cancel,
}

/// One-shot order issued by a player on a specific simulation tick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickOrder {
    /// Stable monotonic per-player order identifier used for deduplication and `OrderApplied` events.
    pub id: u64,
    /// Target gameplay unit IDs (sorted and deduplicated). Empty means the player's primary unit.
    #[serde(default)]
    pub units: Vec<UnitId>,
    /// Order semantics and parameters.
    pub kind: OneShotOrderKind,
}

impl TickOrder {
    pub fn move_primary(id: u64, target: [f32; 2]) -> Self {
        Self {
            id,
            units: Vec::new(),
            kind: OneShotOrderKind::Move { target },
        }
    }

    pub fn move_units(id: u64, units: Vec<UnitId>, target: [f32; 2]) -> Self {
        Self {
            id,
            units,
            kind: OneShotOrderKind::Move { target },
        }
    }

    pub fn cancel_primary(id: u64) -> Self {
        Self {
            id,
            units: Vec::new(),
            kind: OneShotOrderKind::Cancel,
        }
    }

    pub fn cancel_units(id: u64, units: Vec<UnitId>) -> Self {
        Self {
            id,
            units,
            kind: OneShotOrderKind::Cancel,
        }
    }

    /// Returns `true` if this order targets `unit_id` (empty `units` targets the player's primary unit).
    pub fn targets_unit(&self, unit_id: UnitId) -> bool {
        self.units.is_empty() || self.units.binary_search(&unit_id).is_ok()
    }
}

/// Validation failure returned by [`TickInput::canonicalize_strict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickInputError {
    TooManyOrders { count: usize, max: usize },
    TooManyUnits { order_id: u64, count: usize, max: usize },
    NonFiniteTarget { order_id: u64 },
    SerializedTooLarge { bytes: usize, max: usize },
}

/// Deterministic overflow/sanitization counters returned by [`TickInput::into_bounded`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickInputOverflowStats {
    pub duplicate_orders_removed: usize,
    pub dropped_orders: usize,
    pub duplicate_units_removed: usize,
    pub dropped_units: usize,
    pub dropped_invalid_orders: usize,
}

impl TickInputOverflowStats {
    pub fn had_overflow(&self) -> bool {
        self.dropped_orders > 0 || self.dropped_units > 0 || self.dropped_invalid_orders > 0
    }
}

/// Complete deterministic input for one player on one simulation tick.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TickInput {
    /// Continuous held movement/turn axes (zeroes represent explicit neutral held input).
    pub held: MoveInput,
    /// Discrete one-shot orders applied once on this tick in ascending `order.id` order.
    #[serde(default)]
    pub orders: Vec<TickOrder>,
}

impl TickInput {
    /// Explicit empty input for a tick (distinct from [`TickInputSlot::Missing`]).
    pub fn empty() -> Self {
        Self {
            held: MoveInput::default(),
            orders: Vec::new(),
        }
    }

    /// Returns `true` when held input is neutral (no drive and no aim target) and no one-shot orders are present.
    pub fn is_empty(&self) -> bool {
        self.held.is_zero() && self.held.aim_yaw_q.is_none() && self.orders.is_empty()
    }

    /// Deterministic wire-size estimate in bytes (independent of JSON vs binary codec).
    pub fn estimated_wire_bytes(&self) -> usize {
        // 4 bytes held axes + 1..3 bytes optional aim_yaw_q + 2 bytes order count
        let aim_bytes = if self.held.aim_yaw_q.is_some() { 3 } else { 1 };
        let mut bytes = 6usize + aim_bytes;
        for order in &self.orders {
            // 8 bytes id + 1 byte kind tag + 8 bytes payload + 2 bytes unit count + 8 bytes per UnitId
            let kind_bytes = match order.kind {
                OneShotOrderKind::Move { .. } => 8,
                OneShotOrderKind::Cancel => 0,
            };
            bytes = bytes
                .saturating_add(11)
                .saturating_add(kind_bytes)
                .saturating_add(order.units.len().saturating_mul(8));
        }
        bytes
    }

    /// Canonicalizes and strictly validates all bounds, rejecting overflow or non-finite values.
    ///
    /// Canonicalization rules:
    /// - `held` axes are clamped to `[-1, 1]`.
    /// - Within each order, `units` are sorted ascending and deduplicated before checking `MAX_UNITS_PER_ORDER`.
    /// - Orders are sorted stably by ascending `id` and duplicate `id`s are deduplicated (keeping the first).
    /// - Serialized size must not exceed `MAX_TICK_INPUT_BYTES`.
    pub fn canonicalize_strict(mut self) -> Result<Self, TickInputError> {
        self.held = self.held.clamped();

        for order in &mut self.orders {
            if let OneShotOrderKind::Move { target } = &mut order.kind {
                if !target[0].is_finite() || !target[1].is_finite() {
                    return Err(TickInputError::NonFiniteTarget { order_id: order.id });
                }
                // Canonicalize -0.0 to +0.0 for cross-platform bit stability.
                if target[0] == 0.0 {
                    target[0] = 0.0;
                }
                if target[1] == 0.0 {
                    target[1] = 0.0;
                }
            }
            order.units.sort_unstable();
            order.units.dedup();
            if order.units.len() > MAX_UNITS_PER_ORDER {
                return Err(TickInputError::TooManyUnits {
                    order_id: order.id,
                    count: order.units.len(),
                    max: MAX_UNITS_PER_ORDER,
                });
            }
        }

        // Stable sort by order ID, then deduplicate identical IDs (first occurrence wins).
        self.orders.sort_by_key(|o| o.id);
        self.orders.dedup_by_key(|o| o.id);

        if self.orders.len() > MAX_ORDERS_PER_TICK {
            return Err(TickInputError::TooManyOrders {
                count: self.orders.len(),
                max: MAX_ORDERS_PER_TICK,
            });
        }

        let encoded_len = self.estimated_wire_bytes();
        if encoded_len > MAX_TICK_INPUT_BYTES {
            return Err(TickInputError::SerializedTooLarge {
                bytes: encoded_len,
                max: MAX_TICK_INPUT_BYTES,
            });
        }

        Ok(self)
    }

    /// Deterministically canonicalizes and enforces hard overflow caps by dropping invalid orders,
    /// truncating excess `units` past `MAX_UNITS_PER_ORDER`, and keeping the earliest
    /// `MAX_ORDERS_PER_TICK` unique orders by ascending `order.id`.
    pub fn into_bounded(mut self) -> (Self, TickInputOverflowStats) {
        let mut stats = TickInputOverflowStats::default();
        self.held = self.held.clamped();

        let mut valid_orders = Vec::with_capacity(self.orders.len());
        for mut order in self.orders {
            if let OneShotOrderKind::Move { target } = &mut order.kind {
                if !target[0].is_finite() || !target[1].is_finite() {
                    stats.dropped_invalid_orders += 1;
                    continue;
                }
                if target[0] == 0.0 {
                    target[0] = 0.0;
                }
                if target[1] == 0.0 {
                    target[1] = 0.0;
                }
            }
            let raw_units = order.units.len();
            order.units.sort_unstable();
            order.units.dedup();
            stats.duplicate_units_removed += raw_units - order.units.len();
            if order.units.len() > MAX_UNITS_PER_ORDER {
                stats.dropped_units += order.units.len() - MAX_UNITS_PER_ORDER;
                order.units.truncate(MAX_UNITS_PER_ORDER);
            }
            valid_orders.push(order);
        }

        valid_orders.sort_by_key(|o| o.id);
        let pre_dedup = valid_orders.len();
        valid_orders.dedup_by_key(|o| o.id);
        stats.duplicate_orders_removed = pre_dedup - valid_orders.len();

        if valid_orders.len() > MAX_ORDERS_PER_TICK {
            stats.dropped_orders = valid_orders.len() - MAX_ORDERS_PER_TICK;
            valid_orders.truncate(MAX_ORDERS_PER_TICK);
        }

        self.orders = valid_orders;

        // Enforce wire byte budget deterministically by dropping tail orders if needed.
        while !self.orders.is_empty() && self.estimated_wire_bytes() > MAX_TICK_INPUT_BYTES {
            self.orders.pop();
            stats.dropped_orders += 1;
        }

        (self, stats)
    }
}

/// Explicit distinction between an unreceived remote tick input and a received (possibly empty) input.
///
/// Lockstep must never substitute [`TickInputSlot::Missing`] with [`TickInput::empty()`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TickInputSlot {
    #[default]
    Missing,
    Received(TickInput),
}

impl TickInputSlot {
    pub fn is_received(&self) -> bool {
        matches!(self, Self::Received(_))
    }

    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }

    pub fn as_received(&self) -> Option<&TickInput> {
        match self {
            Self::Missing => None,
            Self::Received(input) => Some(input),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_empty_input_is_distinct_from_missing_slot() {
        let missing = TickInputSlot::Missing;
        let received_empty = TickInputSlot::Received(TickInput::empty());
        assert_ne!(missing, received_empty);
        assert!(missing.is_missing());
        assert!(!missing.is_received());
        assert!(received_empty.is_received());
        assert!(received_empty.as_received().unwrap().is_empty());

        let m_json = serde_json::to_string(&missing).unwrap();
        let e_json = serde_json::to_string(&received_empty).unwrap();
        assert_ne!(m_json, e_json);
        assert_eq!(serde_json::from_str::<TickInputSlot>(&m_json).unwrap(), missing);
        assert_eq!(
            serde_json::from_str::<TickInputSlot>(&e_json).unwrap(),
            received_empty
        );
    }

    #[test]
    fn tick_input_roundtrip_held_move_cancel_and_variable_unit_ids() {
        for unit_counts in [0usize, 1, 5, MAX_UNITS_PER_ORDER] {
            let units: Vec<UnitId> = (0..unit_counts as u64).map(|i| 1000 + i).collect();
            let input = TickInput {
                held: MoveInput {
                    forward: 1,
                    strafe: -1,
                    turn: 1,
                    world_relative: true,
                    aim_yaw_q: Some(1234),
                },
                orders: vec![
                    TickOrder::move_units(20, units.clone(), [8.25, -6.5]),
                    TickOrder::cancel_units(10, units),
                ],
            }
            .canonicalize_strict()
            .expect("canonicalize valid tick input");

            // Orders must be stably ordered by ascending ID (10 before 20).
            assert_eq!(input.orders.len(), 2);
            assert_eq!(input.orders[0].id, 10);
            assert_eq!(input.orders[1].id, 20);
            assert!(matches!(input.orders[0].kind, OneShotOrderKind::Cancel));
            assert!(matches!(
                input.orders[1].kind,
                OneShotOrderKind::Move { target } if target == [8.25, -6.5]
            ));

            let json = serde_json::to_string(&input).expect("serialize TickInput");
            assert!(input.estimated_wire_bytes() <= MAX_TICK_INPUT_BYTES);
            let decoded: TickInput = serde_json::from_str(&json).expect("deserialize TickInput");
            assert_eq!(decoded, input);
        }
    }

    #[test]
    fn byte_budget_limit_rejects_and_bounds_large_multi_order_payloads() {
        // 5 orders * 64 units * 8 bytes = 2560+ bytes > MAX_TICK_INPUT_BYTES (2048),
        // while staying within MAX_ORDERS_PER_TICK (8) and MAX_UNITS_PER_ORDER (64).
        let huge = TickInput {
            held: MoveInput::default(),
            orders: (1..=5u64)
                .map(|id| {
                    TickOrder::move_units(
                        id,
                        (0..MAX_UNITS_PER_ORDER as u64).map(|u| id * 1000 + u).collect(),
                        [1.0, 2.0],
                    )
                })
                .collect(),
        };
        assert!(matches!(
            huge.clone().canonicalize_strict(),
            Err(TickInputError::SerializedTooLarge { .. })
        ));
        let (bounded, stats) = huge.into_bounded();
        assert!(bounded.estimated_wire_bytes() <= MAX_TICK_INPUT_BYTES);
        assert!(stats.dropped_orders > 0);
        assert!(bounded.canonicalize_strict().is_ok());
    }

    #[test]
    fn canonicalize_sorts_deduplicates_orders_and_units_deterministically() {
        let a = TickInput {
            held: MoveInput {
                forward: 5,
                strafe: -9,
                turn: 0,
                world_relative: false,
                aim_yaw_q: Some(i16::MIN),
            },
            orders: vec![
                TickOrder::move_units(50, vec![300, 100, 200, 100], [-0.0, 4.0]),
                TickOrder::cancel_units(10, vec![9, 3, 9]),
                TickOrder::move_primary(50, [99.0, 99.0]), // duplicate order id 50
            ],
        };
        let canon = a.canonicalize_strict().expect("valid after dedup");
        assert_eq!(
            canon.held,
            MoveInput {
                forward: 1,
                strafe: -1,
                turn: 0,
                world_relative: false,
                aim_yaw_q: Some(crate::AIM_YAW_QUANT_MAX),
            }
        );
        assert_eq!(canon.orders.len(), 2);
        assert_eq!(canon.orders[0].id, 10);
        assert_eq!(canon.orders[0].units, vec![3, 9]);
        assert_eq!(canon.orders[1].id, 50);
        assert_eq!(canon.orders[1].units, vec![100, 200, 300]);
        assert!(canon.orders[1].targets_unit(200));
        assert!(!canon.orders[1].targets_unit(999));
        // -0.0 normalized to +0.0
        if let OneShotOrderKind::Move { target } = canon.orders[1].kind {
            assert_eq!(target[0].to_bits(), 0.0f32.to_bits());
        } else {
            panic!("expected Move");
        }
    }

    #[test]
    fn strict_rejects_overflow_and_non_finite_while_bounded_caps_deterministically() {
        // 1. Non-finite target
        let bad_float = TickInput {
            held: MoveInput::default(),
            orders: vec![TickOrder::move_primary(1, [f32::NAN, 1.0])],
        };
        assert_eq!(
            bad_float.clone().canonicalize_strict(),
            Err(TickInputError::NonFiniteTarget { order_id: 1 })
        );
        let (bounded, stats) = bad_float.into_bounded();
        assert!(bounded.orders.is_empty());
        assert_eq!(stats.dropped_invalid_orders, 1);

        // 2. Too many orders (> MAX_ORDERS_PER_TICK)
        let too_many_orders = TickInput {
            held: MoveInput::default(),
            orders: (1..=(MAX_ORDERS_PER_TICK as u64 + 3))
                .rev()
                .map(|id| TickOrder::move_primary(id, [id as f32, 0.0]))
                .collect(),
        };
        assert_eq!(
            too_many_orders.clone().canonicalize_strict(),
            Err(TickInputError::TooManyOrders {
                count: MAX_ORDERS_PER_TICK + 3,
                max: MAX_ORDERS_PER_TICK,
            })
        );
        let (bounded, stats) = too_many_orders.into_bounded();
        assert_eq!(bounded.orders.len(), MAX_ORDERS_PER_TICK);
        assert_eq!(stats.dropped_orders, 3);
        assert!(stats.had_overflow());
        assert_eq!(bounded.orders[0].id, 1);
        assert_eq!(bounded.orders[MAX_ORDERS_PER_TICK - 1].id, MAX_ORDERS_PER_TICK as u64);

        // 3. Too many units (> MAX_UNITS_PER_ORDER)
        let too_many_units = TickInput {
            held: MoveInput::default(),
            orders: vec![TickOrder::move_units(
                7,
                (0..(MAX_UNITS_PER_ORDER as u64 + 5)).rev().collect(),
                [1.0, 2.0],
            )],
        };
        assert_eq!(
            too_many_units.clone().canonicalize_strict(),
            Err(TickInputError::TooManyUnits {
                order_id: 7,
                count: MAX_UNITS_PER_ORDER + 5,
                max: MAX_UNITS_PER_ORDER,
            })
        );
        let (bounded, stats) = too_many_units.into_bounded();
        assert_eq!(bounded.orders[0].units.len(), MAX_UNITS_PER_ORDER);
        assert_eq!(stats.dropped_units, 5);
        assert_eq!(bounded.orders[0].units[0], 0);
        assert_eq!(
            bounded.orders[0].units[MAX_UNITS_PER_ORDER - 1],
            (MAX_UNITS_PER_ORDER - 1) as u64
        );
    }
}
