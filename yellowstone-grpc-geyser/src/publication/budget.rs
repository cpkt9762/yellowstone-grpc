//! Bounded, real-byte RAII resource accounting for LS-B publication (§2.1.6).
//!
//! All budgets are strictly isolated from legacy CONFIRMED B (`tracked_history.rs`).
//! Every allocation is charged before it happens; tickets drop after their payload.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

pub use solana_shm_accounts::publication::layout::PUBLISHER_SCRATCH_FIXED_SLACK;
use solana_shm_accounts::publication::layout::{
    HARD_LIMIT_MANIFEST_KEYS, HARD_LIMIT_PUBLICATION_FILE_BYTES,
};
use solana_shm_accounts::publication::{Limits, PublicationError};

/// Fixed per-bank delta retention cap (64 MiB, §2.1.6).
pub const FIXED_PER_BANK_DELTA_BYTES: u64 = 64 * 1024 * 1024;
/// Fixed LS metadata & index budget (64 MiB, §2.1.6).
pub const FIXED_METADATA_INDEX_BYTES: u64 = 64 * 1024 * 1024;
/// Fixed control queue byte budget (1 MiB, §2.1.6 — independent reserve, data cannot borrow).
pub const FIXED_CONTROL_QUEUE_BYTES: u64 = 1024 * 1024;
/// Fixed control queue job count cap (128 jobs, §2.1.6).
pub const FIXED_CONTROL_QUEUE_JOBS: u64 = 128;
/// Fixed root/retired identity index cap (16,384 entries, §2.1.6).
pub const FIXED_ROOT_RETIRED_ENTRIES: u64 = 16_384;

/// Derives the per-epoch publisher scratch budget from the negotiated
/// `publication_file_bytes` and `manifest_keys` limits (spec §2.1.6 / N1-10).
///
/// Delegates to the shared definition in
/// [`solana_shm_accounts::publication::layout::derived_publisher_scratch_bytes`]:
/// `3 * publication_file_bytes + manifest_keys * (64 + 256 + 64) + 2048 + PUBLISHER_SCRATCH_FIXED_SLACK`.
///
/// **Resource policy, not a universal upper bound (N1-10):**
/// For typical single-hop `BootstrapRoot` assembly (`baseline.rs`), the live set simultaneously
/// holds two copies of `(accounts + baselines + path_proof)` plus the encoded file (~3x
/// `publication_file_bytes`), and `PUBLISHER_SCRATCH_FIXED_SLACK` (16 MiB) covers batch tables,
/// path metadata, and alignment. However, this 3x formula is an explicit per-epoch **resource
/// policy**, not a strict mathematical upper bound over every possible legal publication file:
/// a legal file that fits within `publication_file_bytes` can still exceed this scratch cap via
/// other dimensions — such as a long `BootstrapRoot` normalization path that repeatedly overwrites
/// one large account across many banks, or tx/entry-heavy banks at seal — and any such excess
/// fails closed as a typed `Invalidation::ResourceLimit` revocation.
#[must_use]
pub const fn derived_publisher_scratch_bytes(
    publication_file_bytes: u64,
    manifest_keys: u64,
) -> u64 {
    solana_shm_accounts::publication::layout::derived_publisher_scratch_bytes(
        publication_file_bytes,
        manifest_keys,
    )
}

/// Maximum derived publisher scratch budget at §2.1.6 hard limits (421,005,312 bytes, ~401.50 MiB).
const HARD_MAX_PUBLISHER_SCRATCH_BYTES: u64 =
    derived_publisher_scratch_bytes(HARD_LIMIT_PUBLICATION_FILE_BYTES, HARD_LIMIT_MANIFEST_KEYS);

/// Fixed node overhead charged per retained map/queue entry in addition to payload bytes.
pub const FIXED_ENTRY_OVERHEAD_BYTES: u64 = 256;

/// Single bounded atomic counter with CAS reservation.
#[derive(Debug)]
pub struct BudgetPool {
    name: &'static str,
    used: AtomicU64,
    limit: u64,
}

