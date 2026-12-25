//! Per-bank delta accumulation, exact sealing, parent disambiguation, fork/Dead/ClearedBank
//! revocation, and deadline enforcement (§2.2.3, §2.2.4, §2.2.5).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use solana_shm_accounts::publication::codec::{
    compute_delta_digest, compute_key_counts_digest, encode_account_record,
};
use solana_shm_accounts::publication::identity::{
    hash_blockmeta, hash_entries, hash_processed, hash_transactions, raw_sha256, AccountRecord,
    BankRecord, CompletionRecord, KeyCountRecord, OwnedAccountRecord, PathProofNode, DOMAIN_PREFIX,
};
use solana_shm_accounts::publication::layout::{
    AccountSourceKind, AccountState, CompletionKind, ACCOUNT_FLAG_LAST_WRITE_PAIR,
    ACCOUNT_FLAG_RAW_TOMBSTONE, ACCOUNT_FLAG_SIGNATURE, ACCOUNT_FLAG_WRITE_VERSION, ACCOUNT_STRIDE,
    BANK_FLAG_FOOTER_PRESENT, BANK_FLAG_FOOTER_REQUIRED, BANK_FLAG_PARENT_ID_PRESENT,
    COMPLETION_CHECKS_FULL, COMPLETION_FLAG_HAS_ACCOUNT_CALLBACKS,
};
use solana_shm_accounts::publication::{Invalidation, PublicationError};

use crate::publication::budget::{
    account_payload_charge, vec_capacity_charge, BudgetTicket, FIXED_ENTRY_OVERHEAD_BYTES,
};
use crate::publication::ingress::{
    BankMeta, ControlEvent, EpochIntake, IntakeEvent, OwnedAccount, ReconstructionReceipt,
};
use crate::publication::registry::ActiveEpoch;
use crate::publication::revocation_log::{BankFailureContext, ParentCompletionState};

/// Default bank completion deadline: 15 seconds from first observation (§2.1.6 / §2.2.5).
pub const DEFAULT_COMPLETION_DEADLINE_NS: u64 = 15_000_000_000;
/// Default account fence drain deadline: 1 second after BlockMeta closes the gate (§2.1.6).
pub const DEFAULT_FENCE_DRAIN_DEADLINE_NS: u64 = 1_000_000_000;

/// Bank key `(slot, bank_id)`.
pub type BankKey = (u64, u64);

#[derive(Debug, Clone)]
struct RetainedAccountEvent {
    ingress_seq: u64,
    callback_mono_ns: u64,
    owned: Arc<OwnedAccountRecord>,
}

#[derive(Debug, Clone)]
struct TxRecord {
    signature: [u8; 64],
    is_vote: bool,
    failed: bool,
}

#[derive(Debug, Clone, Copy)]
struct EntryRecord {
    starting_transaction_index: u64,
    executed_transaction_count: u64,
    num_hashes: u64,
    hash: [u8; 32],
}

/// Completed, immutable DeltaProof for a single frozen bank (§2.1.5, §2.1.8, §2.2.4).
#[derive(Debug)]
pub struct CompletedDelta {
    pub bank: BankRecord,
    pub completion: CompletionRecord,
    pub key_counts: Vec<KeyCountRecord>,
    pub delta_accounts: Vec<OwnedAccountRecord>,
    pub executed_transaction_count: u64,
    pub entries_count: u64,
    pub seal_mono_ns: u64,
    // Tickets drop last, after payload vectors.
    _delta_ticket: BudgetTicket,
    _meta_ticket: BudgetTicket,
}

impl CompletedDelta {
    #[must_use]
    pub fn to_path_proof_node(&self) -> PathProofNode {
        PathProofNode {
            bank: self.bank,
            completion: self.completion,
            key_counts: self.key_counts.clone(),
            delta_accounts: self.delta_accounts.clone(),
        }
    }
}

#[derive(Debug)]
pub struct RootRecord {
    pub slot: u64,
    pub bank_id: u64,
    pub parent_slot: Option<u64>,
    /// Exact validated parent `(parent_slot, parent_bank_id)` preserved when a validated
    /// `ConfirmedRecord` is promoted to `RootRecord` (P1-01).
    pub validated_parent: Option<BankKey>,
    pub rooted_ingress_seq: u64,
    _entry_ticket: BudgetTicket,
}

#[derive(Debug)]
struct ConfirmedRecord {
    slot: u64,
    bank_id: u64,
    parent_slot: Option<u64>,
    /// Exact validated parent `(parent_slot, parent_bank_id)` once verified against the
    /// confirmed bank's `BlockMeta`/hash and unique known parent identity (D3).
    validated_parent: Option<BankKey>,
    _entry_ticket: BudgetTicket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetiredReason {
    Dead,
    Cleared,
    Abandoned,
}

#[derive(Debug)]
struct RetiredEntry {
    #[allow(dead_code)]
    reason: RetiredReason,
    _entry_ticket: BudgetTicket,
}

#[derive(Debug)]
struct BankAccumulator {
    first_observed_mono_ns: u64,
    created_bank: Option<(Option<u64>, u64, u64)>, // (parent_slot, seq, mono_ns)
    processed: Option<(Option<u64>, u64, u64)>,    // (parent_slot, seq, mono_ns)
    blockmeta: Option<(BankMeta, u64)>,            // (meta, account_fence_seq)
    footer: Option<([u8; 32], u64, u64)>,          // (footer_digest, seq, mono_ns)
    receipt: Option<ReconstructionReceipt>,

    // Account callbacks retained in ingress_seq order (sharing Arc payload, zero extra copies; P1-07).
    account_events: BTreeMap<u64, RetainedAccountEvent>,
    // Deduplication / conflict map keyed by (key, write_version); sole data allocation per unique version.
    identities: HashMap<([u8; 32], u64), Arc<OwnedAccountRecord>>,
    // Highest write_version selected per manifest key index (shares Arc with `identities`).
    selected_by_key: BTreeMap<usize, (u64, Arc<OwnedAccountRecord>)>,
    per_key_retained: Vec<u64>,
    per_key_last_seq: Vec<u64>,
    signed_callbacks: u64,
    null_callbacks: u64,
    duplicate_account_callbacks: u64,
    first_account_seq: u64,
    last_account_seq: u64,
    first_account_mono_ns: u64,
    last_account_mono_ns: u64,

    // Exact transaction and entry sets.
    transactions: BTreeMap<u64, TxRecord>,
    tx_signatures: HashSet<[u8; 64]>,
    entries: BTreeMap<u64, EntryRecord>,

    bank_delta_bytes: u64,
    delta_ticket: BudgetTicket,
    _pending_ticket: BudgetTicket,
}

impl BankAccumulator {
    fn new(
        key_count: usize,
        first_observed_mono_ns: u64,
        delta_ticket: BudgetTicket,
        pending_ticket: BudgetTicket,
    ) -> Self {
        Self {
            first_observed_mono_ns,
            created_bank: None,
            processed: None,
            blockmeta: None,
            footer: None,
            receipt: None,
            account_events: BTreeMap::new(),
            identities: HashMap::new(),
            selected_by_key: BTreeMap::new(),
            per_key_retained: vec![0u64; key_count],
            per_key_last_seq: vec![0u64; key_count],
            signed_callbacks: 0,
            null_callbacks: 0,
            duplicate_account_callbacks: 0,
            first_account_seq: 0,
            last_account_seq: 0,
            first_account_mono_ns: 0,
            last_account_mono_ns: 0,
            transactions: BTreeMap::new(),
            tx_signatures: HashSet::new(),
            entries: BTreeMap::new(),
            bank_delta_bytes: delta_ticket.amount(),
            delta_ticket,
            _pending_ticket: pending_ticket,
        }
    }

    const fn record_observed_mono_ns(&mut self, mono_ns: u64) {
        if mono_ns > 0
            && (self.first_observed_mono_ns == 0 || mono_ns < self.first_observed_mono_ns)
        {
            self.first_observed_mono_ns = mono_ns;
        }
    }

    fn declared_parent_slot(&self) -> Option<u64> {
        self.blockmeta
            .map(|(m, _)| m.parent_slot)
            .or_else(|| self.receipt.map(|r| r.parent_slot))
            .or_else(|| self.created_bank.and_then(|(p, _, _)| p))
            .or_else(|| self.processed.and_then(|(p, _, _)| p))
    }

    /// Returns the declared `parent_slot` only when all observed callbacks agree.
    /// Returns `Err(())` if any two observed callbacks disagree (must never be silently retired).
    fn consistent_declared_parent_slot(&self) -> Result<Option<u64>, ()> {
        let mut found: Option<u64> = None;
        let candidates = [
            self.blockmeta.map(|(m, _)| m.parent_slot),
            self.receipt.map(|r| r.parent_slot),
            self.created_bank.and_then(|(p, _, _)| p),
            self.processed.and_then(|(p, _, _)| p),
        ];
        for cand in candidates.into_iter().flatten() {
            if let Some(prev) = found {
                if prev != cand {
                    return Err(());
                }
            } else {
                found = Some(cand);
            }
        }
        Ok(found)
    }

    fn charge_delta(&mut self, bytes: u64, per_bank_cap: u64) -> Result<(), PublicationError> {
        let Some(next) = self.bank_delta_bytes.checked_add(bytes) else {
            return Err(PublicationError::ArithmeticOverflow {
                context: "per_bank_delta_bytes",
            });
        };
        if next > per_bank_cap {
            return Err(PublicationError::ResourceLimit {
                resource: "per_bank_delta_bytes",
                current: next,
                limit: per_bank_cap,
            });
        }
        self.delta_ticket.grow(bytes)?;
        self.bank_delta_bytes = next;
        Ok(())
    }
}

/// Manages all pending banks, completed DeltaProofs, rooted anchors, and fork/revocation rules
/// for a single active coverage epoch.
pub struct BankManager {
    epoch: Arc<ActiveEpoch>,
    intake: Arc<EpochIntake>,
    pending: BTreeMap<BankKey, BankAccumulator>,
    completed: BTreeMap<BankKey, CompletedDelta>,
    sealed_banks: BTreeSet<BankKey>,
    roots: BTreeMap<u64, RootRecord>,
    confirmed: BTreeMap<u64, ConfirmedRecord>,
    authoritative_by_slot: BTreeMap<u64, u64>,
    /// Validated authoritative parent-to-child edges (`parent -> authoritative child`) populated
    /// whenever a `Confirmed` or `Rooted` parent edge is validated (N0-02). Excludes every other
    /// sibling child of the same parent regardless of slot order.
    authoritative_child_by_parent: BTreeMap<BankKey, BankKey>,
    retired: BTreeMap<BankKey, RetiredEntry>,
    dead_slots: BTreeSet<u64>,
    published_chain: BTreeSet<BankKey>,
    published_by_slot: BTreeMap<u64, (u64, [u8; 32])>,
    published_children_by_parent: BTreeMap<BankKey, BankKey>,
    published_head: Option<BankKey>,
    baseline_anchors: BTreeSet<BankKey>,
    normalization_chain: BTreeSet<BankKey>,
    lineage_parents: BTreeMap<BankKey, BankKey>,
    gc_floor_slot: u64,
    completion_deadline_ns: u64,
    fence_drain_deadline_ns: u64,
}

impl BankManager {
    #[must_use]
    pub const fn new(
        epoch: Arc<ActiveEpoch>,
        intake: Arc<EpochIntake>,
        completion_deadline_ns: u64,
        fence_drain_deadline_ns: u64,
    ) -> Self {
        Self {
            epoch,
            intake,
            pending: BTreeMap::new(),
            completed: BTreeMap::new(),
            sealed_banks: BTreeSet::new(),
            roots: BTreeMap::new(),
            confirmed: BTreeMap::new(),
            authoritative_by_slot: BTreeMap::new(),
            authoritative_child_by_parent: BTreeMap::new(),
            retired: BTreeMap::new(),
            dead_slots: BTreeSet::new(),
            published_chain: BTreeSet::new(),
            published_by_slot: BTreeMap::new(),
            published_children_by_parent: BTreeMap::new(),
            published_head: None,
            baseline_anchors: BTreeSet::new(),
            normalization_chain: BTreeSet::new(),
            lineage_parents: BTreeMap::new(),
            gc_floor_slot: 0,
            completion_deadline_ns,
            fence_drain_deadline_ns,
        }
    }

    #[must_use]
    pub const fn epoch(&self) -> &Arc<ActiveEpoch> {
        &self.epoch
    }

    #[must_use]
    pub const fn intake(&self) -> &Arc<EpochIntake> {
        &self.intake
    }

    #[must_use]
    pub fn completed(&self, key: BankKey) -> Option<&CompletedDelta> {
        self.completed.get(&key)
    }

    #[must_use]
    pub const fn completed_map(&self) -> &BTreeMap<BankKey, CompletedDelta> {
        &self.completed
    }

    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    #[must_use]
    pub fn is_retired(&self, key: BankKey) -> bool {
        self.retired.contains_key(&key)
    }

    #[must_use]
    pub fn root_for_slot(&self, slot: u64) -> Option<&RootRecord> {
        self.roots.get(&slot)
    }

    #[must_use]
    pub const fn roots(&self) -> &BTreeMap<u64, RootRecord> {
        &self.roots
    }

    pub fn mark_baseline_anchor(&mut self, key: BankKey) {
        self.baseline_anchors.insert(key);
    }

    /// Records every ancestor bank along the verified BootstrapRoot normalization chain so
    /// multi-level ancestor revocations (`Dead` / `ClearedBank`) and competing banks are caught
    /// (P1-04 / P1-05).
    pub fn mark_normalization_chain(&mut self, full_chain: &[BankKey]) {
        for &k in full_chain {
            self.normalization_chain.insert(k);
        }
        for pair in full_chain.windows(2) {
            self.lineage_parents.insert(pair[1], pair[0]);
        }
    }

    pub fn mark_published_bank(&mut self, key: BankKey) {
        self.published_chain.insert(key);
        if let Some(delta) = self.completed.get(&key) {
            self.published_by_slot
                .insert(key.0, (key.1, delta.bank.last_blockhash));
            if (delta.bank.flags & BANK_FLAG_PARENT_ID_PRESENT) != 0 {
                let parent = (delta.bank.parent_slot, delta.bank.parent_bank_id);
                self.published_children_by_parent.insert(parent, key);
                self.lineage_parents.insert(key, parent);
            }
        }
        self.published_head = Some(key);
    }

    #[must_use]
    pub const fn published_head(&self) -> Option<BankKey> {
        self.published_head
    }

