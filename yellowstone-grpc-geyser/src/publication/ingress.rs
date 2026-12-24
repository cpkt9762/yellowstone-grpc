//! Independent bounded callback intake, per-bank account gate, and non-blocking receipts
//! (§2.2.3, §2.2.4, §2.2.6).
//!
//! Algorithms for linearizing admission with registration and CAS gate closure mirror
//! `tracked_history.rs`, using completely isolated state and budgets.

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering},
    Arc, LazyLock, Mutex,
};

use crossbeam_channel::{Receiver, Sender, TrySendError};
use solana_pubkey::Pubkey;
use solana_shm_accounts::publication::control::monotonic_now_ns;
use solana_shm_accounts::publication::{Invalidation, PublicationError};

use crate::block_reconstruction::block_machine::MUST_HAVE_SYSVAR_ACCOUNTS;
use crate::publication::budget::{
    account_payload_charge, BudgetTicket, FIXED_ENTRY_OVERHEAD_BYTES,
};
use crate::publication::registry::{ActiveEpoch, PublicationRegistry};

/// High bit marks the per-bank account gate closed; low bits count active admitted guards.
pub const ACCOUNT_GATE_CLOSED: usize = 1usize << (usize::BITS - 1);

/// Alpenglow clock marker account (same PDA as `block_reconstruction::block_machine`, tracked independently).
static LS_ALPENGLOW_CLOCK_ACCOUNT: LazyLock<[u8; 32]> = LazyLock::new(|| {
    Pubkey::find_program_address(&[b"alpenclock"], &agave_feature_set::alpenglow::id())
        .0
        .to_bytes()
});

static LS_MUST_HAVE_SYSVARS: LazyLock<[[u8; 32]; 4]> =
    LazyLock::new(|| MUST_HAVE_SYSVAR_ACCOUNTS.map(|pk| pk.to_bytes()));

/// Borrowed account view passed into `admit_account` before legacy owner-drop filtering (§2.2.6).
#[derive(Debug, Clone, Copy)]
pub struct BorrowedAccount<'a> {
    pub slot: u64,
    pub bank_id: u64,
    pub key: [u8; 32],
    pub owner: [u8; 32],
    pub lamports: u64,
    pub executable: bool,
    pub rent_epoch: u64,
    pub data: &'a [u8],
    pub write_version: u64,
    pub signature: Option<[u8; 64]>,
    pub callback_mono_ns: u64,
}

/// Owned account payload transferred from callback thread to LS publisher worker (§2.2.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedAccount {
    pub slot: u64,
    pub bank_id: u64,
    pub key: [u8; 32],
    pub owner: [u8; 32],
    pub lamports: u64,
    pub executable: bool,
    pub rent_epoch: u64,
    pub data: Vec<u8>,
    pub write_version: u64,
    pub signature: Option<[u8; 64]>,
    pub ingress_seq: u64,
    pub callback_mono_ns: u64,
}

impl OwnedAccount {
    /// Copies fields from a [`BorrowedAccount`] with the assigned `ingress_seq`.
    /// Callers must reserve budget BEFORE calling this outside the admission lock.
    pub fn from_borrowed(
        input: BorrowedAccount<'_>,
        ingress_seq: u64,
    ) -> Result<Self, PublicationError> {
        let mut data = Vec::new();
        data.try_reserve_exact(input.data.len())
            .map_err(|_| PublicationError::ResourceLimit {
                resource: "intake_bytes",
                current: input.data.len() as u64,
                limit: input.data.len() as u64,
            })?;
        data.extend_from_slice(input.data);
        Ok(Self {
            slot: input.slot,
            bank_id: input.bank_id,
            key: input.key,
            owner: input.owner,
            lamports: input.lamports,
            executable: input.executable,
            rent_epoch: input.rent_epoch,
            data,
            write_version: input.write_version,
            signature: input.signature,
            ingress_seq,
            callback_mono_ns: input.callback_mono_ns,
        })
    }
}

/// Bank metadata passed to `close_accounts` at `notify_block_metadata_for_bank` ingress (§2.2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BankMeta {
    pub slot: u64,
    pub bank_id: u64,
    pub parent_slot: u64,
    pub last_blockhash: [u8; 32],
    pub parent_last_blockhash: [u8; 32],
    pub executed_transaction_count: u64,
    pub entries_count: u64,
    pub callback_mono_ns: u64,
}

/// Fixed-size (`<= 256` bytes) non-blocking receipt emitted when `block_reconstruction` seals
/// a bank (§2.2.4 / §2.2.6). Holds NO `FrozenBank`, transactions, or `pre_accounts` references.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconstructionReceipt {
    pub slot: u64,
    pub bank_id: u64,
    pub parent_slot: u64,
    pub sysvar_mask: u8,
    pub footer_required: bool,
    pub footer_present: bool,
    pub tx_count: u64,
    pub entry_count: u64,
    pub blockmeta_digest: [u8; 32],
    pub footer_digest: [u8; 32],
}

const _: () = assert!(std::mem::size_of::<ReconstructionReceipt>() <= 256);

/// Per-bank atomic admission gate and independent per-key callback counters (§2.2.3).
#[derive(Debug)]
pub struct BankGate {
    gate: AtomicUsize,
    admitted_total: AtomicU64,
    per_key_admitted: Vec<AtomicU64>,
    sysvar_mask: AtomicU8,
    footer_required: AtomicBool,
    fenced_seq: AtomicU64,
    fenced_mono_ns: AtomicU64,
    drained_mono_ns: AtomicU64,
    first_observed_mono_ns: AtomicU64,
    late_account: AtomicBool,
    // Ticket drops last, after per_key_admitted Vec is freed.
    _meta_ticket: BudgetTicket,
}

