//! Bounded, real-byte RAII resource accounting for LS-B publication (§2.1.6).
//!
//! All budgets are strictly isolated from legacy CONFIRMED B (`tracked_history.rs`).
//! Every allocation is charged before it happens; tickets drop after their payload.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use solana_shm_accounts::publication::{Limits, PublicationError};

/// Fixed per-bank delta retention cap (64 MiB, §2.1.6).
pub const FIXED_PER_BANK_DELTA_BYTES: u64 = 64 * 1024 * 1024;
/// Fixed LS metadata & index budget (64 MiB, §2.1.6).
pub const FIXED_METADATA_INDEX_BYTES: u64 = 64 * 1024 * 1024;
/// Fixed publisher scratch budget (128 MiB, §2.1.6).
pub const FIXED_PUBLISHER_SCRATCH_BYTES: u64 = 128 * 1024 * 1024;
/// Fixed control queue byte budget (1 MiB, §2.1.6 — independent reserve, data cannot borrow).
pub const FIXED_CONTROL_QUEUE_BYTES: u64 = 1024 * 1024;
/// Fixed control queue job count cap (128 jobs, §2.1.6).
pub const FIXED_CONTROL_QUEUE_JOBS: u64 = 128;
/// Fixed root/retired identity index cap (16,384 entries, §2.1.6).
pub const FIXED_ROOT_RETIRED_ENTRIES: u64 = 16_384;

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

/// Optional tighter overrides for the fixed secondary budgets (primarily for deterministic limit tests).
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
            publisher_scratch_bytes: FIXED_PUBLISHER_SCRATCH_BYTES,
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
                FIXED_PUBLISHER_SCRATCH_BYTES,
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
                extra.publisher_scratch_bytes,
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