    /// Returns completed child banks whose resolved parent matches `parent_key` and `slot > parent_slot`,
    /// excluding any child already published, retired, or ruled out by a validated Confirmed/Rooted edge.
    pub fn completed_children_of(&self, parent_key: BankKey) -> Vec<BankKey> {
        let Some(parent_delta) = self.completed.get(&parent_key) else {
            return Vec::new();
        };
        let parent_hash = parent_delta.bank.last_blockhash;
        self.completed
            .iter()
            .filter_map(|(&k, d)| {
                let has_parent_id = (d.bank.flags & BANK_FLAG_PARENT_ID_PRESENT) != 0;
                if has_parent_id
                    && d.bank.slot > parent_key.0
                    && d.bank.parent_slot == parent_key.0
                    && d.bank.parent_bank_id == parent_key.1
                    && d.bank.parent_last_blockhash == parent_hash
                    && !self.published_chain.contains(&k)
                    && !self.retired.contains_key(&k)
                    && !is_abandoned(&self.roots, k)
                    && !is_abandoned_by_confirmed(&self.confirmed, k)
                    && !self.is_excluded_by_authoritative_sibling(k)
                    && self
                        .authoritative_child_by_parent
                        .get(&parent_key)
                        .is_none_or(|&auth_child| auth_child == k)
                    && self
                        .authoritative_by_slot
                        .get(&k.0)
                        .is_none_or(|&winner| winner == k.1)
                {
                    Some(k)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Pre-publish check verifying `child_key` is still permitted as the next child of
    /// `parent_key` and has not been excluded by any validated authoritative sibling or fork edge
    /// (N0-02).
    #[must_use]
    pub fn check_can_publish_child(&self, parent_key: BankKey, child_key: BankKey) -> bool {
        !self.retired.contains_key(&child_key)
            && !is_abandoned(&self.roots, child_key)
            && !is_abandoned_by_confirmed(&self.confirmed, child_key)
            && !self.is_excluded_by_authoritative_sibling(child_key)
            && self
                .authoritative_child_by_parent
                .get(&parent_key)
                .is_none_or(|&auth_child| auth_child == child_key)
            && self
                .authoritative_by_slot
                .get(&child_key.0)
                .is_none_or(|&winner| winner == child_key.1)
    }

    /// Processes a single data-plane intake event and returns any newly completed bank keys.
    pub fn handle_intake_event(
        &mut self,
        event: IntakeEvent,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        let is_revocation = matches!(
            event,
            IntakeEvent::DeadSlot { .. } | IntakeEvent::ClearedBank { .. }
        );
        if self.epoch.is_revoked() {
            if is_revocation {
                self.intake.complete_revocation_obligation();
            }
            return Ok(Vec::new());
        }
        match event {
            IntakeEvent::Account { account, .. } => self.on_account(account, now_mono_ns),
            IntakeEvent::CreatedBank {
                slot,
                bank_id,
                parent_slot,
                ingress_seq,
                callback_mono_ns,
                ..
            } => self.on_created_bank(
                slot,
                bank_id,
                parent_slot,
                ingress_seq,
                callback_mono_ns,
                now_mono_ns,
            ),
            IntakeEvent::Processed {
                slot,
                bank_id,
                parent_slot,
                ingress_seq,
                callback_mono_ns,
                ..
            } => self.on_processed(
                slot,
                bank_id,
                parent_slot,
                ingress_seq,
                callback_mono_ns,
                now_mono_ns,
            ),
            IntakeEvent::Confirmed {
                slot,
                bank_id,
                parent_slot,
                ingress_seq,
                ..
            } => {
                self.on_confirmed(slot, bank_id, parent_slot, ingress_seq)?;
                Ok(Vec::new())
            }
            IntakeEvent::Rooted {
                slot,
                bank_id,
                parent_slot,
                ingress_seq,
                ..
            } => {
                self.on_rooted(slot, bank_id, parent_slot, ingress_seq)?;
                Ok(Vec::new())
            }
            IntakeEvent::BlockMeta {
                meta,
                account_fence_seq,
                ..
            } => self.on_block_meta(meta, account_fence_seq, now_mono_ns),
            IntakeEvent::BlockFooter {
                slot,
                bank_id,
                footer_digest,
                ingress_seq,
                callback_mono_ns,
                ..
            } => self.on_block_footer(
                slot,
                bank_id,
                footer_digest,
                ingress_seq,
                callback_mono_ns,
                now_mono_ns,
            ),
            IntakeEvent::Transaction {
                slot,
                bank_id,
                index,
                signature,
                is_vote,
                failed,
                ..
            } => self.on_transaction(
                slot,
                bank_id,
                index,
                signature,
                is_vote,
                failed,
                now_mono_ns,
            ),
            IntakeEvent::Entry {
                slot,
                bank_id,
                index,
                starting_transaction_index,
                executed_transaction_count,
                num_hashes,
                hash,
                ..
            } => self.on_entry(
                slot,
                bank_id,
                index,
                starting_transaction_index,
                executed_transaction_count,
                num_hashes,
                hash,
                now_mono_ns,
            ),
            IntakeEvent::DeadSlot { slot, .. } => {
                let res = self.on_dead_slot(slot);
                self.intake.complete_revocation_obligation();
                res?;
                Ok(Vec::new())
            }
            IntakeEvent::ClearedBank {
                slot,
                cleared_bank_id,
                ..
            } => {
                let res = self.on_cleared_bank(slot, cleared_bank_id);
                self.intake.complete_revocation_obligation();
                res?;
                Ok(Vec::new())
            }
            IntakeEvent::ReconstructionGc { cutoff_slot, .. } => {
                self.gc_floor_slot = self.gc_floor_slot.max(cutoff_slot);
                if self.published_head.is_some() {
                    self.reclaim_behind_floor(cutoff_slot);
                }
                Ok(Vec::new())
            }
        }
    }

    /// Processes a control-plane receipt from `block_reconstruction`.
    pub fn handle_control_event(
        &mut self,
        event: ControlEvent,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        if self.epoch.is_revoked() {
            return Ok(Vec::new());
        }
        match event {
            ControlEvent::ReconstructionReceipt { receipt, .. } => {
                self.on_reconstruction_receipt(receipt, now_mono_ns)
            }
        }
    }

    /// Sweeps pending banks against fixed completion (15s) and fence-drain (1s) deadlines.
    /// Checks fixed deadlines BEFORE attempting completion so a late item arriving at or after
    /// the deadline can never bypass timeout (P1-06 / §2.2.5).
    pub fn poll_pending_and_deadlines(
        &mut self,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        if self.epoch.is_revoked() {
            return Ok(Vec::new());
        }
        let keys: Vec<BankKey> = self.pending.keys().copied().collect();
        let mut newly_completed = Vec::new();
        for key in keys {
            if !self.pending.contains_key(&key) {
                continue;
            }
            // N0-02 / D2: retire already-proven abandoned pending siblings BEFORE checking
            // deadlines so an excluded sibling (including a higher-slot sibling of a validated
            // Confirmed/Rooted child) is retired rather than firing CompletionTimeout.
            if self.retire_if_proven_abandoned(key)? {
                continue;
            }
            self.check_bank_deadlines(key, now_mono_ns)?;
            if let Some(done) = self.try_complete_bank(key, now_mono_ns)? {
                newly_completed.extend(done);
            }
        }
        Ok(newly_completed)
    }

    /// Checks fixed 15s bank completion deadline and 1s fence-drain deadline for `key` (P1-06).
    fn check_bank_deadlines(&self, key: BankKey, now_mono_ns: u64) -> Result<(), PublicationError> {
        let Some(acc) = self.pending.get(&key) else {
            return Ok(());
        };
        let gate = self.intake.get_gate(key.0, key.1);
        let gate_first = gate.as_ref().map_or(0, |g| g.first_observed_mono_ns());
        let earliest_obs = match (acc.first_observed_mono_ns, gate_first) {
            (0, g) => g,
            (a, 0) => a,
            (a, g) => a.min(g),
        };
        if earliest_obs > 0
            && now_mono_ns.saturating_sub(earliest_obs) >= self.completion_deadline_ns
        {
            return Err(self.fail_epoch_with_bank_context(
                Invalidation::CompletionTimeout,
                "bank_completion_deadline_exceeded",
                key,
                now_mono_ns,
            ));
        }
        if let Some(gate) = gate {
            let fenced_at = gate.fenced_mono_ns();
            if fenced_at > 0 {
                if gate.active_guards() > 0 {
                    if now_mono_ns.saturating_sub(fenced_at) >= self.fence_drain_deadline_ns {
                        return Err(self.fail_epoch_with_bank_context(
                            Invalidation::CompletionTimeout,
                            "bank_fence_drain_active_deadline_exceeded",
                            key,
                            now_mono_ns,
                        ));
                    }
                } else {
                    let drained_at = gate.drained_mono_ns();
                    if drained_at > 0
                        && drained_at.saturating_sub(fenced_at) >= self.fence_drain_deadline_ns
                    {
                        return Err(self.fail_epoch_with_bank_context(
                            Invalidation::CompletionTimeout,
                            "bank_fence_drain_elapsed_deadline_exceeded",
                            key,
                            now_mono_ns,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn fail_epoch(&self, reason: Invalidation, trigger: &'static str) -> PublicationError {
        let rev = self.epoch.invalidate_with_cause(reason, trigger);
        PublicationError::Revoked {
            reason,
            revocation_epoch: rev,
        }
    }

    #[cold]
    #[inline(never)]
    fn fail_epoch_with_bank_context(
        &self,
        reason: Invalidation,
        trigger: &'static str,
        key: BankKey,
        now_mono_ns: u64,
    ) -> PublicationError {
        let ctx = self.build_bank_failure_context(key, now_mono_ns);
        let rev = self
            .epoch
            .invalidate_with_bank_context(reason, trigger, ctx);
        PublicationError::Revoked {
            reason,
            revocation_epoch: rev,
        }
    }

    #[cold]
    #[inline(never)]
    fn build_bank_failure_context(
        &self,
        key: BankKey,
        now_mono_ns: u64,
    ) -> Option<BankFailureContext> {
        const ALL_FOUR_SYSVARS: u8 = 0x0f;
        let acc = self.pending.get(&key)?;
        let gate = self.intake.get_gate(key.0, key.1);
        let gate_first = gate.as_ref().map_or(0, |g| g.first_observed_mono_ns());
        let earliest_obs = match (acc.first_observed_mono_ns, gate_first) {
            (0, g) => g,
            (a, 0) => a,
            (a, g) => a.min(g),
        };
        let pending_age_ms = if earliest_obs > 0 {
            now_mono_ns.saturating_sub(earliest_obs) / 1_000_000
        } else {
            0
        };

        let gate_present = gate.is_some();
        let gate_closed = gate.as_ref().is_some_and(|g| g.is_closed());
        let gate_drained = gate.as_ref().is_some_and(|g| g.is_drained());
        let active_guards = gate.as_ref().map_or(0, |g| g.active_guards());
        let admitted_accounts = gate.as_ref().map_or(0, |g| g.admitted_total());
        let retained_accounts = acc.account_events.len() as u64;
        let ls_sysvar_mask = gate.as_ref().map_or(0, |g| g.sysvar_mask());
        let receipt_sysvar_mask = acc.receipt.map(|r| r.sysvar_mask);
        let footer_required = gate.as_ref().is_some_and(|g| g.footer_required())
            || acc.receipt.is_some_and(|r| r.footer_required);
        let footer_seen = acc.footer.is_some();
        let receipt_footer_present = acc.receipt.map(|r| r.footer_present);

        let accounts_counts_ok = gate.as_ref().is_some_and(|g| {
            if admitted_accounts != retained_accounts {
                return false;
            }
            let mut per_key_sum: u64 = 0;
            for i in 0..self.epoch.manifest.len() {
                let ret = acc.per_key_retained[i];
                if g.per_key_admitted(i) != ret {
                    return false;
                }
                let Some(next) = per_key_sum.checked_add(ret) else {
                    return false;
                };
                per_key_sum = next;
            }
            per_key_sum == retained_accounts
                && acc
                    .signed_callbacks
                    .checked_add(acc.null_callbacks)
                    .is_some_and(|s| s == retained_accounts)
        });

        let observed_tx = acc.transactions.len() as u64;
        let expected_tx = acc.blockmeta.map(|(m, _)| m.executed_transaction_count);
        let observed_entries = acc.entries.len() as u64;
        let expected_entries = acc.blockmeta.map(|(m, _)| m.entries_count);
        let tx_counts_ok = expected_tx
            .is_some_and(|exp| observed_tx == exp && acc.receipt.is_none_or(|r| r.tx_count == exp));
        let entry_counts_ok = expected_entries.is_some_and(|exp| {
            observed_entries == exp && acc.receipt.is_none_or(|r| r.entry_count == exp)
        });
        let sysvars_ok = ls_sysvar_mask == ALL_FOUR_SYSVARS
            && receipt_sysvar_mask.is_none_or(|m| m == ALL_FOUR_SYSVARS);
        let footer_ok = if footer_required {
            footer_seen && receipt_footer_present.unwrap_or(true)
        } else {
            !footer_seen && !receipt_footer_present.unwrap_or(false)
        };
        let counts_ok =
            accounts_counts_ok && tx_counts_ok && entry_counts_ok && sysvars_ok && footer_ok;

        let parent_completed = if let Some((meta, _)) = acc.blockmeta {
            let mut matches = 0usize;
            for (&(s, _), d) in &self.completed {
                if s == meta.parent_slot && d.bank.last_blockhash == meta.parent_last_blockhash {
                    matches += 1;
                    if matches > 1 {
                        break;
                    }
                }
            }
            match matches {
                1 => ParentCompletionState::Completed,
                0 if meta.parent_slot <= self.epoch.activation_slot_exclusive => {
                    ParentCompletionState::BeforeOrAtActivation
                }
                0 => ParentCompletionState::Missing,
                _ => ParentCompletionState::Ambiguous,
            }
        } else {
            ParentCompletionState::NotEvaluated
        };

        Some(BankFailureContext {
            slot: key.0,
            bank_id: key.1,
            parent_slot: acc.declared_parent_slot(),
            parent_last_blockhash: acc.blockmeta.map(|(m, _)| m.parent_last_blockhash),
            pending_age_ms,
            created_seen: acc.created_bank.is_some(),
            processed_seen: acc.processed.is_some(),
            blockmeta_seen: acc.blockmeta.is_some(),
            receipt_seen: acc.receipt.is_some(),
            gate_present,
            gate_closed,
            gate_drained,
            active_guards,
            counts_ok,
            admitted_accounts,
            retained_accounts,
            observed_tx,
            expected_tx,
            observed_entries,
            expected_entries,
            ls_sysvar_mask,
            receipt_sysvar_mask,
            footer_required,
            footer_seen,
            receipt_footer_present,
            parent_completed,
            head: self.published_head,
            pending_count: self.pending.len(),
        })
    }

    fn check_data_not_late_or_retired(&mut self, key: BankKey) -> Result<bool, PublicationError> {
        if key.0 < self.gc_floor_slot {
            return Err(self.fail_epoch(Invalidation::LateData, "bank_slot_below_gc_floor"));
        }
        if self.sealed_banks.contains(&key) {
            return Err(self.fail_epoch(Invalidation::LateData, "bank_already_sealed"));
        }
        if self.retired.contains_key(&key) || self.dead_slots.contains(&key.0) {
            return Ok(false);
        }
        // Check known authoritative winner on admission of late data (P1-04).
        if let Some(&winner_bid) = self.authoritative_by_slot.get(&key.0) {
            if winner_bid != key.1 {
                self.retire_proven_closure(
                    &[key],
                    RetiredReason::Abandoned,
                    (
                        Invalidation::ForkSuperseded,
                        "abandoned_bank_in_published_or_baseline_chain",
                    ),
                )?;
                return Ok(false);
            }
        }
        if is_abandoned(&self.roots, key)
            || is_abandoned_by_confirmed(&self.confirmed, key)
            || self.is_excluded_by_authoritative_sibling(key)
        {
            self.retire_proven_closure(
                &[key],
                RetiredReason::Abandoned,
                (
                    Invalidation::ForkSuperseded,
                    "abandoned_bank_in_published_or_baseline_chain",
                ),
            )?;
            return Ok(false);
        }
        Ok(true)
    }

    fn get_or_create_pending(
        &mut self,
        key: BankKey,
        observed_mono_ns: u64,
    ) -> Result<&mut BankAccumulator, PublicationError> {
        use std::collections::btree_map::Entry;
        match self.pending.entry(key) {
            Entry::Occupied(occ) => {
                let acc = occ.into_mut();
                acc.record_observed_mono_ns(observed_mono_ns);
                Ok(acc)
            }
            Entry::Vacant(vac) => {
                let pending_ticket = match self.epoch.budgets.pending_banks.reserve(1) {
                    Ok(t) => t,
                    Err(_) => {
                        let rev = self.epoch.invalidate_with_cause(
                            Invalidation::ResourceLimit,
                            "pending_banks_budget_exhausted",
                        );
                        return Err(PublicationError::Revoked {
                            reason: Invalidation::ResourceLimit,
                            revocation_epoch: rev,
                        });
                    }
                };
                let init_bytes = FIXED_ENTRY_OVERHEAD_BYTES
                    .saturating_add((self.epoch.manifest.len() as u64).saturating_mul(16));
                let delta_ticket = match self.epoch.budgets.retained_delta_bytes.reserve(init_bytes)
                {
                    Ok(t) => t,
                    Err(_) => {
                        let rev = self.epoch.invalidate_with_cause(
                            Invalidation::ResourceLimit,
                            "pending_bank_init_delta_budget_exhausted",
                        );
                        return Err(PublicationError::Revoked {
                            reason: Invalidation::ResourceLimit,
                            revocation_epoch: rev,
                        });
                    }
                };
                if init_bytes > self.epoch.budgets.per_bank_delta_cap {
                    let rev = self.epoch.invalidate_with_cause(
                        Invalidation::ResourceLimit,
                        "pending_bank_init_exceeds_per_bank_cap",
                    );
                    return Err(PublicationError::Revoked {
                        reason: Invalidation::ResourceLimit,
                        revocation_epoch: rev,
                    });
                }
                let gate_first = self
                    .intake
                    .get_gate(key.0, key.1)
                    .map_or(0, |g| g.first_observed_mono_ns());
                let first_obs = match (observed_mono_ns, gate_first) {
                    (0, g) => g,
                    (o, 0) => o,
                    (o, g) => o.min(g),
                };
                let acc = BankAccumulator::new(
                    self.epoch.manifest.len(),
                    first_obs,
                    delta_ticket,
                    pending_ticket,
                );
                Ok(vac.insert(acc))
            }
        }
    }

    fn on_account(
        &mut self,
        account: OwnedAccount,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        let bank_key = (account.slot, account.bank_id);
        if !self.check_data_not_late_or_retired(bank_key)? {
            return Ok(Vec::new());
        }
        let Some(key_idx) = self.epoch.lookup_key(&account.key) else {
            return Ok(Vec::new());
        };

        let owned_rec = build_committed_account_record(account)?;
        let account_key = owned_rec.owned.record.key;
        let account_wv = owned_rec.owned.record.write_version;
        let account_seq = owned_rec.owned.record.covered_observed_seq;
        let account_mono = owned_rec.callback_mono_ns;
        let has_sig = owned_rec.has_signature;
        let new_identity_charge = vec_capacity_charge(
            owned_rec.owned.data.capacity(),
            (std::mem::size_of::<OwnedAccountRecord>() as u64)
                .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES.saturating_mul(3)),
        )?;

        let per_bank_cap = self.epoch.budgets.per_bank_delta_cap;
        let max_bank_callbacks = self.epoch.limits.bank_account_callbacks;
        let result = {
            let acc = self.get_or_create_pending(bank_key, account_mono)?;
            if acc.account_events.contains_key(&account_seq) {
                Err((
                    Invalidation::SourceConflict,
                    "duplicate_account_ingress_seq",
                ))
            } else {
                let id_key = (account_key, account_wv);
                let mut is_duplicate = false;
                let shared_rec = if let Some(prev) = acc.identities.get(&id_key).map(Arc::clone) {
                    if !accounts_identically_equal(&prev, &owned_rec.owned) {
                        return Err(self.fail_epoch(
                            Invalidation::SourceConflict,
                            "conflicting_account_write_version_payload",
                        ));
                    }
                    is_duplicate = true;
                    // Duplicate callback shares the existing Arc payload; charge only the event node.
                    if acc
                        .charge_delta(FIXED_ENTRY_OVERHEAD_BYTES, per_bank_cap)
                        .is_err()
                    {
                        return Err(self.fail_epoch(
                            Invalidation::ResourceLimit,
                            "duplicate_account_delta_budget_exhausted",
                        ));
                    }
                    prev
                } else {
                    // New unique (key, write_version): charge full allocated capacity + all 3 index
                    // entries once, then share one Arc across identities, selected_by_key, and
                    // account_events (P1-07).
                    if acc.charge_delta(new_identity_charge, per_bank_cap).is_err() {
                        return Err(self.fail_epoch(
                            Invalidation::ResourceLimit,
                            "new_account_delta_budget_exhausted",
                        ));
                    }
                    let shared = Arc::new(owned_rec.owned);
                    acc.identities.insert(id_key, Arc::clone(&shared));
                    shared
                };

                if is_duplicate {
                    acc.duplicate_account_callbacks =
                        acc.duplicate_account_callbacks.saturating_add(1);
                }
                if has_sig {
                    acc.signed_callbacks = acc.signed_callbacks.saturating_add(1);
                } else {
                    acc.null_callbacks = acc.null_callbacks.saturating_add(1);
                }
                acc.per_key_retained[key_idx] = acc.per_key_retained[key_idx].saturating_add(1);
                acc.per_key_last_seq[key_idx] = acc.per_key_last_seq[key_idx].max(account_seq);
                if acc.first_account_seq == 0 || account_seq < acc.first_account_seq {
                    acc.first_account_seq = account_seq;
                    acc.first_account_mono_ns = account_mono;
                }
                if account_seq >= acc.last_account_seq {
                    acc.last_account_seq = account_seq;
                    acc.last_account_mono_ns = account_mono;
                }

                // Select final version for this bank strictly by max write_version within bank.
                match acc.selected_by_key.get(&key_idx) {
                    Some((cur_wv, _)) if *cur_wv > account_wv => {}
                    _ => {
                        acc.selected_by_key
                            .insert(key_idx, (account_wv, Arc::clone(&shared_rec)));
                    }
                }

                acc.account_events.insert(
                    account_seq,
                    RetainedAccountEvent {
                        ingress_seq: account_seq,
                        callback_mono_ns: account_mono,
                        owned: shared_rec,
                    },
                );
                if (acc.account_events.len() as u64) > max_bank_callbacks {
                    Err((
                        Invalidation::ResourceLimit,
                        "bank_account_callbacks_limit_exceeded",
                    ))
                } else {
                    Ok(())
                }
            }
        };
        if let Err((reason, trigger)) = result {
            return Err(self.fail_epoch(reason, trigger));
        }
        self.try_complete_bank_or_empty(bank_key, now_mono_ns.max(account_mono))
    }

    fn is_authoritative_bank(&self, key: BankKey) -> bool {
        self.authoritative_by_slot.get(&key.0) == Some(&key.1)
            || self.roots.get(&key.0).is_some_and(|r| r.bank_id == key.1)
            || self
                .confirmed
                .get(&key.0)
                .is_some_and(|c| c.bank_id == key.1)
    }

    fn check_declared_parent_against_authoritative(
        &self,
        key: BankKey,
        declared_parent: u64,
    ) -> Result<(), PublicationError> {
        if let Some(root) = self.roots.get(&key.0) {
            if root.bank_id == key.1
                && (root.parent_slot.is_some_and(|p| p != declared_parent)
                    || root
                        .validated_parent
                        .is_some_and(|(vp_slot, _)| vp_slot != declared_parent))
            {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "rooted_parent_slot_mismatch_with_callback",
                ));
            }
        }
        if let Some(conf) = self.confirmed.get(&key.0) {
            if conf.bank_id == key.1
                && (conf.parent_slot.is_some_and(|p| p != declared_parent)
                    || conf
                        .validated_parent
                        .is_some_and(|(vp_slot, _)| vp_slot != declared_parent))
            {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "confirmed_bank_parent_slot_conflict",
                ));
            }
        }
        Ok(())
    }

    fn on_created_bank(
        &mut self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        ingress_seq: u64,
        callback_mono_ns: u64,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        let bank_key = (slot, bank_id);
        if !self.check_data_not_late_or_retired(bank_key)? {
            return Ok(Vec::new());
        }
        if let Some(p) = parent_slot {
            self.check_declared_parent_against_authoritative(bank_key, p)?;
        }
        let conflict = {
            let acc = self.get_or_create_pending(bank_key, callback_mono_ns)?;
            if let Some((existing_parent, _, _)) = acc.created_bank {
                existing_parent != parent_slot
            } else {
                acc.created_bank = Some((parent_slot, ingress_seq, callback_mono_ns));
                false
            }
        };
        if conflict {
            return Err(
                self.fail_epoch(Invalidation::SourceConflict, "created_bank_parent_conflict")
            );
        }
        if self.confirmed.contains_key(&slot) || self.roots.contains_key(&slot) {
            self.revalidate_confirmed_edges()?;
        }
        self.try_complete_bank_or_empty(bank_key, now_mono_ns.max(callback_mono_ns))
    }

    fn on_processed(
        &mut self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        ingress_seq: u64,
        callback_mono_ns: u64,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        let bank_key = (slot, bank_id);
        if self.sealed_banks.contains(&bank_key) {
            // Own Processed already arrived before seal; duplicate/contradicting Processed is conflict.
            if let Some(done) = self.completed.get(&bank_key) {
                if parent_slot.is_some_and(|p| p != done.bank.parent_slot) {
                    return Err(self.fail_epoch(
                        Invalidation::SourceConflict,
                        "sealed_bank_processed_parent_conflict",
                    ));
                }
            }
            return Ok(Vec::new());
        }
        if !self.check_data_not_late_or_retired(bank_key)? {
            return Ok(Vec::new());
        }
        if let Some(p) = parent_slot {
            self.check_declared_parent_against_authoritative(bank_key, p)?;
        }
        let conflict = {
            let acc = self.get_or_create_pending(bank_key, callback_mono_ns)?;
            if let Some((existing_parent, _, _)) = acc.processed {
                existing_parent != parent_slot
            } else {
                acc.processed = Some((parent_slot, ingress_seq, callback_mono_ns));
                false
            }
        };
        if conflict {
            return Err(self.fail_epoch(
                Invalidation::SourceConflict,
                "processed_bank_parent_conflict",
            ));
        }
        if self.confirmed.contains_key(&slot) || self.roots.contains_key(&slot) {
            self.revalidate_confirmed_edges()?;
        }
        self.try_complete_bank_or_empty(bank_key, now_mono_ns.max(callback_mono_ns))
    }

    fn on_block_meta(
        &mut self,
        meta: BankMeta,
        account_fence_seq: u64,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        let bank_key = (meta.slot, meta.bank_id);
        if !self.check_data_not_late_or_retired(bank_key)? {
            return Ok(Vec::new());
        }
        // P1-04: immediately revoke if a competing bank arrives for any published/normalized slot
        // before any Confirmed disambiguation, or with a conflicting hash at the same slot.
        if let Some(&(pub_bid, pub_hash)) = self.published_by_slot.get(&meta.slot) {
            if pub_bid == meta.bank_id {
                if pub_hash != meta.last_blockhash {
                    return Err(self.fail_epoch(
                        Invalidation::SourceConflict,
                        "published_bank_blockhash_conflict",
                    ));
                }
            } else {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "competing_bank_blockmeta_at_published_slot",
                ));
            }
        }
        if self
            .baseline_anchors
            .iter()
            .chain(self.normalization_chain.iter())
            .any(|&(s, b)| s == meta.slot && b != meta.bank_id)
        {
            return Err(self.fail_epoch(
                Invalidation::ForkUnproven,
                "competing_bank_blockmeta_at_normalization_slot",
            ));
        }
        // P1-01: cross-check BlockMeta against any already-recorded RootRecord (including
        // parent facts preserved when Confirmed was promoted to Rooted).
        if let Some(root) = self.roots.get(&meta.slot) {
            if root.bank_id != meta.bank_id {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "blockmeta_bank_id_conflicts_with_rooted_record",
                ));
            }
            if root.parent_slot.is_some_and(|p| p != meta.parent_slot)
                || root
                    .validated_parent
                    .is_some_and(|(vp_slot, _)| vp_slot != meta.parent_slot)
            {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "rooted_parent_slot_mismatch_with_blockmeta",
                ));
            }
            if let Some((vp_slot, vp_bid)) = root.validated_parent {
                if self
                    .known_blockhash((vp_slot, vp_bid))
                    .is_some_and(|h| h != meta.parent_last_blockhash)
                {
                    return Err(self.fail_epoch(
                        Invalidation::ForkUnproven,
                        "rooted_parent_hash_mismatch_with_blockmeta",
                    ));
                }
            }
        }
        let err = {
            let acc = self.get_or_create_pending(bank_key, meta.callback_mono_ns)?;
            if acc.blockmeta.is_some() {
                Some((Invalidation::LateData, "duplicate_blockmeta_for_bank"))
            } else {
                acc.blockmeta = Some((meta, account_fence_seq));
                // Immediately check whether already-received transactions/entries exceed expected.
                if (acc.transactions.len() as u64) > meta.executed_transaction_count
                    || (acc.entries.len() as u64) > meta.entries_count
                {
                    Some((
                        Invalidation::SourceConflict,
                        "blockmeta_observed_tx_or_entry_exceeds_expected",
                    ))
                } else {
                    None
                }
            }
        };
        if let Some((reason, trigger)) = err {
            return Err(self.fail_epoch(reason, trigger));
        }
        if !self.confirmed.is_empty() || !self.roots.is_empty() {
            self.revalidate_confirmed_edges()?;
        }
        self.try_complete_bank_or_empty(bank_key, now_mono_ns.max(meta.callback_mono_ns))
    }