impl BankGate {
    fn new(key_count: usize, first_observed_mono_ns: u64, meta_ticket: BudgetTicket) -> Self {
        let mut per_key_admitted = Vec::with_capacity(key_count);
        for _ in 0..key_count {
            per_key_admitted.push(AtomicU64::new(0));
        }
        Self {
            gate: AtomicUsize::new(0),
            admitted_total: AtomicU64::new(0),
            per_key_admitted,
            sysvar_mask: AtomicU8::new(0),
            footer_required: AtomicBool::new(false),
            fenced_seq: AtomicU64::new(0),
            fenced_mono_ns: AtomicU64::new(0),
            drained_mono_ns: AtomicU64::new(0),
            first_observed_mono_ns: AtomicU64::new(first_observed_mono_ns),
            late_account: AtomicBool::new(false),
            _meta_ticket: meta_ticket,
        }
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        (self.gate.load(Ordering::Acquire) & ACCOUNT_GATE_CLOSED) != 0
    }

    #[must_use]
    pub fn active_guards(&self) -> usize {
        self.gate.load(Ordering::Acquire) & !ACCOUNT_GATE_CLOSED
    }

    #[must_use]
    pub fn is_drained(&self) -> bool {
        self.gate.load(Ordering::Acquire) == ACCOUNT_GATE_CLOSED
    }