impl BudgetPool {
    #[must_use]
    pub const fn new(name: &'static str, limit: u64) -> Self {
        Self {
            name,
            used: AtomicU64::new(0),
            limit,
        }
    }

    #[must_use]
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    #[must_use]
    pub const fn limit(&self) -> u64 {
        self.limit
    }

    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// Reserves `amount` units from this pool and returns an RAII ticket that refunds on drop.
    pub fn reserve(self: &Arc<Self>, amount: u64) -> Result<BudgetTicket, PublicationError> {
        if amount == 0 {
            return Ok(BudgetTicket {
                pool: Arc::clone(self),
                amount: 0,
            });
        }
        let mut current = self.used.load(Ordering::Acquire);
        loop {
            let Some(next) = current.checked_add(amount) else {
                return Err(PublicationError::ResourceLimit {
                    resource: self.name,
                    current,
                    limit: self.limit,
                });
            };
            if next > self.limit {
                return Err(PublicationError::ResourceLimit {
                    resource: self.name,
                    current: next,
                    limit: self.limit,
                });
            }
            match self.used.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(BudgetTicket {
                        pool: Arc::clone(self),
                        amount,
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }
}

/// RAII reservation ticket. Structs owning payloads MUST place tickets AFTER payload fields
/// so payload memory is freed before the budget is refunded.
#[derive(Debug)]
pub struct BudgetTicket {
    pool: Arc<BudgetPool>,
    amount: u64,
}

impl BudgetTicket {
    #[must_use]
    pub const fn amount(&self) -> u64 {
        self.amount
    }

    /// Consumes additional units into the same ticket.
    pub fn grow(&mut self, extra: u64) -> Result<(), PublicationError> {
        if extra == 0 {
            return Ok(());
        }
        let mut extra_ticket = self.pool.reserve(extra)?;
        let Some(total) = self.amount.checked_add(extra) else {
            return Err(PublicationError::ArithmeticOverflow {
                context: "budget_ticket_grow",
            });
        };
        extra_ticket.amount = 0;
        self.amount = total;
        Ok(())
    }

    /// Releases a portion of the reserved budget after the corresponding memory was freed.
    pub fn shrink(&mut self, release: u64) {
        let actual = release.min(self.amount);
        if actual > 0 {
            self.amount -= actual;
            self.pool.used.fetch_sub(actual, Ordering::AcqRel);
        }
    }
}

impl Drop for BudgetTicket {
    fn drop(&mut self) {
        if self.amount > 0 {
            self.pool.used.fetch_sub(self.amount, Ordering::AcqRel);
            self.amount = 0;
        }
    }
}

/// Optional tighter overrides for secondary budgets (primarily for deterministic limit tests).
///
/// For `publisher_scratch_bytes`, the per-epoch effective cap is `min(override, derived)` where
/// `derived = derived_publisher_scratch_bytes(limits.publication_file_bytes, limits.manifest_keys)`.
#[derive(Debug, Clone, Copy)]
pub struct ExtraBudgetCaps {
    pub per_bank_delta_bytes: u64,
    pub metadata_index_bytes: u64,
    pub publisher_scratch_bytes: u64,
    pub control_queue_bytes: u64,
    pub control_queue_jobs: u64,
    pub root_retired_entries: u64,
}

impl Default for ExtraBudgetCaps {
    fn default() -> Self {
        Self::hard_caps()
    }
}

impl ExtraBudgetCaps {
    #[must_use]
    pub const fn hard_caps() -> Self {
        Self {
            per_bank_delta_bytes: FIXED_PER_BANK_DELTA_BYTES,
            metadata_index_bytes: FIXED_METADATA_INDEX_BYTES,
            publisher_scratch_bytes: HARD_MAX_PUBLISHER_SCRATCH_BYTES,
            control_queue_bytes: FIXED_CONTROL_QUEUE_BYTES,
            control_queue_jobs: FIXED_CONTROL_QUEUE_JOBS,
            root_retired_entries: FIXED_ROOT_RETIRED_ENTRIES,
        }
    }

    pub const fn validate(&self) -> Result<(), PublicationError> {
        let checks: [(&'static str, u64, u64); 6] = [
            (
                "per_bank_delta_bytes",
                self.per_bank_delta_bytes,
                FIXED_PER_BANK_DELTA_BYTES,
            ),
            (
                "metadata_index_bytes",
                self.metadata_index_bytes,
                FIXED_METADATA_INDEX_BYTES,
            ),
            (
                "publisher_scratch_bytes",
                self.publisher_scratch_bytes,
                HARD_MAX_PUBLISHER_SCRATCH_BYTES,
            ),
            (
                "control_queue_bytes",
                self.control_queue_bytes,
                FIXED_CONTROL_QUEUE_BYTES,
            ),
            (
                "control_queue_jobs",
                self.control_queue_jobs,
                FIXED_CONTROL_QUEUE_JOBS,
            ),
            (
                "root_retired_entries",
                self.root_retired_entries,
                FIXED_ROOT_RETIRED_ENTRIES,
            ),
        ];
        let mut i = 0;
        while i < checks.len() {
            let (field, val, max) = checks[i];
            if val == 0 || val > max {
                return Err(PublicationError::InvalidLimits {
                    field,
                    value: val,
                    max,
                });
            }
            i += 1;
        }
        Ok(())
    }
}

/// Complete set of isolated LS-B resource pools for one coverage epoch.
#[derive(Debug)]
pub struct LsBudgets {
    pub intake_bytes: Arc<BudgetPool>,
    pub intake_jobs: Arc<BudgetPool>,
    pub retained_delta_bytes: Arc<BudgetPool>,
    pub pending_banks: Arc<BudgetPool>,
    pub metadata_index_bytes: Arc<BudgetPool>,
    pub publisher_scratch_bytes: Arc<BudgetPool>,
    pub control_queue_bytes: Arc<BudgetPool>,
    pub control_queue_jobs: Arc<BudgetPool>,
    pub baseline_raw_bytes: Arc<BudgetPool>,
    pub root_retired_entries: Arc<BudgetPool>,
    pub per_bank_delta_cap: u64,
}

impl LsBudgets {
    pub fn new(limits: Limits, extra: ExtraBudgetCaps) -> Result<Self, PublicationError> {
        limits.validate()?;
        extra.validate()?;
        let derived_scratch =
            derived_publisher_scratch_bytes(limits.publication_file_bytes, limits.manifest_keys);
        let effective_scratch = extra.publisher_scratch_bytes.min(derived_scratch);
        Ok(Self {
            intake_bytes: Arc::new(BudgetPool::new("intake_bytes", limits.intake_bytes)),
            intake_jobs: Arc::new(BudgetPool::new("intake_jobs", limits.intake_jobs)),
            retained_delta_bytes: Arc::new(BudgetPool::new(
                "retained_delta_bytes",
                limits.retained_delta_bytes,
            )),
            pending_banks: Arc::new(BudgetPool::new("pending_banks", limits.pending_banks)),
            metadata_index_bytes: Arc::new(BudgetPool::new(
                "metadata_index_bytes",
                extra.metadata_index_bytes,
            )),
            publisher_scratch_bytes: Arc::new(BudgetPool::new(
                "publisher_scratch_bytes",
                effective_scratch,
            )),
            control_queue_bytes: Arc::new(BudgetPool::new(
                "control_queue_bytes",
                extra.control_queue_bytes,
            )),
            control_queue_jobs: Arc::new(BudgetPool::new(
                "control_queue_jobs",
                extra.control_queue_jobs,
            )),
            baseline_raw_bytes: Arc::new(BudgetPool::new(
                "baseline_raw_bytes",
                limits.baseline_raw_bytes,
            )),
            root_retired_entries: Arc::new(BudgetPool::new(
                "root_retired_entries",
                extra.root_retired_entries,
            )),
            per_bank_delta_cap: extra.per_bank_delta_bytes.min(limits.retained_delta_bytes),
        })
    }
}

/// Computes the real byte cost of an owned account payload + metadata node overhead.
pub fn account_payload_charge(data_len: usize) -> Result<u64, PublicationError> {
    let len = u64::try_from(data_len).map_err(|_| PublicationError::ArithmeticOverflow {
        context: "account_payload_charge",
    })?;
    len.checked_add(FIXED_ENTRY_OVERHEAD_BYTES)
        .ok_or(PublicationError::ArithmeticOverflow {
            context: "account_payload_charge",
        })
}

/// Computes the real byte cost of an owned buffer using its allocated capacity plus node overhead.
pub fn vec_capacity_charge(cap: usize, extra_overhead: u64) -> Result<u64, PublicationError> {
    let cap_u64 = u64::try_from(cap).map_err(|_| PublicationError::ArithmeticOverflow {
        context: "vec_capacity_charge",
    })?;
    cap_u64
        .checked_add(extra_overhead)
        .ok_or(PublicationError::ArithmeticOverflow {
            context: "vec_capacity_charge",
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    fn derived_publisher_scratch_matches_shared_formula_and_hard_limit_value() {
        const EXPECTED_HARD_LIMIT_SCRATCH_BYTES: u64 = 421_005_312;
        let hard = Limits::hard_limits();
        assert_eq!(
            derived_publisher_scratch_bytes(hard.publication_file_bytes, hard.manifest_keys),
            EXPECTED_HARD_LIMIT_SCRATCH_BYTES
        );
        assert_eq!(
            derived_publisher_scratch_bytes(hard.publication_file_bytes, hard.manifest_keys),
            solana_shm_accounts::publication::layout::derived_publisher_scratch_bytes(
                hard.publication_file_bytes,
                hard.manifest_keys,
            )
        );
    }

    #[rstest]
    fn extra_budget_caps_validates_against_derived_hard_max() {
        let mut above_128m = ExtraBudgetCaps::hard_caps();
        above_128m.publisher_scratch_bytes = 128 * 1024 * 1024 + 1;
        above_128m
            .validate()
            .expect("override above 128 MiB but within derived hard max must be accepted");

        let mut at_max = ExtraBudgetCaps::hard_caps();
        at_max.publisher_scratch_bytes = 421_005_312;
        at_max
            .validate()
            .expect("override equal to derived hard max must be accepted");

        let mut zero = ExtraBudgetCaps::hard_caps();
        zero.publisher_scratch_bytes = 0;
        assert!(matches!(
            zero.validate(),
            Err(PublicationError::InvalidLimits {
                field: "publisher_scratch_bytes",
                value: 0,
                max: 421_005_312,
            })
        ));

        let mut over_max = ExtraBudgetCaps::hard_caps();
        over_max.publisher_scratch_bytes = 421_005_313;
        assert!(matches!(
            over_max.validate(),
            Err(PublicationError::InvalidLimits {
                field: "publisher_scratch_bytes",
                value: 421_005_313,
                max: 421_005_312,
            })
        ));
    }

    #[rstest]
    fn ls_budgets_derives_per_epoch_scratch_cap_and_respects_tighter_override() {
        let hard = Limits::hard_limits();
        let budgets_hard =
            LsBudgets::new(hard, ExtraBudgetCaps::hard_caps()).expect("hard budgets");
        assert_eq!(budgets_hard.publisher_scratch_bytes.limit(), 421_005_312);

        let mut smaller = Limits::hard_limits();
        smaller.publication_file_bytes = 16 * 1024 * 1024;
        smaller.manifest_keys = 64;
        let expected_small = derived_publisher_scratch_bytes(16 * 1024 * 1024, 64);
        let budgets_small =
            LsBudgets::new(smaller, ExtraBudgetCaps::hard_caps()).expect("smaller budgets");
        assert_eq!(
            budgets_small.publisher_scratch_bytes.limit(),
            expected_small
        );

        let mut tighter = ExtraBudgetCaps::hard_caps();
        tighter.publisher_scratch_bytes = 2 * 1024 * 1024;
        let budgets_tighter = LsBudgets::new(smaller, tighter).expect("tighter budgets");
        assert_eq!(
            budgets_tighter.publisher_scratch_bytes.limit(),
            2 * 1024 * 1024
        );
    }
}