    fn on_block_footer(
        &mut self,
        slot: u64,
        bank_id: u64,
        footer_digest: [u8; 32],
        ingress_seq: u64,
        callback_mono_ns: u64,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        let bank_key = (slot, bank_id);
        if !self.check_data_not_late_or_retired(bank_key)? {
            return Ok(Vec::new());
        }
        let conflict = {
            let acc = self.get_or_create_pending(bank_key, callback_mono_ns)?;
            if acc.footer.is_some() {
                true
            } else {
                acc.footer = Some((footer_digest, ingress_seq, callback_mono_ns));
                false
            }
        };
        if conflict {
            return Err(self.fail_epoch(
                Invalidation::SourceConflict,
                "duplicate_block_footer_for_bank",
            ));
        }
        self.try_complete_bank_or_empty(bank_key, now_mono_ns.max(callback_mono_ns))
    }

    #[allow(clippy::too_many_arguments)]
    fn on_transaction(
        &mut self,
        slot: u64,
        bank_id: u64,
        index: u64,
        signature: [u8; 64],
        is_vote: bool,
        failed: bool,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        let bank_key = (slot, bank_id);
        if !self.check_data_not_late_or_retired(bank_key)? {
            return Ok(Vec::new());
        }
        let max_txs = self.epoch.limits.bank_transactions;
        let per_bank_cap = self.epoch.budgets.per_bank_delta_cap;
        let err = {
            let acc = self.get_or_create_pending(bank_key, now_mono_ns)?;
            if acc
                .charge_delta(FIXED_ENTRY_OVERHEAD_BYTES, per_bank_cap)
                .is_err()
            {
                Some((
                    Invalidation::ResourceLimit,
                    "transaction_delta_budget_exhausted",
                ))
            } else if acc.transactions.contains_key(&index) || !acc.tx_signatures.insert(signature)
            {
                Some((
                    Invalidation::SourceConflict,
                    "duplicate_transaction_index_or_signature",
                ))
            } else {
                acc.transactions.insert(
                    index,
                    TxRecord {
                        signature,
                        is_vote,
                        failed,
                    },
                );
                let count = acc.transactions.len() as u64;
                if count > max_txs {
                    Some((
                        Invalidation::ResourceLimit,
                        "bank_transactions_limit_exceeded",
                    ))
                } else if acc.blockmeta.is_some_and(|(m, _)| {
                    count > m.executed_transaction_count || index >= m.executed_transaction_count
                }) {
                    Some((
                        Invalidation::SourceConflict,
                        "transaction_exceeds_blockmeta_count",
                    ))
                } else {
                    None
                }
            }
        };
        if let Some((reason, trigger)) = err {
            return Err(self.fail_epoch(reason, trigger));
        }
        self.try_complete_bank_or_empty(bank_key, now_mono_ns)
    }

    #[allow(clippy::too_many_arguments)]
    fn on_entry(
        &mut self,
        slot: u64,
        bank_id: u64,
        index: u64,
        starting_transaction_index: u64,
        executed_transaction_count: u64,
        num_hashes: u64,
        hash: [u8; 32],
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        let bank_key = (slot, bank_id);
        if !self.check_data_not_late_or_retired(bank_key)? {
            return Ok(Vec::new());
        }
        let max_entries = self.epoch.limits.bank_entries;
        let per_bank_cap = self.epoch.budgets.per_bank_delta_cap;
        let err = {
            let acc = self.get_or_create_pending(bank_key, now_mono_ns)?;
            if acc
                .charge_delta(FIXED_ENTRY_OVERHEAD_BYTES, per_bank_cap)
                .is_err()
            {
                Some((Invalidation::ResourceLimit, "entry_delta_budget_exhausted"))
            } else if acc
                .entries
                .insert(
                    index,
                    EntryRecord {
                        starting_transaction_index,
                        executed_transaction_count,
                        num_hashes,
                        hash,
                    },
                )
                .is_some()
            {
                Some((Invalidation::SourceConflict, "duplicate_entry_index"))
            } else {
                let count = acc.entries.len() as u64;
                if count > max_entries {
                    Some((Invalidation::ResourceLimit, "bank_entries_limit_exceeded"))
                } else if acc
                    .blockmeta
                    .is_some_and(|(m, _)| count > m.entries_count || index >= m.entries_count)
                {
                    Some((
                        Invalidation::SourceConflict,
                        "entry_exceeds_blockmeta_count",
                    ))
                } else {
                    None
                }
            }
        };
        if let Some((reason, trigger)) = err {
            return Err(self.fail_epoch(reason, trigger));
        }
        self.try_complete_bank_or_empty(bank_key, now_mono_ns)
    }

    fn on_reconstruction_receipt(
        &mut self,
        receipt: ReconstructionReceipt,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        let bank_key = (receipt.slot, receipt.bank_id);
        if self.sealed_banks.contains(&bank_key) {
            return Err(self.fail_epoch(
                Invalidation::LateData,
                "reconstruction_receipt_after_bank_sealed",
            ));
        }
        if !self.check_data_not_late_or_retired(bank_key)? {
            return Ok(Vec::new());
        }
        self.check_declared_parent_against_authoritative(bank_key, receipt.parent_slot)?;
        let err = {
            let acc = self.get_or_create_pending(bank_key, now_mono_ns)?;
            if acc.receipt.is_some() {
                Some((
                    Invalidation::SourceConflict,
                    "duplicate_reconstruction_receipt",
                ))
            } else {
                acc.receipt = Some(receipt);
                None
            }
        };
        if let Some((reason, trigger)) = err {
            return Err(self.fail_epoch(reason, trigger));
        }
        if self.confirmed.contains_key(&bank_key.0) || self.roots.contains_key(&bank_key.0) {
            self.revalidate_confirmed_edges()?;
        }
        self.try_complete_bank_or_empty(bank_key, now_mono_ns)
    }

    fn on_confirmed(
        &mut self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        _ingress_seq: u64,
    ) -> Result<(), PublicationError> {
        if let Some(&existing) = self.authoritative_by_slot.get(&slot) {
            if existing != bank_id {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "conflicting_confirmed_authoritative_bank",
                ));
            }
        }

        if parent_slot.is_some_and(|p| p >= slot) {
            return Err(self.fail_epoch(
                Invalidation::SourceConflict,
                "confirmed_parent_slot_not_less_than_slot",
            ));
        }