    #[must_use]
    pub fn admitted_total(&self) -> u64 {
        self.admitted_total.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn per_key_admitted(&self, key_index: usize) -> u64 {
        self.per_key_admitted
            .get(key_index)
            .map_or(0, |c| c.load(Ordering::Acquire))
    }

    /// Shifts one admitted count from `from_key_idx` to `to_key_idx` while keeping `admitted_total`
    /// unchanged so `per_key_count_mismatch_invalidates_publication` exercises the aggregator's
    /// per-key mismatch branch directly (review §3).
    pub fn swap_per_key_admitted_for_test(&self, from_key_idx: usize, to_key_idx: usize) {
        if let (Some(from), Some(to)) = (
            self.per_key_admitted.get(from_key_idx),
            self.per_key_admitted.get(to_key_idx),
        ) {
            let prev = from.load(Ordering::Acquire);
            if prev > 0 {
                from.fetch_sub(1, Ordering::AcqRel);
                to.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    #[must_use]
    pub fn sysvar_mask(&self) -> u8 {
        self.sysvar_mask.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn footer_required(&self) -> bool {
        self.footer_required.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn fenced_seq(&self) -> u64 {
        self.fenced_seq.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn fenced_mono_ns(&self) -> u64 {
        self.fenced_mono_ns.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn drained_mono_ns(&self) -> u64 {
        self.drained_mono_ns.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn first_observed_mono_ns(&self) -> u64 {
        self.first_observed_mono_ns.load(Ordering::Acquire)
    }

    /// Preserves the earliest non-zero observation timestamp (P1-06).
    pub fn record_observed_mono_ns(&self, mono_ns: u64) {
        if mono_ns == 0 {
            return;
        }
        let _ =
            self.first_observed_mono_ns
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    if cur == 0 || mono_ns < cur {
                        Some(mono_ns)
                    } else {
                        None
                    }
                });
    }

    #[must_use]
    pub fn has_late_account(&self) -> bool {
        self.late_account.load(Ordering::Acquire)
    }

    pub fn observe_special_key(&self, key: &[u8; 32]) {
        for (bit, sysvar) in LS_MUST_HAVE_SYSVARS.iter().enumerate() {
            if key == sysvar {
                self.sysvar_mask.fetch_or(1u8 << bit, Ordering::AcqRel);
                break;
            }
        }
        if key == &*LS_ALPENGLOW_CLOCK_ACCOUNT {
            self.footer_required.store(true, Ordering::Release);
        }
    }

    fn try_enter_account(&self) -> bool {
        self.gate
            .try_update(Ordering::AcqRel, Ordering::Acquire, |g| {
                ((g & ACCOUNT_GATE_CLOSED) == 0 && g < ACCOUNT_GATE_CLOSED - 1).then_some(g + 1)
            })
            .is_ok()
    }

    fn exit_account(&self, exit_mono_ns: Option<u64>) {
        let prev = self.gate.fetch_sub(1, Ordering::AcqRel);
        if prev == ACCOUNT_GATE_CLOSED + 1 {
            if let Some(ts) = exit_mono_ns {
                let _ = self.drained_mono_ns.compare_exchange(
                    0,
                    ts,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
    }

    fn close(&self, fence_seq: u64, fence_mono_ns: u64) -> bool {
        let _ = self
            .fenced_seq
            .compare_exchange(0, fence_seq, Ordering::AcqRel, Ordering::Acquire);
        let _ = self.fenced_mono_ns.compare_exchange(
            0,
            fence_mono_ns,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let prev = self.gate.fetch_or(ACCOUNT_GATE_CLOSED, Ordering::AcqRel);
        if prev == 0 {
            let _ = self.drained_mono_ns.compare_exchange(
                0,
                fence_mono_ns,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        (prev & ACCOUNT_GATE_CLOSED) == 0
    }

    pub fn mark_late(&self) {
        self.late_account.store(true, Ordering::Release);
    }
}

/// Bounded data-plane event passed from callback threads to the publisher worker.
/// Tickets are always placed LAST so payload memory drops before refunding the budget.
#[derive(Debug)]
pub enum IntakeEvent {
    Account {
        account: OwnedAccount,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    CreatedBank {
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        ingress_seq: u64,
        callback_mono_ns: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    Processed {
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        ingress_seq: u64,
        callback_mono_ns: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    Confirmed {
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        ingress_seq: u64,
        callback_mono_ns: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    Rooted {
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        ingress_seq: u64,
        callback_mono_ns: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    BlockMeta {
        meta: BankMeta,
        account_fence_seq: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    BlockFooter {
        slot: u64,
        bank_id: u64,
        footer_digest: [u8; 32],
        ingress_seq: u64,
        callback_mono_ns: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    Transaction {
        slot: u64,
        bank_id: u64,
        index: u64,
        signature: [u8; 64],
        is_vote: bool,
        failed: bool,
        ingress_seq: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    Entry {
        slot: u64,
        bank_id: u64,
        index: u64,
        starting_transaction_index: u64,
        executed_transaction_count: u64,
        num_hashes: u64,
        hash: [u8; 32],
        ingress_seq: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    DeadSlot {
        slot: u64,
        ingress_seq: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    ClearedBank {
        slot: u64,
        cleared_bank_id: u64,
        ingress_seq: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
    ReconstructionGc {
        cutoff_slot: u64,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
}

/// Control-plane event on its own bounded channel charged to the 1 MiB / 128-job control reserve.
#[derive(Debug)]
pub enum ControlEvent {
    ReconstructionReceipt {
        receipt: ReconstructionReceipt,
        _job_ticket: BudgetTicket,
        _byte_ticket: BudgetTicket,
    },
}

#[derive(Debug)]
struct ActiveAccountGuard {
    epoch: Arc<ActiveEpoch>,
    gate: Arc<BankGate>,
    intake_tx: Sender<IntakeEvent>,
    slot: u64,
    bank_id: u64,
    key: [u8; 32],
    ingress_seq: u64,
    callback_mono_ns: u64,
    commit_mono_ns: Option<u64>,
    committed: bool,
    job_ticket: Option<BudgetTicket>,
    byte_ticket: Option<BudgetTicket>,
}

/// One-shot RAII guard returned by `admit_account` (§2.2.6).
///
/// Dropping an admitted guard without calling [`Self::commit`] immediately invalidates the epoch
/// with [`Invalidation::SourceGap`].
#[derive(Debug)]
pub struct AccountIngress {
    active: Option<ActiveAccountGuard>,
}

impl AccountIngress {
    #[must_use]
    pub const fn noop() -> Self {
        Self { active: None }
    }

    #[must_use]
    pub const fn is_tracked(&self) -> bool {
        self.active.is_some()
    }

    #[must_use]
    pub fn ingress_seq(&self) -> Option<u64> {
        self.active.as_ref().map(|g| g.ingress_seq)
    }

    #[must_use]
    pub fn callback_mono_ns(&self) -> Option<u64> {
        self.active.as_ref().map(|g| g.callback_mono_ns)
    }

    /// Commits the owned account payload to the bounded LS intake queue (never blocks).
    pub fn commit(mut self, owned: OwnedAccount) -> Result<(), PublicationError> {
        let Some(ref mut guard) = self.active else {
            return Ok(());
        };
        if owned.slot != guard.slot
            || owned.bank_id != guard.bank_id
            || owned.key != guard.key
            || owned.ingress_seq != guard.ingress_seq
        {
            guard.epoch.invalidate_with_cause(
                Invalidation::SourceConflict,
                "account_guard_commit_identity_mismatch",
            );
            guard.committed = true;
            return Err(PublicationError::InvalidAccountRecord {
                key: owned.key,
                reason: "committed account identity does not match admitted guard",
            });
        }
        let Some(job_ticket) = guard.job_ticket.take() else {
            guard
                .epoch
                .invalidate_with_cause(Invalidation::SourceGap, "account_guard_missing_job_ticket");
            guard.committed = true;
            return Err(PublicationError::Revoked {
                reason: Invalidation::SourceGap,
                revocation_epoch: guard.epoch.control_snapshot().revocation_epoch,
            });
        };
        let Some(byte_ticket) = guard.byte_ticket.take() else {
            guard.epoch.invalidate_with_cause(
                Invalidation::SourceGap,
                "account_guard_missing_byte_ticket",
            );
            guard.committed = true;
            return Err(PublicationError::Revoked {
                reason: Invalidation::SourceGap,
                revocation_epoch: guard.epoch.control_snapshot().revocation_epoch,
            });
        };
        let exit_ts = match monotonic_now_ns() {
            Ok(now) => now.max(owned.callback_mono_ns),
            Err(_) => {
                let rev = guard.epoch.invalidate_with_cause(
                    Invalidation::SourceUnhealthy,
                    "account_guard_commit_monotonic_clock",
                );
                guard.committed = true;
                return Err(PublicationError::Revoked {
                    reason: Invalidation::SourceUnhealthy,
                    revocation_epoch: rev,
                });
            }
        };
        let event = IntakeEvent::Account {
            account: owned,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        };
        match guard.intake_tx.try_send(event) {
            Ok(()) => {
                guard.commit_mono_ns = Some(exit_ts);
                guard.committed = true;
                Ok(())
            }
            Err(TrySendError::Full(_)) => {
                let rev = guard.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "account_intake_channel_full",
                );
                guard.committed = true;
                Err(PublicationError::Revoked {
                    reason: Invalidation::ResourceLimit,
                    revocation_epoch: rev,
                })
            }
            Err(TrySendError::Disconnected(_)) => {
                let rev = guard.epoch.invalidate_with_cause(
                    Invalidation::SourceGap,
                    "account_intake_channel_disconnected",
                );
                guard.committed = true;
                Err(PublicationError::Revoked {
                    reason: Invalidation::SourceGap,
                    revocation_epoch: rev,
                })
            }
        }
    }
}

impl Drop for AccountIngress {
    fn drop(&mut self) {
        if let Some(guard) = self.active.take() {
            if !guard.committed {
                guard.epoch.invalidate_with_cause(
                    Invalidation::SourceGap,
                    "account_guard_dropped_uncommitted",
                );
            }
            let exit_ts = guard.commit_mono_ns.or_else(|| {
                monotonic_now_ns()
                    .ok()
                    .map(|n| n.max(guard.callback_mono_ns))
            });
            guard.gate.exit_account(exit_ts);
        }
    }
}

/// Per-epoch isolated intake channels and per-bank gate table.
#[derive(Debug)]
pub struct EpochIntake {
    epoch: Arc<ActiveEpoch>,
    gates: Mutex<HashMap<(u64, u64), Arc<BankGate>>>,
    intake_tx: Sender<IntakeEvent>,
    control_tx: Sender<ControlEvent>,
    /// Count of admitted revocation obligations (`DeadSlot` / `ClearedBank`) not yet consumed by
    /// the publisher worker (P1-05).
    in_flight_revocations: AtomicU64,
    /// Proven GC floor slot below which gates are reclaimed and any new callback is LateData (P1-08).
    gc_floor_slot: AtomicU64,
}

/// Pair of bounded receivers created alongside [`EpochIntake`].
pub struct EpochIntakeChannels {
    pub intake: Arc<EpochIntake>,
    pub intake_rx: Receiver<IntakeEvent>,
    pub control_rx: Receiver<ControlEvent>,
}

impl EpochIntake {
    pub fn from_prepared_channels(
        epoch: Arc<ActiveEpoch>,
        intake_tx: Sender<IntakeEvent>,
        control_tx: Sender<ControlEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            epoch,
            gates: Mutex::new(HashMap::new()),
            intake_tx,
            control_tx,
            in_flight_revocations: AtomicU64::new(0),
            gc_floor_slot: AtomicU64::new(0),
        })
    }

    /// Advances the proven GC floor slot and reclaims all drained gates strictly below `floor`
    /// so normally advancing chains never exhaust `pending_banks` or `metadata_index_bytes` (P1-08).
    pub fn advance_gc_floor_and_reclaim(&self, floor_slot: u64) {
        self.gc_floor_slot.fetch_max(floor_slot, Ordering::AcqRel);
        if let Ok(mut map) = self.gates.lock() {
            map.retain(|&(slot, _), gate| slot >= floor_slot || gate.active_guards() > 0);
        }
    }

    #[must_use]
    pub fn gc_floor_slot(&self) -> u64 {
        self.gc_floor_slot.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn gate_count(&self) -> usize {
        self.gates.lock().map_or(0, |m| m.len())
    }

    /// Returns the number of admitted revocation events (`DeadSlot` / `ClearedBank`) not yet
    /// processed by the worker (P1-05).
    #[must_use]
    pub fn in_flight_revocations(&self) -> u64 {
        self.in_flight_revocations.load(Ordering::Acquire)
    }

    pub(crate) fn complete_revocation_obligation(&self) {
        self.in_flight_revocations.fetch_sub(1, Ordering::AcqRel);
    }

    pub fn create(epoch: Arc<ActiveEpoch>) -> Result<EpochIntakeChannels, PublicationError> {
        let intake_cap = usize::try_from(epoch.limits.intake_jobs).map_err(|_| {
            PublicationError::ArithmeticOverflow {
                context: "intake_jobs_capacity",
            }
        })?;
        let control_cap =
            usize::try_from(epoch.budgets.control_queue_jobs.limit()).map_err(|_| {
                PublicationError::ArithmeticOverflow {
                    context: "control_queue_jobs_capacity",
                }
            })?;
        let (intake_tx, intake_rx) = crossbeam_channel::bounded(intake_cap.max(1));
        let (control_tx, control_rx) = crossbeam_channel::bounded(control_cap.max(1));
        let intake = Self::from_prepared_channels(epoch, intake_tx, control_tx);
        Ok(EpochIntakeChannels {
            intake,
            intake_rx,
            control_rx,
        })
    }

    #[must_use]
    pub const fn epoch(&self) -> &Arc<ActiveEpoch> {
        &self.epoch
    }

    /// Looks up the gate for `(slot, bank_id)` without creating one.
    pub fn get_gate(&self, slot: u64, bank_id: u64) -> Option<Arc<BankGate>> {
        self.gates
            .lock()
            .ok()
            .and_then(|map| map.get(&(slot, bank_id)).map(Arc::clone))
    }

    /// Removes a retired/evicted bank's gate to reclaim `metadata_index_bytes`.
    pub fn remove_gate(&self, slot: u64, bank_id: u64) {
        if let Ok(mut map) = self.gates.lock() {
            map.remove(&(slot, bank_id));
        }
    }

    fn get_or_create_gate(
        &self,
        slot: u64,
        bank_id: u64,
        now_mono_ns: u64,
    ) -> Result<Arc<BankGate>, PublicationError> {
        let mut map = self.gates.lock().map_err(|_| {
            self.epoch
                .invalidate_with_cause(Invalidation::SourceGap, "bank_gates_mutex_poisoned");
            PublicationError::SourceUnhealthy {
                reason: "intake gates mutex poisoned",
            }
        })?;
        if let Some(existing) = map.get(&(slot, bank_id)) {
            existing.record_observed_mono_ns(now_mono_ns);
            return Ok(Arc::clone(existing));
        }
        let max_gates = self.epoch.limits.pending_banks.saturating_mul(2);
        if (map.len() as u64) >= max_gates {
            self.epoch
                .invalidate_with_cause(Invalidation::ResourceLimit, "bank_gates_limit_exceeded");
            return Err(PublicationError::ResourceLimit {
                resource: "pending_banks",
                current: (map.len() as u64).saturating_add(1),
                limit: max_gates,
            });
        }
        let key_count = self.epoch.manifest.len();
        let gate_bytes = (key_count as u64)
            .checked_mul(std::mem::size_of::<AtomicU64>() as u64)
            .and_then(|n| n.checked_add(FIXED_ENTRY_OVERHEAD_BYTES))
            .ok_or(PublicationError::ArithmeticOverflow {
                context: "bank_gate_bytes",
            })?;
        let meta_ticket = match self.epoch.budgets.metadata_index_bytes.reserve(gate_bytes) {
            Ok(t) => t,
            Err(err) => {
                self.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "bank_gate_metadata_budget_exhausted",
                );
                return Err(err);
            }
        };
        let gate = Arc::new(BankGate::new(key_count, now_mono_ns, meta_ticket));
        map.insert((slot, bank_id), Arc::clone(&gate));
        Ok(gate)
    }

    /// Linearizes account admission with registration AND the per-bank BlockMeta fence at a
    /// single ordering point (P1-02 / P1-03 / §2.2.3).
    ///
    /// A callback that receives an `ingress_seq` for a tracked key is already counted as an active
    /// guard on `BankGate` before the linearization lock is released, so a subsequent `BlockMeta`
    /// fence can never observe the gate drained before this callback commits or drops.
    pub fn admit_account_linearized(
        registry: &PublicationRegistry,
        input: BorrowedAccount<'_>,
    ) -> Result<AccountIngress, PublicationError> {
        let admitted = registry.with_linearized_intake(input.slot, |seq, opt_intake| {
            let Some(intake) = opt_intake else {
                return Ok(None);
            };
            if intake.epoch.is_revoked() {
                return Err(PublicationError::Revoked {
                    reason: intake
                        .epoch
                        .fatal_reason()
                        .unwrap_or(Invalidation::SourceChanged),
                    revocation_epoch: intake.epoch.control_snapshot().revocation_epoch,
                });
            }
            if input.slot <= intake.epoch.activation_slot_exclusive {
                return Ok(None);
            }
            if input.slot < intake.gc_floor_slot() {
                let rev = intake
                    .epoch
                    .invalidate_with_cause(Invalidation::LateData, "account_intake_below_gc_floor");
                return Err(PublicationError::Revoked {
                    reason: Invalidation::LateData,
                    revocation_epoch: rev,
                });
            }
            let key_idx = intake.epoch.lookup_key(&input.key);
            let is_special = is_special_readiness_key(&input.key);
            if key_idx.is_none() && !is_special {
                return Ok(None);
            }

            let gate =
                intake.get_or_create_gate(input.slot, input.bank_id, input.callback_mono_ns)?;
            if is_special {
                gate.observe_special_key(&input.key);
            }
            let Some(key_idx) = key_idx else {
                return Ok(None);
            };

            let entry = intake.epoch.manifest[key_idx];
            let data_len = u64::try_from(input.data.len()).map_err(|_| {
                intake.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "account_data_len_overflow",
                );
                PublicationError::ArithmeticOverflow {
                    context: "admit_account_data_len",
                }
            })?;
            if data_len > entry.max_data_len || data_len > intake.epoch.limits.account_data_bytes {
                intake.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "account_data_bytes_limit_exceeded",
                );
                return Err(PublicationError::ResourceLimit {
                    resource: "account_data_bytes",
                    current: data_len,
                    limit: entry
                        .max_data_len
                        .min(intake.epoch.limits.account_data_bytes),
                });
            }

            // Enter account gate at the exact same linearization point as seq assignment (P1-03).
            if !gate.try_enter_account() {
                gate.mark_late();
                let rev = intake.epoch.invalidate_with_cause(
                    Invalidation::LateData,
                    "account_intake_after_fence_closed",
                );
                return Err(PublicationError::Revoked {
                    reason: Invalidation::LateData,
                    revocation_epoch: rev,
                });
            }

            // Increment bank-local & per-key admission counters before releasing lock so no
            // concurrent fence can observe active_guards == 0 or admitted_total == 0 prematurely.
            let new_total = gate
                .admitted_total
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
                .map(|n| n + 1);
            let Ok(new_total) = new_total else {
                intake.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "bank_account_callbacks_overflow",
                );
                gate.exit_account(None);
                return Err(PublicationError::ArithmeticOverflow {
                    context: "bank_account_callbacks",
                });
            };
            if new_total > intake.epoch.limits.bank_account_callbacks {
                intake.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "admit_bank_account_callbacks_limit_exceeded",
                );
                gate.exit_account(None);
                return Err(PublicationError::ResourceLimit {
                    resource: "bank_account_callbacks",
                    current: new_total,
                    limit: intake.epoch.limits.bank_account_callbacks,
                });
            }
            if gate.per_key_admitted[key_idx]
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
                .is_err()
            {
                intake.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "per_key_admitted_overflow",
                );
                gate.exit_account(None);
                return Err(PublicationError::ArithmeticOverflow {
                    context: "per_key_admitted",
                });
            }

            Ok(Some((Arc::clone(intake), gate, seq)))
        })?;

        let Some((intake, gate, seq)) = admitted else {
            return Ok(AccountIngress::noop());
        };

        // P1-03 test hook: paused after taking seq + active guard, before budget/watermark/commit.
        registry.fire_after_admit_seq_hook();

        // Reserve intake job + real payload bytes outside the registry lock BEFORE copying data.
        let job_ticket = match intake.epoch.budgets.intake_jobs.reserve(1) {
            Ok(t) => t,
            Err(err) => {
                intake.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "account_intake_jobs_budget_exhausted",
                );
                gate.exit_account(None);
                return Err(err);
            }
        };
        let charge = match account_payload_charge(input.data.len()) {
            Ok(c) => c,
            Err(err) => {
                drop(job_ticket);
                intake.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "account_payload_charge_overflow",
                );
                gate.exit_account(None);
                return Err(err);
            }
        };
        let byte_ticket = match intake.epoch.budgets.intake_bytes.reserve(charge) {
            Ok(t) => t,
            Err(err) => {
                drop(job_ticket);
                intake.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "account_intake_bytes_budget_exhausted",
                );
                gate.exit_account(None);
                return Err(err);
            }
        };

        // Immediately advance per-key observed_seq watermark (Release) so readers see staleness
        // before the next bank seals (§2.2.5 / V2 late_key_callback_revokes_before_next_seal).
        if let Err(err) = intake.epoch.update_watermark(&input.key, seq, input.slot) {
            drop(byte_ticket);
            drop(job_ticket);
            intake
                .epoch
                .invalidate_with_cause(Invalidation::SourceGap, "account_update_watermark_failed");
            gate.exit_account(None);
            return Err(err);
        }

        Ok(AccountIngress {
            active: Some(ActiveAccountGuard {
                epoch: Arc::clone(&intake.epoch),
                gate,
                intake_tx: intake.intake_tx.clone(),
                slot: input.slot,
                bank_id: input.bank_id,
                key: input.key,
                ingress_seq: seq,
                callback_mono_ns: input.callback_mono_ns,
                commit_mono_ns: None,
                committed: false,
                job_ticket: Some(job_ticket),
                byte_ticket: Some(byte_ticket),
            }),
        })
    }

    /// Linearizes BlockMeta account-fence closure with registration and account admission at the
    /// same ordering point (P1-02 / P1-03 / §2.2.3).
    pub fn close_accounts_linearized(
        registry: &PublicationRegistry,
        meta: BankMeta,
    ) -> Result<(), PublicationError> {
        let fenced = registry.with_linearized_intake(meta.slot, |fence_seq, opt_intake| {
            let Some(intake) = opt_intake else {
                return Ok(None);
            };
            if intake.epoch.is_revoked() {
                return Err(PublicationError::Revoked {
                    reason: intake
                        .epoch
                        .fatal_reason()
                        .unwrap_or(Invalidation::SourceChanged),
                    revocation_epoch: intake.epoch.control_snapshot().revocation_epoch,
                });
            }
            if meta.slot <= intake.epoch.activation_slot_exclusive {
                return Ok(None);
            }
            if meta.slot < intake.gc_floor_slot() {
                let rev = intake.epoch.invalidate_with_cause(
                    Invalidation::LateData,
                    "blockmeta_intake_below_gc_floor",
                );
                return Err(PublicationError::Revoked {
                    reason: Invalidation::LateData,
                    revocation_epoch: rev,
                });
            }
            let gate = intake.get_or_create_gate(meta.slot, meta.bank_id, meta.callback_mono_ns)?;
            let newly_closed = gate.close(fence_seq, meta.callback_mono_ns);
            if !newly_closed {
                let rev = intake.epoch.invalidate_with_cause(
                    Invalidation::LateData,
                    "blockmeta_duplicate_fence_close",
                );
                return Err(PublicationError::Revoked {
                    reason: Invalidation::LateData,
                    revocation_epoch: rev,
                });
            }
            Ok(Some((Arc::clone(intake), fence_seq)))
        })?;

        let Some((intake, fence_seq)) = fenced else {
            return Ok(());
        };
        let (job_ticket, byte_ticket) = intake.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)?;
        intake.try_send_intake(IntakeEvent::BlockMeta {
            meta,
            account_fence_seq: fence_seq,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        })
    }

    /// Linearizes consensus status callbacks (`Confirmed` / `Rooted`) without rejecting
    /// below `gc_floor_slot` at intake (consistency is checked in `BankManager`).
    pub(crate) fn sequence_covered_status_intake(
        registry: &PublicationRegistry,
        slot: u64,
    ) -> Result<Option<(Arc<EpochIntake>, u64)>, PublicationError> {
        registry.with_linearized_intake(slot, |seq, opt_intake| {
            let Some(intake) = opt_intake else {
                return Ok(None);
            };
            if intake.epoch.is_revoked() {
                return Err(PublicationError::Revoked {
                    reason: intake
                        .epoch
                        .fatal_reason()
                        .unwrap_or(Invalidation::SourceChanged),
                    revocation_epoch: intake.epoch.control_snapshot().revocation_epoch,
                });
            }
            if slot <= intake.epoch.activation_slot_exclusive {
                return Ok(None);
            }
            Ok(Some((Arc::clone(intake), seq)))
        })
    }

    /// Linearizes any non-account data callback with registration so no `slot > S` callback can
    /// ever observe an empty or stale intake (P1-02). Data below `gc_floor_slot` is `LateData`.
    pub(crate) fn sequence_covered_intake(
        registry: &PublicationRegistry,
        slot: u64,
    ) -> Result<Option<(Arc<EpochIntake>, u64)>, PublicationError> {
        registry.with_linearized_intake(slot, |seq, opt_intake| {
            let Some(intake) = opt_intake else {
                return Ok(None);
            };
            if intake.epoch.is_revoked() {
                return Err(PublicationError::Revoked {
                    reason: intake
                        .epoch
                        .fatal_reason()
                        .unwrap_or(Invalidation::SourceChanged),
                    revocation_epoch: intake.epoch.control_snapshot().revocation_epoch,
                });
            }
            if slot <= intake.epoch.activation_slot_exclusive {
                return Ok(None);
            }
            if slot < intake.gc_floor_slot() {
                let rev = intake.epoch.invalidate_with_cause(
                    Invalidation::LateData,
                    "covered_intake_slot_below_gc_floor",
                );
                return Err(PublicationError::Revoked {
                    reason: Invalidation::LateData,
                    revocation_epoch: rev,
                });
            }
            Ok(Some((Arc::clone(intake), seq)))
        })
    }

    /// Admits an account callback before legacy owner-drop filtering (§2.2.3, §2.2.6).
    pub fn admit_account(
        &self,
        registry: &PublicationRegistry,
        input: BorrowedAccount<'_>,
    ) -> Result<AccountIngress, PublicationError> {
        Self::admit_account_linearized(registry, input)
    }

    /// Closes account admission for `meta.bank_id` at `BlockMeta` ingress and enqueues `BlockMeta`
    /// (§2.2.3 / §2.2.6). Already-admitted account guards may still finish and enqueue.
    pub fn close_accounts(
        &self,
        registry: &PublicationRegistry,
        meta: BankMeta,
    ) -> Result<(), PublicationError> {
        Self::close_accounts_linearized(registry, meta)
    }

    /// Sends a bounded [`ReconstructionReceipt`] over the independent control queue (§2.2.4 / §2.2.6).
    pub fn on_reconstructed(&self, receipt: ReconstructionReceipt) -> Result<(), PublicationError> {
        if self.epoch.is_revoked() {
            return Err(PublicationError::Revoked {
                reason: self
                    .epoch
                    .fatal_reason()
                    .unwrap_or(Invalidation::SourceChanged),
                revocation_epoch: self.epoch.control_snapshot().revocation_epoch,
            });
        }
        if receipt.slot <= self.epoch.activation_slot_exclusive {
            return Ok(());
        }
        let job_ticket = match self.epoch.budgets.control_queue_jobs.reserve(1) {
            Ok(t) => t,
            Err(err) => {
                self.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "control_queue_jobs_budget_exhausted",
                );
                return Err(err);
            }
        };
        let byte_cost = (std::mem::size_of::<ReconstructionReceipt>() as u64)
            .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES);
        let byte_ticket = match self.epoch.budgets.control_queue_bytes.reserve(byte_cost) {
            Ok(t) => t,
            Err(err) => {
                drop(job_ticket);
                self.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "control_queue_bytes_budget_exhausted",
                );
                return Err(err);
            }
        };
        match self
            .control_tx
            .try_send(ControlEvent::ReconstructionReceipt {
                receipt,
                _job_ticket: job_ticket,
                _byte_ticket: byte_ticket,
            }) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                let rev = self.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "control_queue_channel_full",
                );
                Err(PublicationError::Revoked {
                    reason: Invalidation::ResourceLimit,
                    revocation_epoch: rev,
                })
            }
            Err(TrySendError::Disconnected(_)) => {
                let rev = self.epoch.invalidate_with_cause(
                    Invalidation::SourceGap,
                    "control_queue_channel_disconnected",
                );
                Err(PublicationError::Revoked {
                    reason: Invalidation::SourceGap,
                    revocation_epoch: rev,
                })
            }
        }
    }

    pub fn enqueue_created_bank_linearized(
        registry: &PublicationRegistry,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        let Some((intake, seq)) = Self::sequence_covered_intake(registry, slot)? else {
            return Ok(());
        };
        let _ = intake.get_or_create_gate(slot, bank_id, callback_mono_ns)?;
        let (job_ticket, byte_ticket) = intake.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)?;
        intake.try_send_intake(IntakeEvent::CreatedBank {
            slot,
            bank_id,
            parent_slot,
            ingress_seq: seq,
            callback_mono_ns,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        })
    }

    pub fn enqueue_processed_linearized(
        registry: &PublicationRegistry,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        let Some((intake, seq)) = Self::sequence_covered_intake(registry, slot)? else {
            return Ok(());
        };
        let _ = intake.get_or_create_gate(slot, bank_id, callback_mono_ns)?;
        let (job_ticket, byte_ticket) = intake.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)?;
        intake.try_send_intake(IntakeEvent::Processed {
            slot,
            bank_id,
            parent_slot,
            ingress_seq: seq,
            callback_mono_ns,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        })
    }

    pub fn enqueue_confirmed_linearized(
        registry: &PublicationRegistry,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        let Some((intake, seq)) = Self::sequence_covered_status_intake(registry, slot)? else {
            return Ok(());
        };
        let (job_ticket, byte_ticket) = intake.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)?;
        intake.try_send_intake(IntakeEvent::Confirmed {
            slot,
            bank_id,
            parent_slot,
            ingress_seq: seq,
            callback_mono_ns,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        })
    }

    pub fn enqueue_rooted_linearized(
        registry: &PublicationRegistry,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        let Some((intake, seq)) = Self::sequence_covered_status_intake(registry, slot)? else {
            return Ok(());
        };
        let (job_ticket, byte_ticket) = intake.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)?;
        intake.try_send_intake(IntakeEvent::Rooted {
            slot,
            bank_id,
            parent_slot,
            ingress_seq: seq,
            callback_mono_ns,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_transaction_linearized(
        registry: &PublicationRegistry,
        slot: u64,
        bank_id: u64,
        index: u64,
        signature: [u8; 64],
        is_vote: bool,
        failed: bool,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        let Some((intake, seq)) = Self::sequence_covered_intake(registry, slot)? else {
            return Ok(());
        };
        let _ = intake.get_or_create_gate(slot, bank_id, callback_mono_ns)?;
        let (job_ticket, byte_ticket) = intake.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)?;
        intake.try_send_intake(IntakeEvent::Transaction {
            slot,
            bank_id,
            index,
            signature,
            is_vote,
            failed,
            ingress_seq: seq,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_entry_linearized(
        registry: &PublicationRegistry,
        slot: u64,
        bank_id: u64,
        index: u64,
        starting_transaction_index: u64,
        executed_transaction_count: u64,
        num_hashes: u64,
        hash: [u8; 32],
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        let Some((intake, seq)) = Self::sequence_covered_intake(registry, slot)? else {
            return Ok(());
        };
        let _ = intake.get_or_create_gate(slot, bank_id, callback_mono_ns)?;
        let (job_ticket, byte_ticket) = intake.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)?;
        intake.try_send_intake(IntakeEvent::Entry {
            slot,
            bank_id,
            index,
            starting_transaction_index,
            executed_transaction_count,
            num_hashes,
            hash,
            ingress_seq: seq,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        })
    }

    pub fn enqueue_block_footer_linearized(
        registry: &PublicationRegistry,
        slot: u64,
        bank_id: u64,
        footer_digest: [u8; 32],
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        let Some((intake, seq)) = Self::sequence_covered_intake(registry, slot)? else {
            return Ok(());
        };
        let _ = intake.get_or_create_gate(slot, bank_id, callback_mono_ns)?;
        let (job_ticket, byte_ticket) = intake.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)?;
        intake.try_send_intake(IntakeEvent::BlockFooter {
            slot,
            bank_id,
            footer_digest,
            ingress_seq: seq,
            callback_mono_ns,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        })
    }

    pub fn enqueue_dead_slot_linearized(
        registry: &PublicationRegistry,
        slot: u64,
    ) -> Result<(), PublicationError> {
        let admitted = registry.with_linearized_intake(slot, |seq, opt_intake| {
            let Some(intake) = opt_intake else {
                return Ok(None);
            };
            if intake.epoch.is_revoked() {
                return Err(PublicationError::Revoked {
                    reason: intake
                        .epoch
                        .fatal_reason()
                        .unwrap_or(Invalidation::SourceChanged),
                    revocation_epoch: intake.epoch.control_snapshot().revocation_epoch,
                });
            }
            if slot <= intake.epoch.activation_slot_exclusive {
                return Ok(None);
            }
            // Record revocation obligation atomically inside linearization before enqueue (P1-05).
            intake.in_flight_revocations.fetch_add(1, Ordering::AcqRel);
            Ok(Some((Arc::clone(intake), seq)))
        })?;
        let Some((intake, seq)) = admitted else {
            return Ok(());
        };
        let (job_ticket, byte_ticket) = match intake.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)
        {
            Ok(t) => t,
            Err(err) => {
                intake.in_flight_revocations.fetch_sub(1, Ordering::AcqRel);
                return Err(err);
            }
        };
        let res = intake.try_send_intake(IntakeEvent::DeadSlot {
            slot,
            ingress_seq: seq,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        });
        if res.is_err() {
            intake.in_flight_revocations.fetch_sub(1, Ordering::AcqRel);
        }
        res
    }

    pub fn enqueue_cleared_bank_linearized(
        registry: &PublicationRegistry,
        slot: u64,
        cleared_bank_id: u64,
    ) -> Result<(), PublicationError> {
        let admitted = registry.with_linearized_intake(slot, |seq, opt_intake| {
            let Some(intake) = opt_intake else {
                return Ok(None);
            };
            if intake.epoch.is_revoked() {
                return Err(PublicationError::Revoked {
                    reason: intake
                        .epoch
                        .fatal_reason()
                        .unwrap_or(Invalidation::SourceChanged),
                    revocation_epoch: intake.epoch.control_snapshot().revocation_epoch,
                });
            }
            if slot <= intake.epoch.activation_slot_exclusive {
                return Ok(None);
            }
            // Record revocation obligation atomically inside linearization before enqueue (P1-05).
            intake.in_flight_revocations.fetch_add(1, Ordering::AcqRel);
            Ok(Some((Arc::clone(intake), seq)))
        })?;
        let Some((intake, seq)) = admitted else {
            return Ok(());
        };
        let (job_ticket, byte_ticket) = match intake.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)
        {
            Ok(t) => t,
            Err(err) => {
                intake.in_flight_revocations.fetch_sub(1, Ordering::AcqRel);
                return Err(err);
            }
        };
        let res = intake.try_send_intake(IntakeEvent::ClearedBank {
            slot,
            cleared_bank_id,
            ingress_seq: seq,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        });
        if res.is_err() {
            intake.in_flight_revocations.fetch_sub(1, Ordering::AcqRel);
        }
        res
    }

    pub fn enqueue_reconstruction_gc(&self, cutoff_slot: u64) -> Result<(), PublicationError> {
        if self.epoch.is_revoked() {
            return Ok(());
        }
        let (job_ticket, byte_ticket) = self.reserve_intake_item(FIXED_ENTRY_OVERHEAD_BYTES)?;
        self.try_send_intake(IntakeEvent::ReconstructionGc {
            cutoff_slot,
            _job_ticket: job_ticket,
            _byte_ticket: byte_ticket,
        })
    }

    fn reserve_intake_item(
        &self,
        bytes: u64,
    ) -> Result<(BudgetTicket, BudgetTicket), PublicationError> {
        let job_ticket = match self.epoch.budgets.intake_jobs.reserve(1) {
            Ok(t) => t,
            Err(err) => {
                self.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "intake_jobs_budget_exhausted",
                );
                return Err(err);
            }
        };
        let byte_ticket = match self.epoch.budgets.intake_bytes.reserve(bytes) {
            Ok(t) => t,
            Err(err) => {
                drop(job_ticket);
                self.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "intake_bytes_budget_exhausted",
                );
                return Err(err);
            }
        };
        Ok((job_ticket, byte_ticket))
    }

    fn try_send_intake(&self, event: IntakeEvent) -> Result<(), PublicationError> {
        match self.intake_tx.try_send(event) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                let rev = self
                    .epoch
                    .invalidate_with_cause(Invalidation::ResourceLimit, "intake_channel_full");
                Err(PublicationError::Revoked {
                    reason: Invalidation::ResourceLimit,
                    revocation_epoch: rev,
                })
            }
            Err(TrySendError::Disconnected(_)) => {
                let rev = self
                    .epoch
                    .invalidate_with_cause(Invalidation::SourceGap, "intake_channel_disconnected");
                Err(PublicationError::Revoked {
                    reason: Invalidation::SourceGap,
                    revocation_epoch: rev,
                })
            }
        }
    }
}

/// Reads `CLOCK_MONOTONIC` in nanoseconds; fails closed on OS clock error (no silent 0 fallback).
pub fn now_mono_ns() -> Result<u64, PublicationError> {
    monotonic_now_ns()
}

fn is_special_readiness_key(key: &[u8; 32]) -> bool {
    LS_MUST_HAVE_SYSVARS.iter().any(|s| s == key) || key == &*LS_ALPENGLOW_CLOCK_ACCOUNT
}
