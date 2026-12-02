//! Canonical Hybrid Logical Clock (HLC) + SHA-256 `G-Set` operation-log reducer.
//!
//! Lean 4 theorem `TrustStack.MasterLaw.masterStepClamped_not_comm` proves that
//! clamped `[0, 1]` Master Law updates do **not** commute as a state-based CRDT.
//! Paired with Turso Sync's Last-Push-Wins / rollback-and-replay semantics,
//! multi-device edge clients must converge via an idempotent, content-addressed
//! `G-Set` of validation operations ordered by `(wall_ms, logical, event_id)`.

use crate::master_law::{MasterLawError, MasterLawParams};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Fixed-point nanounit scale matching [`MasterLawParams::FIXED_SCALE`].
pub const FIXED_SCALE: i64 = 1_000_000_000;

/// Hybrid Logical Clock timestamp providing a deterministic total order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct HlcTimestamp {
    /// Physical wall-clock component in milliseconds.
    pub wall_ms: u64,
    /// Monotonic logical sub-counter when physical time does not advance.
    pub logical: u32,
}

/// Per-node HLC generator bounded by local monotonic advances.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HlcClock {
    /// Last observed wall-clock component in milliseconds.
    pub wall_ms: u64,
    /// Logical counter at `wall_ms`.
    pub logical: u32,
}

impl HlcClock {
    /// Advance the local clock on an emitted or received event.
    #[must_use]
    pub fn tick(&mut self, physical_ms: u64) -> HlcTimestamp {
        if physical_ms > self.wall_ms {
            self.wall_ms = physical_ms;
            self.logical = 0;
        } else if self.logical == u32::MAX {
            self.wall_ms = self.wall_ms.saturating_add(1);
            self.logical = 0;
        } else {
            self.logical += 1;
        }
        HlcTimestamp {
            wall_ms: self.wall_ms,
            logical: self.logical,
        }
    }

    /// Observe a remote [`HlcTimestamp`] per Kulkarni & Demirbas (2014) Algorithm 1,
    /// rejecting clocks that exceed `physical_ms + max_drift_ms`.
    ///
    /// # Errors
    ///
    /// Returns [`MasterLawError::InvalidParameterDomain`] if the remote wall clock exceeds
    /// the allowed forward drift or if the logical counter overflows.
    pub fn observe_remote(
        &mut self,
        remote: HlcTimestamp,
        physical_ms: u64,
        max_drift_ms: u64,
    ) -> Result<HlcTimestamp, MasterLawError> {
        if remote.wall_ms.saturating_sub(physical_ms) > max_drift_ms {
            return Err(MasterLawError::InvalidParameterDomain);
        }
        let prev_wall = self.wall_ms;
        let max_wall = prev_wall.max(remote.wall_ms).max(physical_ms);
        let next_logical = if max_wall == prev_wall && max_wall == remote.wall_ms {
            self.logical
                .max(remote.logical)
                .checked_add(1)
                .ok_or(MasterLawError::InvalidParameterDomain)?
        } else if max_wall == prev_wall {
            self.logical
                .checked_add(1)
                .ok_or(MasterLawError::InvalidParameterDomain)?
        } else if max_wall == remote.wall_ms {
            remote
                .logical
                .checked_add(1)
                .ok_or(MasterLawError::InvalidParameterDomain)?
        } else {
            0
        };
        self.wall_ms = max_wall;
        self.logical = next_logical;
        Ok(HlcTimestamp {
            wall_ms: self.wall_ms,
            logical: self.logical,
        })
    }
}

/// Content-addressed validation event in the fixed-point `G-Set` op-log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationOp {
    /// Hybrid Logical Clock timestamp at origin.
    pub hlc: HlcTimestamp,
    /// Deterministic SHA-256 content digest tying `(actor, seq, v_fixed, e_fixed, r_fixed)`.
    pub event_id: String,
    /// Validation outcome in fixed-point nanounits `[0, FIXED_SCALE]`.
    pub v_fixed: i64,
    /// Expectation prior in fixed-point nanounits `[0, FIXED_SCALE]`.
    pub e_fixed: i64,
    /// Recognition gate in fixed-point nanounits `[0, FIXED_SCALE]`.
    pub r_fixed: i64,
}

impl ValidationOp {
    /// Compute the length-prefixed canonical SHA-256 content digest for `(actor, seq, v_fixed, e_fixed, r_fixed)`.
    #[must_use]
    pub fn canonical_event_id(
        actor: &str,
        seq: u64,
        v_fixed: i64,
        e_fixed: i64,
        r_fixed: i64,
    ) -> String {
        let mut h = Sha256::new();
        h.update(b"TFP_OP_V2:");
        h.update((actor.len() as u64).to_be_bytes());
        h.update(actor.as_bytes());
        h.update(seq.to_be_bytes());
        h.update(v_fixed.to_be_bytes());
        h.update(e_fixed.to_be_bytes());
        h.update(r_fixed.to_be_bytes());
        hex::encode(h.finalize())
    }

    /// Construct a `ValidationOp` with a canonical length-prefixed SHA-256 `event_id`.
    #[must_use]
    pub fn new(
        hlc: HlcTimestamp,
        actor: &str,
        seq: u64,
        v_fixed: i64,
        e_fixed: i64,
        r_fixed: i64,
    ) -> Self {
        Self {
            hlc,
            event_id: Self::canonical_event_id(actor, seq, v_fixed, e_fixed, r_fixed),
            v_fixed,
            e_fixed,
            r_fixed,
        }
    }

    /// Verify that `self.event_id` matches the canonical digest for `(actor, seq)` and current payloads.
    #[must_use]
    pub fn verify_event_id(&self, actor: &str, seq: u64) -> bool {
        let expected =
            Self::canonical_event_id(actor, seq, self.v_fixed, self.e_fixed, self.r_fixed);
        self.event_id.eq_ignore_ascii_case(&expected)
    }
}