        // Cross-check against any existing RootRecord / ConfirmedRecord at this slot before
        // checking protected chain or allocating budget (preserves ForkUnproven/ForkSuperseded
        // priority over ResourceLimit).
        let already_rooted = if let Some(existing_root) = self.roots.get(&slot) {
            if existing_root.bank_id != bank_id
                || (existing_root.parent_slot.is_some()
                    && parent_slot.is_some()
                    && existing_root.parent_slot != parent_slot)
                || existing_root
                    .validated_parent
                    .is_some_and(|(vp, _)| parent_slot.is_some_and(|p| p != vp))
            {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "conflicting_confirmed_authoritative_bank",
                ));
            }
            true
        } else {
            false
        };
        if let Some(existing_conf) = self.confirmed.get(&slot) {
            if existing_conf.bank_id != bank_id {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "conflicting_confirmed_authoritative_bank",
                ));
            }
            if existing_conf.parent_slot.is_some()
                && parent_slot.is_some()
                && existing_conf.parent_slot != parent_slot
            {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "conflicting_confirmed_parent_slot",
                ));
            }
            if existing_conf
                .validated_parent
                .is_some_and(|(vp, _)| parent_slot.is_some_and(|p| p != vp))
            {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "conflicting_confirmed_parent_slot",
                ));
            }
        }

        // If any protected bank (published, baseline, or normalization ancestor closure) is
        // superseded at `slot` or strictly skipped by `(parent_slot, slot)`, revoke immediately.
        let protected = self.collect_published_and_baseline_ancestors();
        let supersedes_protected = protected.iter().any(|&(s, b)| {
            (s == slot && b != bank_id) || parent_slot.is_some_and(|p| p < s && s < slot)
        });
        if supersedes_protected {
            return Err(self.fail_epoch(
                Invalidation::ForkSuperseded,
                "confirmed_bank_superseded_published_or_baseline_chain",
            ));
        }

        self.authoritative_by_slot.entry(slot).or_insert(bank_id);

        if !already_rooted {
            if let Some(existing_conf) = self.confirmed.get_mut(&slot) {
                if existing_conf.parent_slot.is_none() && parent_slot.is_some() {
                    existing_conf.parent_slot = parent_slot;
                }
            } else {
                let entry_ticket = match self.epoch.budgets.root_retired_entries.reserve(1) {
                    Ok(t) => t,
                    Err(_) => {
                        return Err(self.fail_epoch(
                            Invalidation::ResourceLimit,
                            "root_retired_entries_budget_exhausted_on_confirmed",
                        ));
                    }
                };
                self.confirmed.insert(
                    slot,
                    ConfirmedRecord {
                        slot,
                        bank_id,
                        parent_slot,
                        validated_parent: None,
                        _entry_ticket: entry_ticket,
                    },
                );
            }
        }

        // Retire unpublished sibling losers at `slot` together with their exact descendants.
        let losers: Vec<BankKey> = self
            .pending
            .keys()
            .chain(self.completed.keys())
            .copied()
            .filter(|&(s, b)| s == slot && b != bank_id)
            .collect();
        self.retire_proven_closure(
            &losers,
            RetiredReason::Abandoned,
            (
                Invalidation::ForkSuperseded,
                "confirmed_bank_superseded_published_or_baseline_chain",
            ),
        )?;

        // Validate Confirmed and Rooted parent edges against BlockMeta/hash and known exact parent
        // identity, recording `authoritative_child_by_parent` and retiring proven losers (N0-02).
        if !self.confirmed.is_empty() || !self.roots.is_empty() {
            self.revalidate_confirmed_edges()?;
        }
        Ok(())
    }

    fn resolved_parent_of(&self, key: BankKey) -> Option<BankKey> {
        if let Some(delta) = self.completed.get(&key) {
            if (delta.bank.flags & BANK_FLAG_PARENT_ID_PRESENT) != 0 {
                return Some((delta.bank.parent_slot, delta.bank.parent_bank_id));
            }
        }
        self.lineage_parents.get(&key).copied()
    }

    /// Returns `true` when `key` (pending or completed) is provably excluded because its parent
    /// already has a different validated authoritative (`Confirmed` or `Rooted`) child (N0-02).
    ///
    /// Applies regardless of whether `key.0 < winner.0` or `key.0 > winner.0`.
    /// Never returns `true` for an authoritative bank itself (conflicting authoritative siblings
    /// revoke with `ForkUnproven` in `record_authoritative_parent_edge` rather than retiring).
    fn is_excluded_by_authoritative_sibling(&self, key: BankKey) -> bool {
        if self.authoritative_child_by_parent.is_empty() {
            return false;
        }
        if let Some(parent) = self.resolved_parent_of(key) {
            if self
                .authoritative_child_by_parent
                .get(&parent)
                .is_some_and(|&winner| winner != key)
            {
                return !self.is_authoritative_bank(key);
            }
        }
        if let Some(acc) = self.pending.get(&key) {
            if self.is_authoritative_bank(key) {
                return false;
            }
            let Ok(Some(parent_slot)) = acc.consistent_declared_parent_slot() else {
                return false;
            };
            // A validated `parent_key -> winner` edge proves `parent_key` is the canonical bank at
            // `parent_slot` and `winner` is its unique canonical child; any other non-authoritative
            // bank declaring `parent_slot` (even before its BlockMeta arrives) is on a losing fork.
            if self
                .authoritative_child_by_parent
                .iter()
                .any(|(&(ps, _), &winner)| ps == parent_slot && winner != key)
            {
                return true;
            }
        }
        false
    }

    /// Records a validated `parent_key -> child_key` authoritative edge and enforces fork rules
    /// (N0-02):
    /// - a second different authoritative child for the same parent revokes with `ForkUnproven`;
    /// - an already-published or protected sibling child for the same parent revokes with
    ///   `ForkSuperseded`.
    fn record_authoritative_parent_edge(
        &mut self,
        parent_key: BankKey,
        child_key: BankKey,
    ) -> Result<(), PublicationError> {
        if let Some(&existing_child) = self.authoritative_child_by_parent.get(&parent_key) {
            if existing_child != child_key {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "conflicting_authoritative_child_for_parent",
                ));
            }
        }
        if let Some(&pub_child) = self.published_children_by_parent.get(&parent_key) {
            if pub_child != child_key {
                return Err(self.fail_epoch(
                    Invalidation::ForkSuperseded,
                    "authoritative_child_superseded_published_sibling",
                ));
            }
        }
        let protected = self.collect_published_and_baseline_ancestors();
        if protected.iter().any(|&bk| {
            bk != child_key
                && self
                    .resolved_parent_of(bk)
                    .is_some_and(|p| p == parent_key)
        }) {
            return Err(self.fail_epoch(
                Invalidation::ForkSuperseded,
                "authoritative_child_superseded_published_or_baseline_sibling",
            ));
        }
        self.authoritative_child_by_parent
            .insert(parent_key, child_key);
        Ok(())
    }

    /// Validates recorded `ConfirmedRecord` and `RootRecord` parent edges against each
    /// authoritative bank's `BlockMeta`/hash and unique known exact parent identity (D3 / P0-02 /
    /// N0-02).
    ///
    /// - When `Confirmed` carries `parent_slot = None` (real Agave 4.5.2 callback shape), derives
    ///   `confirmed_parent_slot` from the exact `(slot, bank_id)`'s verified `BlockMeta` (cross-checked
    ///   against `CreatedBank`, `Processed`, and `Receipt` where present) and resolves the unique
    ///   parent bank matching `parent_last_blockhash`.
    /// - Insufficient evidence (missing `BlockMeta`, or parent not yet completed/published) keeps
    ///   pending banks untouched and retries on subsequent arrivals.
    /// - Contradiction (parent_slot mismatch, parent hash conflict against published/authoritative
    ///   bank, multiple banks at `parent_slot` sharing `parent_last_blockhash`, or two distinct
    ///   authoritative children for the same parent) revokes.
    /// - Validated parent edges populate `authoritative_child_by_parent`, retiring both skipped-range
    ///   losers `(parent_slot, slot)` AND all other siblings of the same parent (including higher-slot
    ///   siblings) together with their exact descendant closure under D2's atomic closure rules.
    fn revalidate_confirmed_edges(&mut self) -> Result<(), PublicationError> {
        struct EdgeCandidate {
            is_root: bool,
            slot: u64,
            bank_id: u64,
            parent_slot_opt: Option<u64>,
            prev_validated: Option<BankKey>,
        }
        let mut entries: Vec<EdgeCandidate> =
            Vec::with_capacity(self.confirmed.len().saturating_add(self.roots.len()));
        for rec in self.confirmed.values() {
            entries.push(EdgeCandidate {
                is_root: false,
                slot: rec.slot,
                bank_id: rec.bank_id,
                parent_slot_opt: rec.parent_slot,
                prev_validated: rec.validated_parent,
            });
        }
        for rec in self.roots.values() {
            entries.push(EdgeCandidate {
                is_root: true,
                slot: rec.slot,
                bank_id: rec.bank_id,
                parent_slot_opt: rec.parent_slot,
                prev_validated: rec.validated_parent,
            });
        }

        for EdgeCandidate {
            is_root,
            slot,
            bank_id,
            parent_slot_opt,
            prev_validated,
        } in entries
        {
            if prev_validated.is_some_and(|(vp_slot, _)| vp_slot < self.gc_floor_slot) {
                // Already validated before `reclaim_behind_floor` evicted the parent bank.
                continue;
            }
            if parent_slot_opt.is_some_and(|p| p >= slot) {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "confirmed_parent_slot_not_less_than_slot",
                ));
            }

            // 1. Cross-check against the authoritative bank's own callbacks / BlockMeta / CompletedDelta.
            let (confirmed_parent_slot, meta_parent_hash, completed_parent_id) =
                if let Some(delta) = self.completed.get(&(slot, bank_id)) {
                    let derived_parent_slot = delta.bank.parent_slot;
                    if let Some(explicit_parent) = parent_slot_opt {
                        if derived_parent_slot != explicit_parent {
                            return Err(self.fail_epoch(
                                Invalidation::SourceConflict,
                                "confirmed_parent_slot_mismatch_with_blockmeta",
                            ));
                        }
                    }
                    if derived_parent_slot >= slot {
                        return Err(self.fail_epoch(
                            Invalidation::SourceConflict,
                            "confirmed_parent_slot_not_less_than_slot",
                        ));
                    }
                    let cid = ((delta.bank.flags & BANK_FLAG_PARENT_ID_PRESENT) != 0)
                        .then_some(delta.bank.parent_bank_id);
                    (derived_parent_slot, delta.bank.parent_last_blockhash, cid)
                } else if let Some(acc) = self.pending.get(&(slot, bank_id)) {
                    match acc.consistent_declared_parent_slot() {
                        Err(()) => {
                            return Err(self.fail_epoch(
                                Invalidation::SourceConflict,
                                "confirmed_bank_parent_slot_conflict",
                            ));
                        }
                        Ok(Some(decl_p)) => {
                            if let Some(explicit_parent) = parent_slot_opt {
                                if decl_p != explicit_parent {
                                    return Err(self.fail_epoch(
                                        Invalidation::SourceConflict,
                                        "confirmed_parent_slot_mismatch_with_blockmeta",
                                    ));
                                }
                            }
                        }
                        Ok(None) => {}
                    }
                    let Some((meta, _)) = acc.blockmeta else {
                        // Insufficient evidence: BlockMeta/hash not yet observed.
                        continue;
                    };
                    let derived_parent_slot = meta.parent_slot;
                    if derived_parent_slot >= slot {
                        return Err(self.fail_epoch(
                            Invalidation::SourceConflict,
                            "confirmed_parent_slot_not_less_than_slot",
                        ));
                    }
                    (derived_parent_slot, meta.parent_last_blockhash, None)
                } else {
                    // Insufficient evidence: Confirmed/Rooted arrived before bank metadata.
                    continue;
                };

            // 2. Resolve exact parent identity at `(confirmed_parent_slot, meta_parent_hash)`.
            let mut known_matches = BTreeSet::new();
            for (&(s, b), d) in &self.completed {
                if s == confirmed_parent_slot && d.bank.last_blockhash == meta_parent_hash {
                    known_matches.insert(b);
                }
            }
            if let Some(&(pub_bid, pub_hash)) = self.published_by_slot.get(&confirmed_parent_slot) {
                if pub_hash == meta_parent_hash {
                    known_matches.insert(pub_bid);
                }
            }
            let mut all_live_matches = known_matches.clone();
            for (&(s, b), acc) in &self.pending {
                if s == confirmed_parent_slot
                    && acc
                        .blockmeta
                        .is_some_and(|(m, _)| m.last_blockhash == meta_parent_hash)
                {
                    all_live_matches.insert(b);
                }
            }

            if all_live_matches.len() > 1 {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "confirmed_parent_ambiguous_same_hash",
                ));
            }

            let Some(&parent_bank_id) = known_matches.iter().next() else {
                // No completed/published parent matching hash yet: distinguish contradiction from
                // insufficient evidence.
                if let Some(&(_, pub_hash)) = self.published_by_slot.get(&confirmed_parent_slot) {
                    if pub_hash != meta_parent_hash {
                        return Err(self.fail_epoch(
                            Invalidation::ForkSuperseded,
                            "confirmed_parent_hash_conflicts_with_published_slot",
                        ));
                    }
                }
                if let Some(&auth_bid) = self.authoritative_by_slot.get(&confirmed_parent_slot) {
                    if self
                        .known_blockhash((confirmed_parent_slot, auth_bid))
                        .is_some_and(|ah| ah != meta_parent_hash)
                    {
                        return Err(self.fail_epoch(
                            Invalidation::ForkUnproven,
                            "confirmed_parent_hash_conflicts_with_authoritative_bank",
                        ));
                    }
                }
                continue;
            };

            if completed_parent_id.is_some_and(|cid| cid != parent_bank_id) {
                return Err(
                    self.fail_epoch(Invalidation::SourceConflict, "confirmed_parent_id_mismatch")
                );
            }
            if self
                .published_by_slot
                .get(&confirmed_parent_slot)
                .is_some_and(|&(pub_bid, _)| pub_bid != parent_bank_id)
            {
                return Err(self.fail_epoch(
                    Invalidation::ForkSuperseded,
                    "confirmed_parent_superseded_published_chain",
                ));
            }
            if self
                .authoritative_by_slot
                .get(&confirmed_parent_slot)
                .is_some_and(|&auth_bid| auth_bid != parent_bank_id)
            {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "confirmed_parent_conflicts_with_authoritative_bank",
                ));
            }
            if self
                .retired
                .contains_key(&(confirmed_parent_slot, parent_bank_id))
            {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "confirmed_parent_already_retired",
                ));
            }
            let validated_edge = (confirmed_parent_slot, parent_bank_id);
            if prev_validated.is_some_and(|prev| prev != validated_edge) {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "confirmed_parent_identity_changed",
                ));
            }

            if is_root {
                if let Some(rec) = self.roots.get_mut(&slot) {
                    rec.validated_parent = Some(validated_edge);
                    if rec.parent_slot.is_none() {
                        rec.parent_slot = Some(confirmed_parent_slot);
                    }
                }
            } else if let Some(rec) = self.confirmed.get_mut(&slot) {
                rec.validated_parent = Some(validated_edge);
            }

            // Record `parent -> authoritative_child` and check competing authoritative/published
            // siblings (N0-02).
            self.record_authoritative_parent_edge(validated_edge, (slot, bank_id))?;

            // 3. Verify no protected bank is abandoned by the validated Confirmed/Rooted edge.
            let protected = self.collect_published_and_baseline_ancestors();
            if protected.iter().any(|&bk| {
                is_abandoned(&self.roots, bk)
                    || is_abandoned_by_confirmed(&self.confirmed, bk)
                    || self.is_excluded_by_authoritative_sibling(bk)
            }) {
                return Err(self.fail_epoch(
                    Invalidation::ForkSuperseded,
                    "confirmed_bank_superseded_published_or_baseline_chain",
                ));
            }

            // 4. Retire all unpublished banks in the validated skip range, all competing siblings
            //    of the same parent (including higher-slot siblings), and their exact descendant
            //    closure under D2's atomic rules.
            let winner_hash = self.known_blockhash((slot, bank_id));
            let mut abandoned_seeds: Vec<BankKey> = self
                .pending
                .keys()
                .chain(self.completed.keys())
                .copied()
                .filter(|&bk| {
                    is_abandoned(&self.roots, bk)
                        || is_abandoned_by_confirmed(&self.confirmed, bk)
                        || self.is_excluded_by_authoritative_sibling(bk)
                })
                .collect();
            for (&pk, acc) in &self.pending {
                if self.is_authoritative_bank(pk) {
                    continue;
                }
                let Ok(Some(ps)) = acc.consistent_declared_parent_slot() else {
                    continue;
                };
                if self.is_slot_skipped(ps) {
                    abandoned_seeds.push(pk);
                } else if ps == slot {
                    if let (Some(wh), Some((meta, _))) = (winner_hash, acc.blockmeta) {
                        if meta.parent_last_blockhash != wh {
                            abandoned_seeds.push(pk);
                        }
                    }
                }
            }
            self.retire_proven_closure(
                &abandoned_seeds,
                RetiredReason::Abandoned,
                (
                    Invalidation::ForkSuperseded,
                    "confirmed_bank_superseded_published_or_baseline_chain",
                ),
            )?;
        }
        Ok(())
    }

    fn on_rooted(
        &mut self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        ingress_seq: u64,
    ) -> Result<(), PublicationError> {
        if let Some(&existing) = self.authoritative_by_slot.get(&slot) {
            if existing != bank_id {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "conflicting_rooted_authoritative_bank",
                ));
            }
        } else {
            self.authoritative_by_slot.insert(slot, bank_id);
        }
        if let Some(existing_conf) = self.confirmed.get(&slot) {
            if existing_conf.bank_id != bank_id
                || (existing_conf.parent_slot.is_some()
                    && parent_slot.is_some()
                    && existing_conf.parent_slot != parent_slot)
                || existing_conf
                    .validated_parent
                    .is_some_and(|(vp, _)| parent_slot.is_some_and(|p| p != vp))
            {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "conflicting_root_record_at_slot",
                ));
            }
        }
        let (effective_parent_slot, effective_validated_parent) =
            if let Some(existing) = self.roots.get_mut(&slot) {
                if existing.bank_id != bank_id
                    || (existing.parent_slot.is_some()
                        && parent_slot.is_some()
                        && existing.parent_slot != parent_slot)
                    || existing
                        .validated_parent
                        .is_some_and(|(vp, _)| parent_slot.is_some_and(|p| p != vp))
                {
                    return Err(self.fail_epoch(
                        Invalidation::ForkUnproven,
                        "conflicting_root_record_at_slot",
                    ));
                }
                if existing.parent_slot.is_none() && parent_slot.is_some() {
                    existing.parent_slot = parent_slot;
                }
                (existing.parent_slot, existing.validated_parent)
            } else {
                // Promote any existing ConfirmedRecord ticket AND its validated parent facts
                // directly into RootRecord so Confirmed -> Rooted never double-charges
                // `root_retired_entries` and never drops parent-edge facts (P1-01).
                let (entry_ticket, prev_parent_slot, prev_validated_parent) =
                    if let Some(prev_conf) = self.confirmed.remove(&slot) {
                        (
                            prev_conf._entry_ticket,
                            prev_conf.parent_slot,
                            prev_conf.validated_parent,
                        )
                    } else {
                        match self.epoch.budgets.root_retired_entries.reserve(1) {
                            Ok(t) => (t, None, None),
                            Err(_) => {
                                return Err(self.fail_epoch(
                                    Invalidation::ResourceLimit,
                                    "root_retired_entries_budget_exhausted_on_root",
                                ));
                            }
                        }
                    };
                let promoted_parent_slot = parent_slot
                    .or(prev_parent_slot)
                    .or_else(|| prev_validated_parent.map(|(p, _)| p));
                self.roots.insert(
                    slot,
                    RootRecord {
                        slot,
                        bank_id,
                        parent_slot: promoted_parent_slot,
                        validated_parent: prev_validated_parent,
                        rooted_ingress_seq: ingress_seq,
                        _entry_ticket: entry_ticket,
                    },
                );
                (promoted_parent_slot, prev_validated_parent)
            };

        // Cross-check the rooted bank's parent facts against any already-observed callbacks or
        // CompletedDelta for `(slot, bank_id)` (P1-01).
        if let Some(delta) = self.completed.get(&(slot, bank_id)) {
            if effective_parent_slot.is_some_and(|p| p != delta.bank.parent_slot) {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "rooted_parent_slot_mismatch_with_blockmeta",
                ));
            }
            if let Some((vp_slot, vp_bid)) = effective_validated_parent {
                if vp_slot != delta.bank.parent_slot
                    || ((delta.bank.flags & BANK_FLAG_PARENT_ID_PRESENT) != 0
                        && vp_bid != delta.bank.parent_bank_id)
                {
                    return Err(self.fail_epoch(
                        Invalidation::SourceConflict,
                        "rooted_parent_id_mismatch_with_blockmeta",
                    ));
                }
            }
        } else if let Some(acc) = self.pending.get(&(slot, bank_id)) {
            match acc.consistent_declared_parent_slot() {
                Err(()) => {
                    return Err(self.fail_epoch(
                        Invalidation::SourceConflict,
                        "rooted_bank_parent_slot_conflict",
                    ));
                }
                Ok(Some(decl_p)) if effective_parent_slot.is_some_and(|p| p != decl_p) => {
                    return Err(self.fail_epoch(
                        Invalidation::SourceConflict,
                        "rooted_parent_slot_mismatch_with_blockmeta",
                    ));
                }
                Ok(_) => {}
            }
        }

        if let Some(vp) = effective_validated_parent {
            self.record_authoritative_parent_edge(vp, (slot, bank_id))?;
        }

        // Check whether any protected bank (published, baseline, or normalization ancestor closure)
        // is on a losing fork for `(parent_slot, slot]` or superseded by an authoritative sibling.
        let protected = self.collect_published_and_baseline_ancestors();
        if protected.iter().any(|&bk| {
            is_abandoned(&self.roots, bk) || self.is_excluded_by_authoritative_sibling(bk)
        }) {
            return Err(self.fail_epoch(
                Invalidation::ForkSuperseded,
                "rooted_bank_abandoned_published_or_baseline_chain",
            ));
        }

        // Immediately retire provably abandoned unpublished pending/completed banks together with
        // their full proven descendant closure (D2 / §2.2.4 / §2.2.5 / N0-02).
        let winner_hash = self.known_blockhash((slot, bank_id));
        let mut abandoned_seeds: Vec<BankKey> = self
            .pending
            .keys()
            .chain(self.completed.keys())
            .copied()
            .filter(|&bk| {
                is_abandoned(&self.roots, bk) || self.is_excluded_by_authoritative_sibling(bk)
            })
            .collect();
        for (&pk, acc) in &self.pending {
            if self.is_authoritative_bank(pk) {
                continue;
            }
            let Ok(Some(ps)) = acc.consistent_declared_parent_slot() else {
                continue;
            };
            if self.is_slot_skipped(ps) {
                abandoned_seeds.push(pk);
            } else if ps == slot {
                if let (Some(wh), Some((meta, _))) = (winner_hash, acc.blockmeta) {
                    if meta.parent_last_blockhash != wh {
                        abandoned_seeds.push(pk);
                    }
                }
            }
        }
        self.retire_proven_closure(
            &abandoned_seeds,
            RetiredReason::Abandoned,
            (
                Invalidation::ForkSuperseded,
                "rooted_bank_abandoned_published_or_baseline_chain",
            ),
        )?;

        // Validate parent edges for Rooted (and any Confirmed) banks so direct Rooted banks also
        // populate `authoritative_child_by_parent` and exclude higher-slot siblings (N0-02).
        self.revalidate_confirmed_edges()?;

        // P1-08: once Ready, a Rooted bank on the published chain proves every strictly earlier
        // bank is finalized and can be safely reclaimed behind this proven GC floor.
        if let Some(head) = self.published_head {
            if slot <= head.0 && self.published_chain.contains(&(slot, bank_id)) {
                self.reclaim_behind_floor(slot);
            }
        }
        Ok(())
    }

    /// Reclaims normally advancing banks (gates, completed deltas, sealed records, published
    /// history, old roots, and retired entries) strictly behind the proven GC floor while keeping
    /// the current `published_head` and the root anchor at `safe_floor` intact (P1-08).
    fn reclaim_behind_floor(&mut self, floor_slot: u64) {
        let Some(head) = self.published_head else {
            return;
        };
        let safe_floor = floor_slot.min(head.0);
        if safe_floor == 0 {
            return;
        }
        self.gc_floor_slot = self.gc_floor_slot.max(safe_floor);
        self.intake.advance_gc_floor_and_reclaim(safe_floor);

        self.completed
            .retain(|&k, _| k.0 >= safe_floor || k == head);
        self.sealed_banks
            .retain(|&k| k.0 >= safe_floor || k == head);
        self.published_chain
            .retain(|&k| k.0 >= safe_floor || k == head);
        self.published_by_slot
            .retain(|&s, _| s >= safe_floor || s == head.0);
        self.published_children_by_parent
            .retain(|&(ps, _), &mut (cs, _)| ps >= safe_floor || cs >= safe_floor);
        self.normalization_chain
            .retain(|&k| k.0 >= safe_floor || k == head);
        self.baseline_anchors
            .retain(|&k| k.0 >= safe_floor || k == head);
        self.lineage_parents
            .retain(|&child, _| child.0 >= safe_floor || child == head);
        self.roots.retain(|&s, _| s >= safe_floor);
        self.confirmed.retain(|&s, _| s >= safe_floor);
        self.authoritative_by_slot.retain(|&s, _| s >= safe_floor);
        self.authoritative_child_by_parent
            .retain(|&(ps, _), &mut (cs, _)| ps >= safe_floor || cs >= safe_floor);
        self.retired.retain(|&k, _| k.0 >= safe_floor);
        self.dead_slots.retain(|&s| s >= safe_floor);
    }

    fn on_dead_slot(&mut self, slot: u64) -> Result<(), PublicationError> {
        self.dead_slots.insert(slot);
        let ancestors = self.collect_published_and_baseline_ancestors();
        let affects_chain = ancestors.iter().any(|&(s, _)| s == slot)
            || ancestors.iter().any(|bk| {
                self.completed
                    .get(bk)
                    .is_some_and(|d| d.bank.parent_slot == slot)
                    || self.lineage_parents.get(bk).is_some_and(|p| p.0 == slot)
            });
        let affected_banks: Vec<BankKey> = self
            .pending
            .keys()
            .chain(self.completed.keys())
            .copied()
            .filter(|&(s, _)| s == slot)
            .collect();

        // Conservative §2.2.5 rule: Dead(slot) lacks bank_id. If it touches any published,
        // normalized, or baseline ancestor (at any depth), or cannot be proven unrelated,
        // invalidate the epoch immediately (P1-05).
        let proven_unrelated = !affects_chain && self.is_slot_proven_unrelated_to_published(slot);
        if !proven_unrelated {
            return Err(self.fail_epoch(
                Invalidation::DeadFork,
                "dead_slot_not_proven_unrelated_to_published",
            ));
        }

        self.retire_proven_closure(
            &affected_banks,
            RetiredReason::Dead,
            (
                Invalidation::DeadFork,
                "dead_slot_not_proven_unrelated_to_published",
            ),
        )?;
        Ok(())
    }

    fn on_cleared_bank(&mut self, slot: u64, cleared_bank_id: u64) -> Result<(), PublicationError> {
        let target = (slot, cleared_bank_id);
        let ancestors = self.collect_published_and_baseline_ancestors();
        if ancestors.contains(&target) {
            return Err(self.fail_epoch(
                Invalidation::ClearedBank,
                "cleared_bank_in_published_or_baseline_ancestors",
            ));
        }
        self.retire_proven_closure(
            &[target],
            RetiredReason::Cleared,
            (
                Invalidation::ClearedBank,
                "cleared_bank_in_published_or_baseline_ancestors",
            ),
        )?;
        Ok(())
    }

    /// Collects the full multi-level ancestor closure of `published_chain`, `baseline_anchors`,
    /// and `normalization_chain` via `lineage_parents` and `completed` (P1-05).
    fn collect_published_and_baseline_ancestors(&self) -> BTreeSet<BankKey> {
        let mut closure = BTreeSet::new();
        let mut stack: Vec<BankKey> = self
            .published_chain
            .iter()
            .chain(self.baseline_anchors.iter())
            .chain(self.normalization_chain.iter())
            .copied()
            .collect();
        while let Some(cur) = stack.pop() {
            if !closure.insert(cur) {
                continue;
            }
            if let Some(&parent) = self.lineage_parents.get(&cur) {
                stack.push(parent);
            }
            if let Some(delta) = self.completed.get(&cur) {
                if (delta.bank.flags & BANK_FLAG_PARENT_ID_PRESENT) != 0 {
                    stack.push((delta.bank.parent_slot, delta.bank.parent_bank_id));
                }
            }
        }
        closure
    }

    fn is_slot_proven_unrelated_to_published(&self, slot: u64) -> bool {
        let Some(head) = self.published_head else {
            // Before any publication (CatchingUp), Dead(slot) is only unrelated if a Rooted bank
            // already skipped `slot` via `(parent_slot, root_slot]`.
            return self
                .roots
                .range(slot..)
                .next()
                .is_some_and(|(&root_slot, r)| {
                    r.parent_slot.is_some_and(|p| p < slot) && root_slot > slot
                });
        };
        if slot > head.0 {
            // Future slot relative to published head; unrelated only if no pending bank depends on it.
            return !self
                .pending
                .iter()
                .any(|(&(s, _), acc)| s == slot || acc.declared_parent_slot() == Some(slot));
        }
        // `slot <= head.0`: proven unrelated only if published/normalized chain has a verified edge
        // jumping strictly over `slot`.
        let ancestors = self.collect_published_and_baseline_ancestors();
        ancestors.iter().any(|&bk| {
            self.completed
                .get(&bk)
                .is_some_and(|d| d.bank.parent_slot < slot && d.bank.slot > slot)
                || self
                    .lineage_parents
                    .get(&bk)
                    .is_some_and(|p| p.0 < slot && bk.0 > slot)
        })
    }

    fn known_blockhash(&self, key: BankKey) -> Option<[u8; 32]> {
        self.completed
            .get(&key)
            .map(|d| d.bank.last_blockhash)
            .or_else(|| {
                self.pending
                    .get(&key)
                    .and_then(|acc| acc.blockmeta.map(|(m, _)| m.last_blockhash))
            })
            .or_else(|| {
                self.published_by_slot
                    .get(&key.0)
                    .and_then(|&(pub_bid, hash)| (pub_bid == key.1).then_some(hash))
            })
    }

    fn is_slot_skipped(&self, slot: u64) -> bool {
        slot.checked_add(1).is_some_and(|next| {
            self.roots
                .range(next..)
                .any(|(_, r)| r.parent_slot.is_some_and(|p| p < slot))
                || self
                    .confirmed
                    .range(next..)
                    .any(|(_, c)| c.validated_parent.is_some_and(|(p, _)| p < slot))
        })
    }

    /// Computes the full proven descendant closure of `seeds` purely read-only BEFORE freeing any
    /// parent metadata (D2).
    ///
    /// Ambiguous parent relationships are never included:
    /// - For `RetiredReason::Abandoned`, pending children are included ONLY when `cur.0` is an
    ///   entirely skipped slot (no canonical bank can exist at `cur.0`) OR when `cur` has a known
    ///   unique `last_blockhash` matching the child's `BlockMeta.parent_last_blockhash` with no
    ///   other bank at `cur.0` sharing that hash.
    /// - Banks with contradicting `parent_slot` across callbacks are never silently retired.
    fn collect_retirement_closure(
        &self,
        seeds: &[BankKey],
        reason: RetiredReason,
    ) -> BTreeSet<BankKey> {
        let mut closure = BTreeSet::new();
        let mut queue: Vec<BankKey> = seeds.to_vec();
        while let Some(cur) = queue.pop() {
            if !closure.insert(cur) {
                continue;
            }
            let cur_hash = self.known_blockhash(cur);
            let slot_fully_excluded = match reason {
                RetiredReason::Dead => self.dead_slots.contains(&cur.0),
                RetiredReason::Abandoned => self.is_slot_skipped(cur.0),
                RetiredReason::Cleared => false,
            };
            let hash_ambiguous = cur_hash.is_some_and(|h| {
                self.completed
                    .iter()
                    .any(|(&(s, b), d)| s == cur.0 && b != cur.1 && d.bank.last_blockhash == h)
                    || self.pending.iter().any(|(&(s, b), acc)| {
                        s == cur.0
                            && b != cur.1
                            && acc.blockmeta.is_some_and(|(m, _)| m.last_blockhash == h)
                    })
                    || self
                        .published_by_slot
                        .get(&cur.0)
                        .is_some_and(|&(pub_bid, pub_hash)| pub_bid != cur.1 && pub_hash == h)
            });

            // 1. Completed descendants explicitly linked by `(parent_slot, parent_bank_id)`.
            for (&k, d) in &self.completed {
                if (d.bank.flags & BANK_FLAG_PARENT_ID_PRESENT) != 0
                    && d.bank.parent_slot == cur.0
                    && d.bank.parent_bank_id == cur.1
                {
                    queue.push(k);
                }
            }

            // 2. Lineage descendants explicitly linked via `lineage_parents`.
            for (&child, &parent) in &self.lineage_parents {
                if parent == cur {
                    queue.push(child);
                }
            }

            // 3. Pending descendants with proven parent link only (exact parent identity,
            //    unique matching BlockMeta hash, or slot proven fully excluded; P1-01 removes the
            //    weak `!other_live_at_cur_slot` Cleared fallback so ambiguous children stay pending).
            for (&pk, acc) in &self.pending {
                if pk == cur {
                    continue;
                }
                let Ok(Some(parent_slot)) = acc.consistent_declared_parent_slot() else {
                    continue;
                };
                if parent_slot != cur.0 {
                    continue;
                }
                let is_proven_child = if slot_fully_excluded {
                    true
                } else {
                    match (
                        acc.blockmeta.map(|(m, _)| m.parent_last_blockhash),
                        cur_hash,
                    ) {
                        (Some(child_parent_hash), Some(target_hash)) => {
                            !hash_ambiguous && child_parent_hash == target_hash
                        }
                        _ => false,
                    }
                };
                if is_proven_child {
                    queue.push(pk);
                }
            }
        }
        closure
    }

    /// Atomically retires `seeds` and their proven descendant closure (D2):
    /// 1. Computes the full closure BEFORE freeing any parent metadata;
    /// 2. Checks that NO published, baseline, or normalization reference is inside the closure
    ///    (revoking with `protected_conflict` if any is);
    /// 3. Reserves ALL tombstone budget tickets BEFORE mutating `pending`/`completed`/`intake`;
    /// 4. Commits tombstones and removes retired banks/gates infallibly.
    fn retire_proven_closure(
        &mut self,
        seeds: &[BankKey],
        reason: RetiredReason,
        protected_conflict: (Invalidation, &'static str),
    ) -> Result<(), PublicationError> {
        if seeds.is_empty() {
            return Ok(());
        }
        let closure = self.collect_retirement_closure(seeds, reason);
        let protected = self.collect_published_and_baseline_ancestors();
        if closure.iter().any(|bk| protected.contains(bk)) {
            return Err(self.fail_epoch(protected_conflict.0, protected_conflict.1));
        }

        // Reserve all new tombstone tickets up front so budget exhaustion never leaves partial
        // deletions across pending/completed/gates.
        let mut reserved: Vec<(BankKey, BudgetTicket)> = Vec::new();
        for &key in &closure {
            if !self.retired.contains_key(&key) {
                let ticket = match self.epoch.budgets.root_retired_entries.reserve(1) {
                    Ok(t) => t,
                    Err(_) => {
                        drop(reserved);
                        return Err(self.fail_epoch(
                            Invalidation::ResourceLimit,
                            "root_retired_entries_budget_exhausted_on_retire",
                        ));
                    }
                };
                reserved.push((key, ticket));
            }
        }

        // Infallible commit phase.
        for (key, ticket) in reserved {
            self.retired.insert(
                key,
                RetiredEntry {
                    reason,
                    _entry_ticket: ticket,
                },
            );
        }
        for key in closure {
            self.pending.remove(&key);
            self.completed.remove(&key);
            self.intake.remove_gate(key.0, key.1);
        }
        Ok(())
    }

    fn is_pending_parent_proven_abandoned(&self, key: BankKey) -> bool {
        if self.is_authoritative_bank(key) {
            return false;
        }
        if self.is_excluded_by_authoritative_sibling(key) {
            return true;
        }
        let Some(acc) = self.pending.get(&key) else {
            return false;
        };
        let Ok(Some(parent_slot)) = acc.consistent_declared_parent_slot() else {
            return false;
        };
        if self.is_slot_skipped(parent_slot) {
            return true;
        }
        if let Some((meta, _)) = acc.blockmeta {
            if let Some(&winner_bid) = self.authoritative_by_slot.get(&parent_slot) {
                if let Some(winner_hash) = self.known_blockhash((parent_slot, winner_bid)) {
                    if meta.parent_last_blockhash != winner_hash {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Retires `key` and its proven descendant closure if `key` is already proven abandoned by
    /// slot winner, Confirmed/Rooted skip range, abandoned parent, or validated authoritative
    /// sibling (N0-02 / D2). Returns `Ok(true)` when retired.
    fn retire_if_proven_abandoned(&mut self, key: BankKey) -> Result<bool, PublicationError> {
        if let Some(&winner_bid) = self.authoritative_by_slot.get(&key.0) {
            if winner_bid != key.1 {
                self.retire_proven_closure(
                    &[key],
                    RetiredReason::Abandoned,
                    (
                        Invalidation::ForkSuperseded,
                        "abandoned_bank_in_published_or_baseline_chain",
                    ),
                )?;
                return Ok(true);
            }
        }
        if is_abandoned(&self.roots, key)
            || is_abandoned_by_confirmed(&self.confirmed, key)
            || self.is_pending_parent_proven_abandoned(key)
        {
            self.retire_proven_closure(
                &[key],
                RetiredReason::Abandoned,
                (
                    Invalidation::ForkSuperseded,
                    "abandoned_bank_in_published_or_baseline_chain",
                ),
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    fn try_complete_bank_or_empty(
        &mut self,
        key: BankKey,
        now_mono_ns: u64,
    ) -> Result<Vec<BankKey>, PublicationError> {
        Ok(self
            .try_complete_bank(key, now_mono_ns)?
            .unwrap_or_default())
    }

    fn try_complete_bank(
        &mut self,
        key: BankKey,
        now_mono_ns: u64,
    ) -> Result<Option<Vec<BankKey>>, PublicationError> {
        if !self.pending.contains_key(&key) {
            return Ok(None);
        }

        // P1-04 / D2 / N0-02: re-check known authoritative winner, abandoned parent edges, and
        // authoritative sibling exclusions on completion.
        if self.retire_if_proven_abandoned(key)? {
            return Ok(None);
        }

        // P1-06: check fixed bank (15s) and fence-drain (1s) deadlines BEFORE any completion.
        self.check_bank_deadlines(key, now_mono_ns)?;

        let Some(acc) = self.pending.get(&key) else {
            return Ok(None);
        };

        // 1. Require CreatedBank, BlockMeta, own Processed, and ReconstructionReceipt.
        let (created_parent, created_seq, created_mono_ns) = match acc.created_bank {
            Some(v) => v,
            None => return Ok(None),
        };
        let (processed_parent, processed_seq, processed_mono_ns) = match acc.processed {
            Some(v) => v,
            None => return Ok(None),
        };
        let (meta, account_fence_seq) = match acc.blockmeta {
            Some(v) => v,
            None => return Ok(None),
        };
        let Some(receipt) = acc.receipt else {
            return Ok(None);
        };

        // Cross-check parent_slot consistency across CreatedBank, Processed, BlockMeta, Receipt,
        // and any recorded Confirmed or Rooted parent facts (P1-01).
        if created_parent.is_some_and(|p| p != meta.parent_slot)
            || processed_parent.is_some_and(|p| p != meta.parent_slot)
            || receipt.parent_slot != meta.parent_slot
        {
            return Err(self.fail_epoch(
                Invalidation::SourceConflict,
                "bank_parent_slot_mismatch_across_callbacks",
            ));
        }
        if let Some(root) = self.roots.get(&key.0) {
            if root.bank_id != key.1 {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "bank_id_mismatch_with_rooted_record",
                ));
            }
            if root.parent_slot.is_some_and(|p| p != meta.parent_slot)
                || root
                    .validated_parent
                    .is_some_and(|(vp_slot, _)| vp_slot != meta.parent_slot)
            {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "bank_parent_slot_mismatch_with_rooted_record",
                ));
            }
        }
        if let Some(conf) = self.confirmed.get(&key.0) {
            if conf.bank_id != key.1 {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "bank_id_mismatch_with_confirmed_record",
                ));
            }
            if conf.parent_slot.is_some_and(|p| p != meta.parent_slot)
                || conf
                    .validated_parent
                    .is_some_and(|(vp_slot, _)| vp_slot != meta.parent_slot)
            {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "bank_parent_slot_mismatch_with_confirmed_record",
                ));
            }
        }

        // 2. Check independent account gate closure, active guard drain, and per-key counts.
        let Some(gate) = self.intake.get_gate(key.0, key.1) else {
            return Err(self.fail_epoch_with_bank_context(
                Invalidation::SourceGap,
                "missing_account_gate_on_seal",
                key,
                now_mono_ns,
            ));
        };
        if gate.has_late_account() {
            return Err(self.fail_epoch_with_bank_context(
                Invalidation::LateData,
                "late_account_observed_after_fence",
                key,
                now_mono_ns,
            ));
        }
        if !gate.is_drained() {
            // Account gate closed, but in-flight account guards have not finished committing yet.
            return Ok(None);
        }

        let admitted_total = gate.admitted_total();
        let retained_total = acc.account_events.len() as u64;
        if admitted_total != retained_total {
            // If gate is drained and all events are still queued on intake channel, wait for
            // intake drain unless per-key counts exceed admitted. If admitted < retained -> conflict.
            if retained_total > admitted_total {
                return Err(self.fail_epoch(
                    Invalidation::SourceGap,
                    "retained_account_events_exceed_admitted_total",
                ));
            }
            return Ok(None);
        }
        // Verify per-key admitted == retained for every manifest key (including zero-write keys!).
        let mut per_key_sum: u64 = 0;
        for i in 0..self.epoch.manifest.len() {
            let adm = gate.per_key_admitted(i);
            let ret = acc.per_key_retained[i];
            if adm != ret {
                return Err(self.fail_epoch(
                    Invalidation::SourceGap,
                    "per_key_admitted_retained_count_mismatch",
                ));
            }
            per_key_sum = per_key_sum.checked_add(ret).ok_or_else(|| {
                self.fail_epoch(Invalidation::ResourceLimit, "per_key_retained_sum_overflow")
            })?;
        }
        if per_key_sum != retained_total
            || acc
                .signed_callbacks
                .checked_add(acc.null_callbacks)
                .is_none_or(|s| s != retained_total)
        {
            return Err(
                self.fail_epoch(Invalidation::SourceGap, "account_callback_totals_mismatch")
            );
        }

        // 3. Verify 4 must-have sysvars & Alpenglow footer readiness across LS and reconstruction.
        const ALL_FOUR_SYSVARS: u8 = 0x0f;
        if gate.sysvar_mask() != ALL_FOUR_SYSVARS || receipt.sysvar_mask != ALL_FOUR_SYSVARS {
            return Ok(None);
        }
        let footer_required = gate.footer_required() || receipt.footer_required;
        if footer_required {
            if !receipt.footer_present {
                return Ok(None);
            }
            let Some((footer_digest, _, _)) = acc.footer else {
                return Ok(None);
            };
            if footer_digest != receipt.footer_digest {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "footer_digest_mismatch_with_receipt",
                ));
            }
        } else if receipt.footer_present || acc.footer.is_some() {
            return Err(self.fail_epoch(
                Invalidation::SourceConflict,
                "unexpected_footer_when_not_required",
            ));
        }

        // 4. Verify exact transactions count, contiguous 0..count-1 indices, unique signatures.
        let expected_tx = meta.executed_transaction_count;
        let observed_tx = acc.transactions.len() as u64;
        if observed_tx > expected_tx || receipt.tx_count != expected_tx {
            if observed_tx > expected_tx || receipt.tx_count > expected_tx {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "transaction_count_mismatch_with_blockmeta",
                ));
            }
            return Ok(None);
        }
        if observed_tx < expected_tx {
            return Ok(None);
        }
        for idx in 0..expected_tx {
            if !acc.transactions.contains_key(&idx) {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "non_contiguous_transaction_index",
                ));
            }
        }

        // 5. Verify exact entries count, contiguous 0..count-1 indices, and gapless tx intervals.
        let expected_entries = meta.entries_count;
        let observed_entries = acc.entries.len() as u64;
        if observed_entries > expected_entries || receipt.entry_count != expected_entries {
            if observed_entries > expected_entries || receipt.entry_count > expected_entries {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "entry_count_mismatch_with_blockmeta",
                ));
            }
            return Ok(None);
        }
        if observed_entries < expected_entries {
            return Ok(None);
        }
        let mut tx_cursor: u64 = 0;
        for idx in 0..expected_entries {
            let Some(entry) = acc.entries.get(&idx) else {
                return Err(
                    self.fail_epoch(Invalidation::SourceConflict, "non_contiguous_entry_index")
                );
            };
            if entry.starting_transaction_index != tx_cursor {
                return Err(
                    self.fail_epoch(Invalidation::SourceConflict, "entry_starting_tx_index_gap")
                );
            }
            tx_cursor = tx_cursor
                .checked_add(entry.executed_transaction_count)
                .ok_or_else(|| {
                    self.fail_epoch(Invalidation::SourceConflict, "entry_tx_cursor_overflow")
                })?;
        }
        if expected_entries > 0 && tx_cursor != expected_tx {
            return Err(self.fail_epoch(
                Invalidation::SourceConflict,
                "entry_tx_cursor_total_mismatch",
            ));
        }
        if expected_entries == 0 && expected_tx != 0 {
            return Err(self.fail_epoch(
                Invalidation::SourceConflict,
                "zero_entries_with_nonzero_transactions",
            ));
        }

        // 6. Disambiguate parent bank by `(parent_slot, parent_last_blockhash)` (§2.2.4 / §2.2.5).
        let parent_matches: Vec<u64> = self
            .completed
            .iter()
            .filter_map(|(&(s, b), d)| {
                (s == meta.parent_slot && d.bank.last_blockhash == meta.parent_last_blockhash)
                    .then_some(b)
            })
            .collect();
        let (parent_bank_id, parent_id_present) = match parent_matches.as_slice() {
            [unique_parent] => (*unique_parent, true),
            [] => {
                if meta.parent_slot <= self.epoch.activation_slot_exclusive {
                    // Baseline source DeltaProof whose parent predates activation (§2.1.4).
                    (0, false)
                } else {
                    // Parent bank after activation is not yet completed; stay pending.
                    return Ok(None);
                }
            }
            _ => {
                // Ambiguous parent (multiple banks with identical slot + blockhash): never guess.
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "ambiguous_completed_parent_bank",
                ));
            }
        };

        // P1-01: verify resolved parent bank identity against any validated Confirmed/Rooted edge.
        if let Some((vp_slot, vp_bid)) = self
            .roots
            .get(&key.0)
            .and_then(|r| r.validated_parent)
            .or_else(|| self.confirmed.get(&key.0).and_then(|c| c.validated_parent))
        {
            if vp_slot != meta.parent_slot || (parent_id_present && vp_bid != parent_bank_id) {
                return Err(self.fail_epoch(
                    Invalidation::SourceConflict,
                    "bank_parent_id_mismatch_with_validated_edge",
                ));
            }
        }
        // N0-02: exclude any sibling child of a parent that already has a validated authoritative
        // child (regardless of slot ordering); a second authoritative child revokes ForkUnproven.
        if parent_id_present {
            let parent_key = (meta.parent_slot, parent_bank_id);
            if let Some(&auth_child) = self.authoritative_child_by_parent.get(&parent_key) {
                if auth_child != key {
                    if self.is_authoritative_bank(key) {
                        return Err(self.fail_epoch(
                            Invalidation::ForkUnproven,
                            "conflicting_authoritative_child_for_parent",
                        ));
                    }
                    self.retire_proven_closure(
                        &[key],
                        RetiredReason::Abandoned,
                        (
                            Invalidation::ForkSuperseded,
                            "abandoned_bank_in_published_or_baseline_chain",
                        ),
                    )?;
                    return Ok(None);
                }
            }
        }

        // 7. Build Bank256 and cross-check BlockMeta digest against ReconstructionReceipt.
        let mut bank_flags = 0u64;
        if parent_id_present {
            bank_flags |= BANK_FLAG_PARENT_ID_PRESENT;
        }
        let footer_digest = if footer_required {
            bank_flags |= BANK_FLAG_FOOTER_REQUIRED | BANK_FLAG_FOOTER_PRESENT;
            acc.footer.map_or([0u8; 32], |(d, _, _)| d)
        } else {
            [0u8; 32]
        };
        let bank = BankRecord {
            slot: meta.slot,
            bank_id: meta.bank_id,
            parent_slot: meta.parent_slot,
            parent_bank_id,
            flags: bank_flags,
            last_blockhash: meta.last_blockhash,
            parent_last_blockhash: meta.parent_last_blockhash,
            bank_hash: [0u8; 32],
            footer_digest,
            created_seq,
            processed_seq,
            blockmeta_seq: account_fence_seq,
            created_mono_ns,
            processed_mono_ns,
            blockmeta_mono_ns: meta.callback_mono_ns,
        };
        let blockmeta_digest = hash_blockmeta(&bank, expected_tx, expected_entries);
        if blockmeta_digest != receipt.blockmeta_digest {
            return Err(self.fail_epoch(
                Invalidation::SourceConflict,
                "blockmeta_digest_mismatch_with_receipt",
            ));
        }
        let processed_digest = hash_processed(&bank);

        // 8. Compute all digests (charging publisher scratch for EVERY simultaneously live
        // temporary copy: delta_accounts, key_counts, tx_tuples, entry_tuples; P1-07 / N1-10).
        // `account_events_digest` is computed via zero-clone streaming over the retained
        // `Arc<OwnedAccountRecord>` payloads so same-version duplicate callbacks (and event-heavy
        // banks) allocate zero payload clones at seal. `table_scratch` still scales with
        // `expected_tx` and `expected_entries` independently of final publication file size and
        // fails closed with `ResourceLimit` if it exceeds the epoch scratch policy.
        let delta_copy_bytes: u64 = acc
            .selected_by_key
            .values()
            .try_fold(0u64, |sum, (_, owned)| {
                account_payload_charge(owned.data.len()).and_then(|c| {
                    sum.checked_add(c)
                        .ok_or(PublicationError::ArithmeticOverflow {
                            context: "delta_copy_scratch",
                        })
                })
            })
            .map_err(|_| {
                self.fail_epoch(Invalidation::ResourceLimit, "delta_copy_scratch_overflow")
            })?;
        let table_scratch = (self.epoch.manifest.len() as u64)
            .saturating_mul(64)
            .saturating_add(expected_tx.saturating_mul(96))
            .saturating_add(expected_entries.saturating_mul(96))
            .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES * 8);
        let scratch_est = delta_copy_bytes.checked_add(table_scratch).ok_or_else(|| {
            self.fail_epoch(Invalidation::ResourceLimit, "bank_seal_scratch_overflow")
        })?;
        let _scratch_ticket = match self
            .epoch
            .budgets
            .publisher_scratch_bytes
            .reserve(scratch_est)
        {
            Ok(t) => t,
            Err(_) => {
                return Err(self.fail_epoch(
                    Invalidation::ResourceLimit,
                    "bank_seal_scratch_budget_exhausted",
                ));
            }
        };

        let mut key_counts = Vec::with_capacity(self.epoch.manifest.len());
        let mut delta_accounts = Vec::with_capacity(acc.selected_by_key.len());
        for (i, entry) in self.epoch.manifest.iter().enumerate() {
            let count = acc.per_key_retained[i];
            let (last_seq, selected_wv) = if count > 0 {
                let Some((wv, owned)) = acc.selected_by_key.get(&i) else {
                    return Err(self.fail_epoch(
                        Invalidation::SourceGap,
                        "missing_selected_account_for_retained_key",
                    ));
                };
                delta_accounts.push((**owned).clone());
                (acc.per_key_last_seq[i], *wv)
            } else {
                (0, 0)
            };
            key_counts.push(KeyCountRecord {
                key: entry.key,
                admitted: count,
                retained: count,
                last_ingress_seq: last_seq,
                selected_write_version: selected_wv,
            });
        }

        let key_counts_digest = compute_key_counts_digest(&key_counts)
            .map_err(|_| self.fail_epoch(Invalidation::SourceGap, "compute_key_counts_digest"))?;
        let account_events_digest = compute_account_events_digest_streaming(
            acc.account_events
                .values()
                .map(|ev| (ev.ingress_seq, ev.callback_mono_ns, ev.owned.as_ref())),
        )
        .map_err(|_| self.fail_epoch(Invalidation::SourceGap, "compute_account_events_digest"))?;
        let delta_digest = compute_delta_digest(&delta_accounts)
            .map_err(|_| self.fail_epoch(Invalidation::SourceGap, "compute_delta_digest"))?;

        let tx_tuples: Vec<(u64, [u8; 64], bool, bool)> = (0..expected_tx)
            .filter_map(|idx| {
                acc.transactions
                    .get(&idx)
                    .map(|t| (idx, t.signature, t.is_vote, t.failed))
            })
            .collect();
        let transactions_digest = hash_transactions(&tx_tuples)
            .map_err(|_| self.fail_epoch(Invalidation::SourceGap, "hash_transactions"))?;

        let entry_tuples: Vec<(u64, u64, u64, u64, [u8; 32])> = (0..expected_entries)
            .filter_map(|idx| {
                acc.entries.get(&idx).map(|e| {
                    (
                        idx,
                        e.starting_transaction_index,
                        e.executed_transaction_count,
                        e.num_hashes,
                        e.hash,
                    )
                })
            })
            .collect();
        let entries_digest = hash_entries(&entry_tuples)
            .map_err(|_| self.fail_epoch(Invalidation::SourceGap, "hash_entries"))?;

        let comp_flags = if retained_total > 0 {
            COMPLETION_FLAG_HAS_ACCOUNT_CALLBACKS
        } else {
            0
        };
        let completion = CompletionRecord {
            kind: CompletionKind::DeltaProof,
            checks: COMPLETION_CHECKS_FULL,
            account_fence_seq,
            admitted_account_callbacks: admitted_total,
            retained_account_callbacks: retained_total,
            signed_callbacks: acc.signed_callbacks,
            null_callbacks: acc.null_callbacks,
            expected_transactions: expected_tx,
            observed_transactions: observed_tx,
            expected_entries,
            observed_entries,
            first_account_seq: if retained_total > 0 {
                acc.first_account_seq
            } else {
                0
            },
            last_account_seq: if retained_total > 0 {
                acc.last_account_seq
            } else {
                0
            },
            distinct_changed_keys: delta_accounts.len() as u64,
            duplicate_account_callbacks: acc.duplicate_account_callbacks,
            parent_publication_id: [0u8; 32],
            baseline_root_digest: [0u8; 32],
            key_counts_digest,
            account_events_digest,
            transactions_digest,
            entries_digest,
            delta_digest,
            blockmeta_digest,
            processed_digest,
            footer_digest,
            normalization_path_digest: [0u8; 32],
            first_account_mono_ns: if retained_total > 0 {
                acc.first_account_mono_ns
            } else {
                0
            },
            last_account_mono_ns: if retained_total > 0 {
                acc.last_account_mono_ns
            } else {
                0
            },
            seal_mono_ns: now_mono_ns,
            error_code: 0,
            flags: comp_flags,
        };

        // Reserve retained delta & metadata budgets for CompletedDelta before dropping accumulator.
        let retained_bytes: u64 =
            delta_accounts
                .iter()
                .try_fold(FIXED_ENTRY_OVERHEAD_BYTES, |sum, a| {
                    account_payload_charge(a.data.len()).and_then(|c| {
                        sum.checked_add(c)
                            .ok_or(PublicationError::ArithmeticOverflow {
                                context: "completed_delta_bytes",
                            })
                    })
                })?;
        let delta_ticket = match self
            .epoch
            .budgets
            .retained_delta_bytes
            .reserve(retained_bytes)
        {
            Ok(t) => t,
            Err(_) => {
                return Err(self.fail_epoch(
                    Invalidation::ResourceLimit,
                    "completed_delta_retained_budget_exhausted",
                ));
            }
        };
        let meta_bytes = (key_counts.len() as u64)
            .saturating_mul(64)
            .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES);
        let meta_ticket = match self.epoch.budgets.metadata_index_bytes.reserve(meta_bytes) {
            Ok(t) => t,
            Err(_) => {
                return Err(self.fail_epoch(
                    Invalidation::ResourceLimit,
                    "completed_delta_metadata_budget_exhausted",
                ));
            }
        };

        // P1-04: fork checks cover the whole published chain's identity set (not only direct
        // children of head) and revoke immediately before any Confirmed.
        if let Some(&(pub_bid, pub_hash)) = self.published_by_slot.get(&key.0) {
            if pub_bid != key.1 || pub_hash != bank.last_blockhash {
                return Err(self.fail_epoch(
                    Invalidation::ForkUnproven,
                    "completed_bank_conflicts_with_published_slot",
                ));
            }
        }
        if self
            .baseline_anchors
            .iter()
            .chain(self.normalization_chain.iter())
            .any(|&(s, b)| s == key.0 && b != key.1)
        {
            return Err(self.fail_epoch(
                Invalidation::ForkUnproven,
                "completed_bank_conflicts_with_normalization_slot",
            ));
        }
        if parent_id_present {
            let parent_key = (meta.parent_slot, parent_bank_id);
            if let Some(&pub_child) = self.published_children_by_parent.get(&parent_key) {
                if pub_child != key {
                    return Err(self.fail_epoch(
                        Invalidation::ForkUnproven,
                        "competing_published_child_for_parent",
                    ));
                }
            }
        }
        // Any competing completed bank at the same slot with a different bank_id (or different
        // hash) when Ready/extending the published chain revokes immediately before any Confirmed.
        if self.published_head.is_some()
            && self.completed.iter().any(|(&(s, b), other)| {
                s == key.0 && (b != key.1 || other.bank.last_blockhash != bank.last_blockhash)
            })
        {
            return Err(self.fail_epoch(
                Invalidation::ForkUnproven,
                "competing_completed_bank_at_same_slot",
            ));
        }

        // Move bank from pending -> completed & mark sealed.
        let removed = self.pending.remove(&key);
        drop(removed);
        self.sealed_banks.insert(key);
        if parent_id_present {
            self.lineage_parents
                .insert(key, (meta.parent_slot, parent_bank_id));
        }
        self.completed.insert(
            key,
            CompletedDelta {
                bank,
                completion,
                key_counts,
                delta_accounts,
                executed_transaction_count: expected_tx,
                entries_count: expected_entries,
                seal_mono_ns: now_mono_ns,
                _delta_ticket: delta_ticket,
                _meta_ticket: meta_ticket,
            },
        );

        // Newly completed bank may satisfy a pending Confirmed/Rooted parent-edge validation (D3/N0-02).
        if !self.confirmed.is_empty() || !self.roots.is_empty() {
            self.revalidate_confirmed_edges()?;
        }

        let mut completed_keys = vec![key];
        // Re-check any pending child bank waiting on this newly completed parent.
        let waiting_children: Vec<BankKey> = self
            .pending
            .iter()
            .filter_map(|(&ck, acc)| {
                acc.blockmeta
                    .is_some_and(|(m, _)| m.parent_slot == key.0)
                    .then_some(ck)
            })
            .collect();
        for child_key in waiting_children {
            if let Some(child_done) = self.try_complete_bank(child_key, now_mono_ns)? {
                completed_keys.extend(child_done);
            }
        }

        Ok(Some(completed_keys))
    }
}

/// Zero-clone streaming equivalent of
/// [`solana_shm_accounts::publication::codec::compute_account_events_digest`] (N1-10).
///
/// Borrows each retained `OwnedAccountRecord` directly from `acc.account_events` without cloning
/// account payloads (so same-version duplicate callbacks and multi-event banks allocate zero
/// payload scratch during digest calculation).
fn compute_account_events_digest_streaming<'a, I>(events: I) -> Result<[u8; 32], PublicationError>
where
    I: ExactSizeIterator<Item = (u64, u64, &'a OwnedAccountRecord)> + Clone,
{
    let count = u64::try_from(events.len()).map_err(|_| PublicationError::ArithmeticOverflow {
        context: "account_events_len",
    })?;
    let mut total_len: u64 = 8;
    for (_, _, acc) in events.clone() {
        let data_len =
            u64::try_from(acc.data.len()).map_err(|_| PublicationError::ArithmeticOverflow {
                context: "account_events_data_len",
            })?;
        let item_len = (16u64 + ACCOUNT_STRIDE as u64)
            .checked_add(data_len)
            .ok_or(PublicationError::ArithmeticOverflow {
                context: "account_events_item_len",
            })?;
        let framed_len = 8u64
            .checked_add(item_len)
            .ok_or(PublicationError::ArithmeticOverflow {
                context: "account_events_framed_len",
            })?;
        total_len =
            total_len
                .checked_add(framed_len)
                .ok_or(PublicationError::ArithmeticOverflow {
                    context: "account_events_total_len",
                })?;
    }

    let mut hasher = Sha256::new();
    hasher.update(DOMAIN_PREFIX);
    hasher.update(b"account-events");
    hasher.update([0u8]);
    hasher.update(total_len.to_le_bytes());
    hasher.update(count.to_le_bytes());

    let mut written_len: u64 = 8;
    for (seq, mono_ns, acc) in events {
        let data_len =
            u64::try_from(acc.data.len()).map_err(|_| PublicationError::ArithmeticOverflow {
                context: "account_events_data_len",
            })?;
        let item_len = (16u64 + ACCOUNT_STRIDE as u64)
            .checked_add(data_len)
            .ok_or(PublicationError::ArithmeticOverflow {
                context: "account_events_item_len",
            })?;
        let framed_len = 8u64
            .checked_add(item_len)
            .ok_or(PublicationError::ArithmeticOverflow {
                context: "account_events_framed_len",
            })?;
        written_len =
            written_len
                .checked_add(framed_len)
                .ok_or(PublicationError::ArithmeticOverflow {
                    context: "account_events_written_len",
                })?;
        let mut rec = acc.record;
        rec.covered_observed_seq = seq;
        rec.data_offset = 0;
        let hdr = encode_account_record(&rec);
        hasher.update(item_len.to_le_bytes());
        hasher.update(seq.to_le_bytes());
        hasher.update(mono_ns.to_le_bytes());
        hasher.update(hdr);
        hasher.update(acc.data.as_slice());
    }
    if written_len != total_len {
        return Err(PublicationError::InvalidLength {
            section: "account_events_digest_stream",
            expected: total_len,
            actual: written_len,
        });
    }
    Ok(hasher.finalize().into())
}

/// Exact abandoned-fork predicate matching `tracked_history.rs:117` (`(parent_slot, root_slot]`).
#[must_use]
pub fn is_abandoned(roots: &BTreeMap<u64, RootRecord>, bank: BankKey) -> bool {
    let (slot, bank_id) = bank;
    let Some((&root_slot, root)) = roots.range(slot..).next() else {
        return false;
    };
    let Some(parent_slot) = root.parent_slot else {
        return false;
    };
    parent_slot < slot && !(root_slot == slot && root.bank_id == bank_id)
}

/// Exact abandoned-fork predicate for validated Confirmed parent edges (D3).
fn is_abandoned_by_confirmed(confirmed: &BTreeMap<u64, ConfirmedRecord>, bank: BankKey) -> bool {
    let (slot, bank_id) = bank;
    confirmed.range(slot..).any(|(&conf_slot, rec)| {
        rec.validated_parent.is_some_and(|(parent_slot, _)| {
            parent_slot < slot && !(conf_slot == slot && rec.bank_id == bank_id)
        })
    })
}

struct BuiltCommittedAccount {
    owned: OwnedAccountRecord,
    callback_mono_ns: u64,
    has_signature: bool,
}

fn build_committed_account_record(
    account: OwnedAccount,
) -> Result<BuiltCommittedAccount, PublicationError> {
    let data_len =
        u64::try_from(account.data.len()).map_err(|_| PublicationError::ArithmeticOverflow {
            context: "committed_account_data_len",
        })?;
    let mut flags = ACCOUNT_FLAG_LAST_WRITE_PAIR | ACCOUNT_FLAG_WRITE_VERSION;
    let has_signature = account.signature.is_some();
    let signature = if let Some(sig) = account.signature {
        flags |= ACCOUNT_FLAG_SIGNATURE;
        sig
    } else {
        [0u8; 64]
    };
    let state = if account.lamports > 0 {
        AccountState::Present
    } else {
        // Raw tombstone preserves original owner/executable/rent/data/signature (§2.1.4).
        flags |= ACCOUNT_FLAG_RAW_TOMBSTONE;
        AccountState::Absent
    };
    let record = AccountRecord {
        key: account.key,
        owner: account.owner,
        lamports: account.lamports,
        rent_epoch: account.rent_epoch,
        data_offset: 0,
        data_len,
        last_write_slot: account.slot,
        last_write_bank_id: account.bank_id,
        write_version: account.write_version,
        baseline_observed_slot: 0,
        baseline_observed_bank_id: 0,
        covered_observed_seq: account.ingress_seq,
        signature,
        data_sha256: raw_sha256(&account.data),
        state,
        source_kind: AccountSourceKind::CommittedStore,
        executable: account.executable,
        flags,
    };
    Ok(BuiltCommittedAccount {
        owned: OwnedAccountRecord {
            record,
            data: account.data,
        },
        callback_mono_ns: account.callback_mono_ns,
        has_signature,
    })
}

fn accounts_identically_equal(a: &OwnedAccountRecord, b: &OwnedAccountRecord) -> bool {
    let ra = &a.record;
    let rb = &b.record;
    ra.key == rb.key
        && ra.owner == rb.owner
        && ra.lamports == rb.lamports
        && ra.executable == rb.executable
        && ra.rent_epoch == rb.rent_epoch
        && ra.write_version == rb.write_version
        && ra.signature == rb.signature
        && ra.state == rb.state
        && ra.flags == rb.flags
        && a.data == b.data
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publication::budget::ExtraBudgetCaps;
    use crate::publication::registry::{
        PublicationRegistry, PublicationRegistryConfig, RegisterManifest,
    };
    use solana_shm_accounts::publication::control::{current_euid, monotonic_now_ns};
    use solana_shm_accounts::publication::identity::{ManifestEntry, SourceRecord};
    use solana_shm_accounts::publication::layout::{
        Limits, PresencePolicy, SourceClass, CLOCK_SYSVAR_KEY, FORMAT_MAJOR, FORMAT_MINOR,
    };

    struct UnitTestDir(std::path::PathBuf);

    impl Drop for UnitTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_bank_manager(tag: &str, extra_caps: ExtraBudgetCaps) -> (BankManager, UnitTestDir) {
        let base_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../target/test-data/publication-v2");
        std::fs::create_dir_all(&base_root).expect("create test-data base dir");
        let base = base_root.join(format!(
            "lsb-bank-unit-{}-{}-{}",
            tag,
            std::process::id(),
            monotonic_now_ns().expect("mono")
        ));
        let source = SourceRecord {
            major: FORMAT_MAJOR,
            minor: FORMAT_MINOR,
            flags: 0,
            source_uuid: [0x33; 16],
            os_boot_id: [0x44; 16],
            genesis_hash: [0x55; 32],
            validator_identity: [0x66; 32],
            validator_git: [0x77; 20],
            plugin_git: [0x88; 20],
            build_manifest_hash: [0x99; 32],
            runtime_profile_hash: [0u8; 32],
            deployment_binding_hash: [0xaa; 32],
            source_start_mono_ns: 1,
        };
        let registry = PublicationRegistry::new(PublicationRegistryConfig {
            data_root: base.clone(),
            consumer_uid: current_euid(),
            source,
            configured_limits: Limits::hard_limits(),
            extra_caps,
        })
        .expect("registry");
        registry.observe_callback(99);
        let mut manifest = vec![
            ManifestEntry {
                key: [0x01; 32],
                roles: 1,
                max_data_len: 64,
                presence_policy: PresencePolicy::MustPresent,
                source_class: SourceClass::AmmState,
            },
            ManifestEntry {
                key: CLOCK_SYSVAR_KEY,
                roles: 1 << 13,
                max_data_len: 40,
                presence_policy: PresencePolicy::MustPresent,
                source_class: SourceClass::ProgramAndRuntime,
            },
        ];
        manifest.sort_by_key(|e| e.key);
        let bundle = registry
            .register_for_session(
                None,
                RegisterManifest {
                    request_id: 1,
                    expected_source_digest: registry.source_digest(),
                    previous_epoch: 0,
                    requested_limits: Limits::hard_limits(),
                    manifest,
                },
            )
            .expect("register");
        let mgr = BankManager::new(
            bundle.epoch,
            bundle.intake,
            DEFAULT_COMPLETION_DEADLINE_NS,
            DEFAULT_FENCE_DRAIN_DEADLINE_NS,
        );
        (mgr, UnitTestDir(base))
    }

    #[test]
    fn rooted_pending_loser_closure_retires_exact_descendants_and_keeps_ambiguous() {
        let (mut mgr, _dir) = test_bank_manager("closure", ExtraBudgetCaps::hard_caps());
        let t0: u64 = 1_000_000_000;

        // Pending loser L=(101, 1010) with BlockMeta hash [0x11; 32].
        mgr.on_created_bank(101, 1010, Some(100), 1, t0, t0)
            .expect("cb L");
        mgr.on_block_meta(
            BankMeta {
                slot: 101,
                bank_id: 1010,
                parent_slot: 100,
                last_blockhash: [0x11; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 10,
            },
            2,
            t0 + 10,
        )
        .expect("meta L");

        // Child D=(103, 1030) explicitly linked to L via (101, [0x11; 32]), with hash [0x33; 32].
        mgr.on_created_bank(103, 1030, Some(101), 3, t0 + 20, t0 + 20)
            .expect("cb D");
        mgr.on_block_meta(
            BankMeta {
                slot: 103,
                bank_id: 1030,
                parent_slot: 101,
                last_blockhash: [0x33; 32],
                parent_last_blockhash: [0x11; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 30,
            },
            4,
            t0 + 30,
        )
        .expect("meta D");

        // Grandchild G=(105, 1050) explicitly linked to D via (103, [0x33; 32]).
        mgr.on_created_bank(105, 1050, Some(103), 5, t0 + 40, t0 + 40)
            .expect("cb G");
        mgr.on_block_meta(
            BankMeta {
                slot: 105,
                bank_id: 1050,
                parent_slot: 103,
                last_blockhash: [0x55; 32],
                parent_last_blockhash: [0x33; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 50,
            },
            6,
            t0 + 50,
        )
        .expect("meta G");

        // Ambiguous bank U=(105, 1051) has ONLY CreatedBank(parent=103) without BlockMeta hash.
        // Slot 103 is NOT skipped, so U could descend from another bank at slot 103; must stay pending!
        mgr.on_created_bank(105, 1051, Some(103), 7, t0 + 60, t0 + 60)
            .expect("cb U");

        // Rooted W=(102, 1020) skips slot 101 (parent=100).
        mgr.on_rooted(102, 1020, Some(100), 8).expect("rooted W");

        assert!(mgr.is_retired((101, 1010)), "L must be retired");
        assert!(mgr.is_retired((103, 1030)), "D must be retired");
        assert!(
            mgr.is_retired((105, 1050)),
            "G must be retired via D's hash before D metadata is freed"
        );
        assert!(
            !mgr.is_retired((105, 1051)),
            "ambiguous U without BlockMeta at non-skipped parent slot 103 must NOT be retired"
        );
        assert_eq!(mgr.pending_count(), 1);
        assert!(!mgr.epoch().is_revoked());
    }

    #[test]
    fn retire_proven_closure_budget_exhaustion_is_atomic() {
        // Allow only 2 entries total: 1 for RootRecord(102), leaving 1 slot (not enough for 2 tombstones).
        let caps = ExtraBudgetCaps {
            root_retired_entries: 2,
            ..ExtraBudgetCaps::hard_caps()
        };
        let (mut mgr, _dir) = test_bank_manager("budget-atomic", caps);
        let t0: u64 = 2_000_000_000;

        mgr.on_created_bank(101, 1010, Some(100), 1, t0, t0)
            .expect("cb L");
        mgr.on_block_meta(
            BankMeta {
                slot: 101,
                bank_id: 1010,
                parent_slot: 100,
                last_blockhash: [0x11; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 10,
            },
            2,
            t0 + 10,
        )
        .expect("meta L");
        mgr.on_created_bank(103, 1030, Some(101), 3, t0 + 20, t0 + 20)
            .expect("cb D");
        mgr.on_block_meta(
            BankMeta {
                slot: 103,
                bank_id: 1030,
                parent_slot: 101,
                last_blockhash: [0x33; 32],
                parent_last_blockhash: [0x11; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 30,
            },
            4,
            t0 + 30,
        )
        .expect("meta D");

        let err = mgr
            .on_rooted(102, 1020, Some(100), 5)
            .expect_err("must fail with ResourceLimit when closure exceeds tombstone budget");
        assert!(matches!(
            err,
            PublicationError::Revoked {
                reason: Invalidation::ResourceLimit,
                ..
            }
        ));
        assert_eq!(
            mgr.epoch().fatal_reason(),
            Some(Invalidation::ResourceLimit)
        );
        // Neither bank was partially deleted or partially retired; reserved ticket was refunded.
        assert!(!mgr.is_retired((101, 1010)));
        assert!(!mgr.is_retired((103, 1030)));
        assert_eq!(mgr.pending_count(), 2);
        assert_eq!(mgr.epoch().budgets.root_retired_entries.used(), 1);
    }

    #[test]
    fn retire_proven_closure_revokes_if_protected_descendant_in_closure() {
        let (mut mgr, _dir) = test_bank_manager("protected", ExtraBudgetCaps::hard_caps());
        let t0: u64 = 3_000_000_000;

        mgr.on_created_bank(101, 1010, Some(100), 1, t0, t0)
            .expect("cb L");
        mgr.on_block_meta(
            BankMeta {
                slot: 101,
                bank_id: 1010,
                parent_slot: 100,
                last_blockhash: [0x11; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 10,
            },
            2,
            t0 + 10,
        )
        .expect("meta L");
        mgr.on_created_bank(103, 1030, Some(101), 3, t0 + 20, t0 + 20)
            .expect("cb D");
        mgr.on_block_meta(
            BankMeta {
                slot: 103,
                bank_id: 1030,
                parent_slot: 101,
                last_blockhash: [0x33; 32],
                parent_last_blockhash: [0x11; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 30,
            },
            4,
            t0 + 30,
        )
        .expect("meta D");
        // Mark descendant D=(103, 1030) as a protected normalization reference.
        mgr.mark_normalization_chain(&[(103, 1030)]);

        let err = mgr
            .on_rooted(102, 1020, Some(100), 5)
            .expect_err("protected descendant inside closure must revoke with ForkSuperseded");
        assert!(matches!(
            err,
            PublicationError::Revoked {
                reason: Invalidation::ForkSuperseded,
                ..
            }
        ));
        assert!(!mgr.is_retired((101, 1010)));
        assert!(!mgr.is_retired((103, 1030)));
    }

    #[test]
    fn confirmed_promotion_to_rooted_reuses_budget_ticket() {
        // Only 1 entry allowed in `root_retired_entries`: Confirmed(102) uses it, then Rooted(102)
        // must promote in-place without exhausting budget.
        let caps = ExtraBudgetCaps {
            root_retired_entries: 1,
            ..ExtraBudgetCaps::hard_caps()
        };
        let (mut mgr, _dir) = test_bank_manager("confirm-to-root", caps);
        mgr.on_confirmed(102, 1020, Some(100), 1)
            .expect("confirmed 102");
        assert_eq!(mgr.epoch().budgets.root_retired_entries.used(), 1);

        mgr.on_rooted(102, 1020, Some(100), 2)
            .expect("rooted 102 must reuse confirmed ticket");
        assert_eq!(mgr.epoch().budgets.root_retired_entries.used(), 1);
        assert!(!mgr.epoch().is_revoked());
        assert_eq!(mgr.root_for_slot(102).map(|r| r.bank_id), Some(1020));
    }

    fn insert_completed_unit_bank(
        mgr: &mut BankManager,
        slot: u64,
        bank_id: u64,
        parent_slot: u64,
        parent_bank_id: Option<u64>,
        last_blockhash: [u8; 32],
        parent_last_blockhash: [u8; 32],
        seq_base: u64,
        t0: u64,
    ) {
        let mut flags = 0u64;
        if parent_bank_id.is_some() {
            flags |= BANK_FLAG_PARENT_ID_PRESENT;
        }
        let bank = BankRecord {
            slot,
            bank_id,
            parent_slot,
            parent_bank_id: parent_bank_id.unwrap_or(0),
            flags,
            last_blockhash,
            parent_last_blockhash,
            bank_hash: [0u8; 32],
            footer_digest: [0u8; 32],
            created_seq: seq_base,
            processed_seq: seq_base + 2,
            blockmeta_seq: seq_base + 1,
            created_mono_ns: t0,
            processed_mono_ns: t0 + 30,
            blockmeta_mono_ns: t0 + 20,
        };
        let key_counts: Vec<KeyCountRecord> = mgr
            .epoch
            .manifest
            .iter()
            .map(|e| KeyCountRecord {
                key: e.key,
                admitted: 0,
                retained: 0,
                last_ingress_seq: 0,
                selected_write_version: 0,
            })
            .collect();
        let completion = CompletionRecord {
            kind: CompletionKind::DeltaProof,
            checks: COMPLETION_CHECKS_FULL,
            account_fence_seq: seq_base + 1,
            admitted_account_callbacks: 0,
            retained_account_callbacks: 0,
            signed_callbacks: 0,
            null_callbacks: 0,
            expected_transactions: 0,
            observed_transactions: 0,
            expected_entries: 0,
            observed_entries: 0,
            first_account_seq: 0,
            last_account_seq: 0,
            distinct_changed_keys: 0,
            duplicate_account_callbacks: 0,
            parent_publication_id: [0u8; 32],
            baseline_root_digest: [0u8; 32],
            key_counts_digest: [0u8; 32],
            account_events_digest: [0u8; 32],
            transactions_digest: [0u8; 32],
            entries_digest: [0u8; 32],
            delta_digest: [0u8; 32],
            blockmeta_digest: hash_blockmeta(&bank, 0, 0),
            processed_digest: hash_processed(&bank),
            footer_digest: [0u8; 32],
            normalization_path_digest: [0u8; 32],
            first_account_mono_ns: 0,
            last_account_mono_ns: 0,
            seal_mono_ns: t0 + 40,
            error_code: 0,
            flags: 0,
        };
        let delta = CompletedDelta {
            bank,
            completion,
            key_counts,
            delta_accounts: Vec::new(),
            executed_transaction_count: 0,
            entries_count: 0,
            seal_mono_ns: t0 + 40,
            _delta_ticket: mgr.epoch.budgets.retained_delta_bytes.reserve(1).expect("dt"),
            _meta_ticket: mgr.epoch.budgets.metadata_index_bytes.reserve(1).expect("mt"),
        };
        mgr.sealed_banks.insert((slot, bank_id));
        if let Some(pbid) = parent_bank_id {
            mgr.lineage_parents.insert((slot, bank_id), (parent_slot, pbid));
        }
        mgr.completed.insert((slot, bank_id), delta);
    }

    #[test]
    fn rw2_p0_02_completed_children_of_excludes_child_ruled_out_by_confirmed_none_edge() {
        let (mut mgr, _dir) = test_bank_manager("p002-completed-child", ExtraBudgetCaps::hard_caps());
        let t0: u64 = 4_000_000_000;

        // Complete and publish H=(100, 1000) (parent 99 <= activation 99).
        insert_completed_unit_bank(&mut mgr, 100, 1000, 99, None, [0xaa; 32], [0x99; 32], 10, t0);
        mgr.mark_published_bank((100, 1000));

        // L=(101, 1010) completes BEFORE W=(102, 1020)'s Confirmed edge is provable.
        insert_completed_unit_bank(
            &mut mgr,
            101,
            1010,
            100,
            Some(1000),
            [0x11; 32],
            [0xaa; 32],
            20,
            t0 + 100,
        );
        assert_eq!(mgr.completed_children_of((100, 1000)), vec![(101, 1010)]);

        // Confirmed(102, None, 1020) arrives before W's BlockMeta -> not yet provable.
        mgr.on_confirmed(102, 1020, None, 30)
            .expect("confirmed W None");
        assert_eq!(mgr.completed_children_of((100, 1000)), vec![(101, 1010)]);

        // Now W's BlockMeta arrives (parent=100, parent_hash=[0xaa; 32]), even while W is still pending!
        mgr.on_block_meta(
            BankMeta {
                slot: 102,
                bank_id: 1020,
                parent_slot: 100,
                last_blockhash: [0x22; 32],
                parent_last_blockhash: [0xaa; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 200,
            },
            31,
            t0 + 200,
        )
        .expect("blockmeta W");

        // Confirmed edge (100, 1000) -> (102, 1020) is now validated: L must be retired and
        // excluded from completed_children_of((100, 1000)).
        assert!(mgr.is_retired((101, 1010)));
        assert!(mgr.completed_children_of((100, 1000)).is_empty());

        // Defense-in-depth check: even if a completed child remained in `self.completed` at a
        // skipped slot, `completed_children_of` must still exclude it via `is_abandoned_by_confirmed`.
        insert_completed_unit_bank(
            &mut mgr,
            101,
            1011,
            100,
            Some(1000),
            [0x12; 32],
            [0xaa; 32],
            40,
            t0 + 300,
        );
        assert!(
            mgr.completed_children_of((100, 1000)).is_empty(),
            "completed_children_of must exclude any child ruled out by a validated Confirmed edge"
        );
    }

    #[test]
    fn rw2_p1_01_confirmed_to_rooted_preserves_validated_parent_and_rejects_contradiction() {
        let (mut mgr, _dir) = test_bank_manager("p101-conf-root", ExtraBudgetCaps::hard_caps());
        let t0: u64 = 5_000_000_000;

        insert_completed_unit_bank(&mut mgr, 100, 1000, 99, None, [0xaa; 32], [0x99; 32], 10, t0);
        mgr.mark_published_bank((100, 1000));

        // Confirmed(102, 1020, None) + BlockMeta(parent=100, hash=[0xaa; 32]) validates (100, 1000).
        mgr.on_confirmed(102, 1020, None, 20)
            .expect("confirmed 102 None");
        mgr.on_block_meta(
            BankMeta {
                slot: 102,
                bank_id: 1020,
                parent_slot: 100,
                last_blockhash: [0x22; 32],
                parent_last_blockhash: [0xaa; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 100,
            },
            21,
            t0 + 100,
        )
        .expect("blockmeta 102");
        assert_eq!(
            mgr.confirmed.get(&102).and_then(|c| c.validated_parent),
            Some((100, 1000))
        );

        // Promote Confirmed -> Rooted(None): validated_parent AND parent_slot=Some(100) preserved!
        mgr.on_rooted(102, 1020, None, 22).expect("rooted 102 None");
        let root = mgr.root_for_slot(102).expect("root 102");
        assert_eq!(root.parent_slot, Some(100));
        assert_eq!(root.validated_parent, Some((100, 1000)));
        assert!(!mgr.confirmed.contains_key(&102));

        // Contradictory second Rooted(Some(101)) must fail closed against preserved validated_parent.
        let err = mgr
            .on_rooted(102, 1020, Some(101), 23)
            .expect_err("contradicting rooted parent must fail");
        assert!(matches!(
            err,
            PublicationError::Revoked {
                reason: Invalidation::ForkUnproven,
                ..
            }
        ));
    }

    #[test]
    fn rev_rw3_streaming_account_events_digest_matches_reference_codec() {
        use solana_shm_accounts::publication::codec::compute_account_events_digest;

        // 1. Empty stream.
        let empty: Vec<(u64, u64, OwnedAccountRecord)> = Vec::new();
        let ref_empty = compute_account_events_digest(&empty).expect("ref empty");
        let stream_empty =
            compute_account_events_digest_streaming(std::iter::empty()).expect("stream empty");
        assert_eq!(stream_empty, ref_empty);

        // 2. Multi-key stream with same-version duplicate callbacks sharing one Arc payload.
        let rec_a = Arc::new(
            build_committed_account_record(OwnedAccount {
                slot: 101,
                bank_id: 1010,
                key: [0x11; 32],
                owner: [0x22; 32],
                lamports: 999,
                executable: false,
                rent_epoch: 12,
                data: vec![0xab; 4096],
                write_version: 77,
                signature: Some([0x33; 64]),
                ingress_seq: 10,
                callback_mono_ns: 1_000,
            })
            .expect("build a")
            .owned,
        );
        let rec_b = Arc::new(
            build_committed_account_record(OwnedAccount {
                slot: 101,
                bank_id: 1010,
                key: [0x44; 32],
                owner: [0x55; 32],
                lamports: 0,
                executable: false,
                rent_epoch: 0,
                data: Vec::new(),
                write_version: 88,
                signature: None,
                ingress_seq: 12,
                callback_mono_ns: 1_200,
            })
            .expect("build b")
            .owned,
        );
        let retained_events = [
            (10u64, 1_000u64, Arc::clone(&rec_a)),
            (11u64, 1_100u64, Arc::clone(&rec_a)), // same-version duplicate callback
            (12u64, 1_200u64, Arc::clone(&rec_b)),
            (15u64, 1_500u64, Arc::clone(&rec_a)), // another duplicate callback
        ];
        let owned_tuples: Vec<(u64, u64, OwnedAccountRecord)> = retained_events
            .iter()
            .map(|(seq, mono, arc)| {
                let mut rec = (**arc).clone();
                rec.record.covered_observed_seq = *seq;
                (*seq, *mono, rec)
            })
            .collect();
        let ref_digest = compute_account_events_digest(&owned_tuples).expect("ref digest");
        let stream_digest = compute_account_events_digest_streaming(
            retained_events
                .iter()
                .map(|(seq, mono, arc)| (*seq, *mono, arc.as_ref())),
        )
        .expect("stream digest");
        assert_eq!(stream_digest, ref_digest);
    }
}