/// Deterministically fold an arbitrary-order `G-Set` slice of [`ValidationOp`]s
/// into a final clamped `[0, FIXED_SCALE]` trust standing.
///
/// Rejects malformed `event_id` digests and conflicting duplicate `(hlc, event_id)` keys
/// so replay remains strictly order-invariant (Strong Eventual Consistency).
///
/// # Errors
///
/// Returns [`MasterLawError`] if `params`, `s_init_fixed`, or any operation falls
/// outside the verified fixed-point domain or exhibits an `event_id` conflict.
pub fn replay_gset_fixed_i64(
    params: &MasterLawParams,
    s_init_fixed: i64,
    ops: &[ValidationOp],
) -> Result<i64, MasterLawError> {
    params.validate()?;
    if !(0..=FIXED_SCALE).contains(&s_init_fixed) {
        return Err(MasterLawError::InvalidParameterDomain);
    }

    let mut ordered: BTreeMap<(u64, u32, String), &ValidationOp> = BTreeMap::new();
    for op in ops {
        let Ok(digest) = hex::decode(&op.event_id) else {
            return Err(MasterLawError::InvalidParameterDomain);
        };
        if digest.len() != 32 {
            return Err(MasterLawError::InvalidParameterDomain);
        }
        let key = (
            op.hlc.wall_ms,
            op.hlc.logical,
            op.event_id.to_ascii_lowercase(),
        );
        if let Some(&existing) = ordered.get(&key) {
            if existing.v_fixed != op.v_fixed
                || existing.e_fixed != op.e_fixed
                || existing.r_fixed != op.r_fixed
            {
                return Err(MasterLawError::InvalidParameterDomain);
            }
        } else {
            ordered.insert(key, op);
        }
    }

    let mut s = s_init_fixed;
    for op in ordered.into_values() {
        s = params.step_fixed_i64(s, op.v_fixed, op.e_fixed, op.r_fixed)?;
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hlc_gset_converges_identically_under_out_of_order_and_duplicates() {
        let params = MasterLawParams::default();
        let mut clk_a = HlcClock::default();
        let mut clk_b = HlcClock::default();

        let op1 = ValidationOp::new(
            clk_a.tick(1_700_000_000_000),
            "node_A",
            0,
            950_000_000,
            100_000_000,
            FIXED_SCALE,
        );
        let op2 = ValidationOp::new(
            clk_b.tick(1_700_000_000_000),
            "node_B",
            1,
            50_000_000,
            950_000_000,
            FIXED_SCALE,
        );
        let op3 = ValidationOp::new(
            clk_a.tick(1_700_000_000_000),
            "node_A",
            2,
            900_000_000,
            200_000_000,
            FIXED_SCALE,
        );
        let op4 = ValidationOp::new(
            clk_b.tick(1_700_000_010_000),
            "node_B",
            3,
            100_000_000,
            800_000_000,
            FIXED_SCALE,
        );

        let s_fwd = [op1.clone(), op2.clone(), op3.clone(), op4.clone()]
            .iter()
            .fold(500_000_000, |acc, op| {
                params
                    .step_fixed_i64(acc, op.v_fixed, op.e_fixed, op.r_fixed)
                    .unwrap()
            });
        let s_rev = [op4.clone(), op3.clone(), op2.clone(), op1.clone()]
            .iter()
            .fold(500_000_000, |acc, op| {
                params
                    .step_fixed_i64(acc, op.v_fixed, op.e_fixed, op.r_fixed)
                    .unwrap()
            });
        assert_ne!(s_fwd, s_rev, "clamped updates must be non-commutative");

        let stream_a = vec![op1.clone(), op2.clone(), op3.clone(), op4.clone()];
        let stream_b = vec![op4, op2.clone(), op1, op3, op2];
        assert_eq!(
            replay_gset_fixed_i64(&params, 500_000_000, &stream_a).unwrap(),
            replay_gset_fixed_i64(&params, 500_000_000, &stream_b).unwrap()
        );
    }

    #[test]
    fn test_hlc_gset_rejects_conflicting_event_id_and_delimiter_collision() {
        let params = MasterLawParams::default();
        let mut clk_a = HlcClock::default();
        let mut clk_b = HlcClock::default();
        let ts = clk_a.tick(1_700_000_000_000);
        let obs = clk_b.observe_remote(ts, 1_700_000_000_000, 60_000).unwrap();
        assert!(obs > ts);
        assert!(clk_b
            .observe_remote(
                HlcTimestamp {
                    wall_ms: 1_700_000_120_000,
                    logical: 0
                },
                1_700_000_000_000,
                60_000,
            )
            .is_err());

        let op_a = ValidationOp::new(ts, "a:0", 1, 900_000_000, 100_000_000, FIXED_SCALE);
        let op_b = ValidationOp::new(ts, "a", 0, 900_000_000, 100_000_000, FIXED_SCALE);
        assert_ne!(op_a.event_id, op_b.event_id);
        assert!(op_a.verify_event_id("a:0", 1));
        assert!(!op_a.verify_event_id("a", 0));

        let mut spoof = op_a.clone();
        spoof.v_fixed = 100_000_000;
        assert_eq!(
            replay_gset_fixed_i64(&params, 500_000_000, &[op_a.clone(), spoof.clone()]),
            Err(MasterLawError::InvalidParameterDomain)
        );
        assert_eq!(
            replay_gset_fixed_i64(&params, 500_000_000, &[spoof, op_a]),
            Err(MasterLawError::InvalidParameterDomain)
        );
    }
}
