//! Strict finalized JSON-RPC baseline verification and parent-chain normalization to
//! `BootstrapRoot` (§2.1.4, §2.1.8, §2.2.2, §2.3.1).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use base64::Engine as _;
use solana_shm_accounts::publication::codec::{
    compute_baselines_digest_refs, CompletionFacts, EpochKey, PublicationInputs,
    VerifiedAccountEncoding, VerifiedCompletion, VerifiedEpochBaselines, VerifiedPublication,
};
use solana_shm_accounts::publication::control::monotonic_now_ns;
use solana_shm_accounts::publication::identity::{
    raw_sha256, AccountRecord, ManifestEntry, OwnedAccountRecord, OwnedBaselineBatch, PathProof,
    SourceRecord, EMPTY_DATA_SHA256,
};
use solana_shm_accounts::publication::layout::{
    align4096, AccountSourceKind, AccountState, CompletionKind, PresencePolicy,
    ACCOUNT_FLAG_BASELINE_PAIR, BANK_FLAG_PARENT_ID_PRESENT, COVERAGE_FLAG_FULL_MANIFEST_PRE_DROP,
};
use solana_shm_accounts::publication::{Invalidation, IpcErrorCode, PublicationError};

use crate::publication::ancestry::SourceAncestryLedger;
use crate::publication::bank::{BankKey, BankManager};
use crate::publication::budget::{
    account_payload_charge, vec_capacity_charge, BudgetTicket, FIXED_ENTRY_OVERHEAD_BYTES,
};
use crate::publication::protocol::{invalidation_for_pub_err, map_pub_err_to_ipc, BaselineBatch};
use crate::publication::registry::ActiveEpoch;

const MAX_JSON_NESTING_DEPTH: usize = 32;

#[derive(Debug)]
struct StoredBaselineBatch {
    batch: OwnedBaselineBatch,
    context_slot: u64,
    resolved_bank_id: u64,
    first_key_index: usize,
    decoded_accounts: Vec<OwnedAccountRecord>,
    // Tickets drop LAST, after payload vectors are freed (P1-07).
    _decoded_ticket: BudgetTicket,
    _raw_ticket: BudgetTicket,
}

/// Shared immutable verified account certificate paired with its owning RAII budget ticket (C3).
///
/// Drop order invariant (P1-07 / sol-review #6): `encoding` drops BEFORE `_ticket`, so
/// `retained_delta_bytes` is refunded strictly after the last `Arc` owner frees the payload.
#[derive(Debug)]
pub struct BudgetedAccountEncoding {
    encoding: VerifiedAccountEncoding,
    _ticket: BudgetTicket,
}

impl BudgetedAccountEncoding {
    /// Reserves `retained_delta_bytes` before allocating/verifying an owned copy of `data`,
    /// binding the resulting immutable [`VerifiedAccountEncoding`] to `epoch_key` and `manifest_entry`.
    pub fn from_borrowed_data(
        epoch: &ActiveEpoch,
        epoch_key: EpochKey,
        manifest_entry: &ManifestEntry,
        record: AccountRecord,
        data: &[u8],
    ) -> Result<Arc<Self>, PublicationError> {
        let len = data.len();
        let overhead =
            (std::mem::size_of::<Self>() as u64).saturating_add(FIXED_ENTRY_OVERHEAD_BYTES);
        let initial_charge = vec_capacity_charge(len, overhead)?;
        let mut ticket = epoch.budgets.retained_delta_bytes.reserve(initial_charge)?;
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(len)
            .map_err(|_| PublicationError::ResourceLimit {
                resource: "retained_delta_bytes",
                current: initial_charge,
                limit: epoch.budgets.retained_delta_bytes.limit(),
            })?;
        owned.extend_from_slice(data);
        let actual_charge = vec_capacity_charge(owned.capacity(), overhead)?;
        if actual_charge > ticket.amount() {
            ticket.grow(actual_charge - ticket.amount())?;
        }
        let encoding = VerifiedAccountEncoding::verify(
            epoch_key,
            manifest_entry,
            &epoch.limits,
            record,
            owned,
        )?;
        Ok(Arc::new(Self {
            encoding,
            _ticket: ticket,
        }))
    }

    #[must_use]
    pub const fn encoding(&self) -> &VerifiedAccountEncoding {
        &self.encoding
    }
}

/// Epoch-frozen verified baseline batches paired with their RAII budget tickets (C2 / P1-07).
///
/// Drop order invariant: `verified` (which owns all raw request/response `Vec<u8>` buffers)
/// drops BEFORE `_metadata_ticket` and `_raw_tickets`.
#[derive(Debug)]
struct FrozenEpochBaselines {
    verified: VerifiedEpochBaselines,
    expected_digest: [u8; 32],
    _metadata_ticket: BudgetTicket,
    _raw_tickets: Vec<BudgetTicket>,
}

/// Accumulates and verifies finalized RPC baseline batches for one coverage epoch, then
/// normalizes per-key `(B_i, F]` along the verified parent chain into a `BootstrapRoot`.
#[derive(Debug, Default)]
pub struct BaselineStore {
    batches: Vec<StoredBaselineBatch>,
    next_key_index: u32,
    frozen: Option<FrozenEpochBaselines>,
}

/// Diagnostic timestamps and sizing metadata captured during
/// [`BaselineStore::build_bootstrap_publication`] when `diagnostic_timing` is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootstrapBuildTimings {
    pub slot: u64,
    pub bank_id: u64,
    pub changed_keys: u64,
    pub changed_data_bytes: u64,
    pub scratch_est_bytes: u64,
    pub t_completion_verified: Option<u64>,
    pub t_encoded: Option<u64>,
}

/// Normalized bootstrap output returned by [`BaselineStore::build_bootstrap_publication`].
///
/// Drop order invariant (N1-10): `verified` (which owns both the encoded generation file bytes
/// and its decoded `ValidatedPage`) MUST be declared BEFORE `bootstrap_scratch_ticket` so
/// `publisher_scratch_bytes` is refunded strictly after the encoded file and `ValidatedPage`
/// are dropped following file write and publish.
pub struct NormalizedBootstrap {
    pub anchor_key: BankKey,
    pub full_chain: Vec<BankKey>,
    pub epoch_key: EpochKey,
    pub expected_baseline_digest: [u8; 32],
    pub verified: VerifiedPublication,
    pub accounts: Vec<Arc<BudgetedAccountEncoding>>,
    pub head_vec_ticket: BudgetTicket,
    pub baseline_meta_ticket: BudgetTicket,
    pub bootstrap_scratch_ticket: BudgetTicket,
    pub timing: Option<BootstrapBuildTimings>,
}

impl BaselineStore {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            batches: Vec::new(),
            next_key_index: 0,
            frozen: None,
        }
    }

    /// Freezes all verified baseline batches into an immutable epoch-owned
    /// [`VerifiedEpochBaselines`] after `BootstrapRoot` publication succeeds (C2 / P1-07).
    ///
    /// Moves raw request/response `Vec<u8>` owners and their `_raw_ticket`s without cloning `Q`,
    /// releases decoded baseline accounts and refunds their retained budget, and attaches the
    /// pre-reserved `metadata_ticket` for the canonical baseline metadata table.
    pub fn freeze_after_bootstrap(
        &mut self,
        epoch_key: EpochKey,
        epoch: &ActiveEpoch,
        expected_baseline_digest: [u8; 32],
        mut metadata_ticket: BudgetTicket,
    ) -> Result<(), PublicationError> {
        if self.frozen.is_some() {
            return Ok(());
        }
        let stored = std::mem::take(&mut self.batches);
        let mut raw_batches = Vec::with_capacity(stored.len());
        let mut raw_tickets = Vec::with_capacity(stored.len());
        for mut item in stored {
            item.decoded_accounts.clear();
            item.decoded_accounts.shrink_to_fit();
            drop(item.decoded_accounts);
            drop(item._decoded_ticket);
            raw_batches.push(item.batch);
            raw_tickets.push(item._raw_ticket);
        }
        let manifest_key_count = u32::try_from(epoch.manifest.len()).map_err(|_| {
            PublicationError::ArithmeticOverflow {
                context: "baseline_freeze_manifest_len",
            }
        })?;
        let verified = VerifiedEpochBaselines::verify(
            epoch_key,
            manifest_key_count,
            &epoch.limits,
            raw_batches,
        )?;
        if verified.baseline_digest() != expected_baseline_digest {
            return Err(PublicationError::DigestMismatch {
                section: "baselines",
            });
        }
        let exact_meta = verified
            .metadata_bytes_charge()
            .saturating_add(
                (raw_tickets.capacity() as u64)
                    .saturating_mul(std::mem::size_of::<BudgetTicket>() as u64),
            )
            .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES);
        if exact_meta > metadata_ticket.amount() {
            metadata_ticket.grow(exact_meta - metadata_ticket.amount())?;
        } else if metadata_ticket.amount() > exact_meta {
            metadata_ticket.shrink(metadata_ticket.amount() - exact_meta);
        }
        self.frozen = Some(FrozenEpochBaselines {
            verified,
            expected_digest: expected_baseline_digest,
            _metadata_ticket: metadata_ticket,
            _raw_tickets: raw_tickets,
        });
        Ok(())
    }

    /// Returns the frozen epoch baselines certificate and independent expected digest once
    /// `BootstrapRoot` has succeeded.
    #[must_use]
    pub fn frozen_baselines(&self) -> Option<(&VerifiedEpochBaselines, [u8; 32])> {
        self.frozen
            .as_ref()
            .map(|f| (&f.verified, f.expected_digest))
    }

    /// Returns total byte cost of baseline batches for Descendant / Bootstrap scratch accounting.
    pub fn raw_batches_charge(&self) -> Result<u64, PublicationError> {
        if let Some(ref frozen) = self.frozen {
            let overhead = (frozen.verified.batch_count() as u64)
                .checked_mul(128 + FIXED_ENTRY_OVERHEAD_BYTES)
                .ok_or(PublicationError::ArithmeticOverflow {
                    context: "raw_batches_charge",
                })?;
            return frozen
                .verified
                .total_raw_bytes()
                .checked_add(overhead)
                .ok_or(PublicationError::ArithmeticOverflow {
                    context: "raw_batches_charge",
                });
        }
        self.batches.iter().try_fold(0u64, |sum, b| {
            let item = (b.batch.raw_request.len() as u64)
                .checked_add(b.batch.raw_response.len() as u64)
                .and_then(|v| v.checked_add(128 + FIXED_ENTRY_OVERHEAD_BYTES))
                .ok_or(PublicationError::ArithmeticOverflow {
                    context: "raw_batches_charge",
                })?;
            sum.checked_add(item)
                .ok_or(PublicationError::ArithmeticOverflow {
                    context: "raw_batches_charge",
                })
        })
    }

    /// Returns `(batch_count, baselines_digest)` for all currently submitted batches without
    /// cloning raw JSON payloads.
    pub fn submitted_summary(&self) -> Result<(u32, [u8; 32]), (IpcErrorCode, String)> {
        if let Some(ref frozen) = self.frozen {
            let count = u32::try_from(frozen.verified.batch_count()).map_err(|_| {
                (
                    IpcErrorCode::InvalidRequest,
                    "baseline batch count overflow".to_owned(),
                )
            })?;
            return Ok((count, frozen.expected_digest));
        }
        if self.batches.is_empty() {
            return Err((
                IpcErrorCode::NotReady,
                "no baseline batches submitted yet".to_owned(),
            ));
        }
        let refs: Vec<&OwnedBaselineBatch> = self.batches.iter().map(|b| &b.batch).collect();
        let digest = compute_baselines_digest_refs(&refs)
            .map_err(|e| (IpcErrorCode::InvalidRequest, e.to_string()))?;
        let count = u32::try_from(self.batches.len()).map_err(|_| {
            (
                IpcErrorCode::InvalidRequest,
                "baseline batch count overflow".to_owned(),
            )
        })?;
        Ok((count, digest))
    }

    /// Independently verifies a submitted baseline batch (strict JSON, duplicate keys, canonical
    /// base64, lamports/owner/anchor checks) before ACKing (§2.2.2 / §2.3.1).
    pub fn submit_batch(
        &mut self,
        epoch: &ActiveEpoch,
        bank_mgr: &mut BankManager,
        batch: BaselineBatch,
        raw_ticket: BudgetTicket,
    ) -> Result<(u64, [u8; 32]), (IpcErrorCode, String)> {
        if epoch.is_revoked() {
            let reason = epoch.fatal_reason().unwrap_or(Invalidation::SourceChanged);
            return Err((
                IpcErrorCode::from(reason),
                "epoch already revoked".to_owned(),
            ));
        }
        if batch.ack_digest != epoch.coverage.ack_digest {
            epoch.invalidate_with_cause(
                Invalidation::CoverageChanged,
                "baseline_ack_digest_mismatch",
            );
            return Err((
                IpcErrorCode::CoverageChanged,
                "baseline ack_digest does not match active coverage".to_owned(),
            ));
        }

        let rec = batch.record;
        let expected_batch_id = self.batches.len() as u64;
        if rec.batch_id != expected_batch_id {
            epoch.invalidate_with_cause(Invalidation::SourceGap, "baseline_batch_id_out_of_order");
            return Err((
                IpcErrorCode::InvalidRequest,
                format!(
                    "expected baseline batch_id {expected_batch_id}, got {}",
                    rec.batch_id
                ),
            ));
        }
        if rec.request_offset != 0 || rec.response_offset != 0 {
            epoch.invalidate_with_cause(Invalidation::SourceGap, "baseline_nonzero_submit_offsets");
            return Err((
                IpcErrorCode::InvalidRequest,
                "baseline offsets must be zero on submit".to_owned(),
            ));
        }
        if rec.first_key_index != self.next_key_index || rec.key_count == 0 {
            epoch.invalidate_with_cause(
                Invalidation::SourceGap,
                "baseline_key_slice_non_contiguous_or_empty",
            );
            return Err((
                IpcErrorCode::InvalidRequest,
                "baseline key slice must be contiguous and non-empty".to_owned(),
            ));
        }
        let end_key_index = rec
            .first_key_index
            .checked_add(rec.key_count)
            .ok_or_else(|| {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "baseline_key_range_overflow",
                );
                (
                    IpcErrorCode::InvalidRequest,
                    "baseline key range overflow".to_owned(),
                )
            })?;
        if (end_key_index as usize) > epoch.manifest.len() {
            epoch.invalidate_with_cause(
                Invalidation::SourceGap,
                "baseline_key_range_exceeds_manifest",
            );
            return Err((
                IpcErrorCode::OutsideManifest,
                "baseline key range exceeds manifest length".to_owned(),
            ));
        }
        if batch.raw_request.is_empty() || batch.raw_response.is_empty() {
            epoch.invalidate_with_cause(Invalidation::SourceGap, "baseline_empty_raw_payload");
            return Err((
                IpcErrorCode::InvalidRequest,
                "baseline raw request and response must be non-empty".to_owned(),
            ));
        }
        if rec.request_len != batch.raw_request.len() as u64
            || rec.response_len != batch.raw_response.len() as u64
        {
            epoch.invalidate_with_cause(Invalidation::SourceGap, "baseline_raw_length_mismatch");
            return Err((
                IpcErrorCode::InvalidRequest,
                "baseline raw byte length mismatch".to_owned(),
            ));
        }
        let calc_req_sha = raw_sha256(&batch.raw_request);
        let calc_resp_sha = raw_sha256(&batch.raw_response);
        if rec.request_sha256 != calc_req_sha || rec.response_sha256 != calc_resp_sha {
            epoch.invalidate_with_cause(Invalidation::SourceGap, "baseline_raw_sha256_mismatch");
            return Err((
                IpcErrorCode::InvalidRequest,
                "baseline raw sha256 mismatch".to_owned(),
            ));
        }
        if rec.context_slot <= epoch.activation_slot_exclusive {
            epoch.invalidate_with_cause(
                Invalidation::CoverageChanged,
                "baseline_context_slot_not_after_activation",
            );
            return Err((
                IpcErrorCode::InvalidRequest,
                "baseline context_slot must be > activation_slot_exclusive".to_owned(),
            ));
        }

        // Verify unique Rooted+BlockMeta anchor at context_slot in the same source.
        let Some(root) = bank_mgr.root_for_slot(rec.context_slot) else {
            epoch.invalidate_with_cause(
                Invalidation::ForkUnproven,
                "baseline_context_slot_not_rooted",
            );
            return Err((
                IpcErrorCode::ForkUnproven,
                format!(
                    "baseline context_slot {} has no rooted anchor in this source",
                    rec.context_slot
                ),
            ));
        };
        if root.bank_id != rec.resolved_bank_id
            || bank_mgr
                .completed((rec.context_slot, rec.resolved_bank_id))
                .is_none()
        {
            epoch.invalidate_with_cause(
                Invalidation::ForkUnproven,
                "baseline_resolved_bank_id_mismatch",
            );
            return Err((
                IpcErrorCode::ForkUnproven,
                "baseline resolved_bank_id does not match unique completed rooted anchor"
                    .to_owned(),
            ));
        }

        // Charge decode scratch BEFORE parsing JSON payloads (covers JSON Value tree + base64
        // decode buffers simultaneously live with raw bytes; P1-07 / §2.1.6 / sol-review #1).
        let scratch_need = (batch.raw_request.len() as u64)
            .checked_add(batch.raw_response.len() as u64)
            .and_then(|v| v.checked_mul(3))
            .and_then(|v| v.checked_add(FIXED_ENTRY_OVERHEAD_BYTES * 8))
            .ok_or_else(|| {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "baseline_decode_scratch_overflow",
                );
                (
                    IpcErrorCode::ResourceLimit,
                    "baseline decode scratch overflow".to_owned(),
                )
            })?;
        let _scratch_ticket = epoch
            .budgets
            .publisher_scratch_bytes
            .reserve(scratch_need)
            .map_err(|_| {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "baseline_decode_scratch_budget_exhausted",
                );
                (
                    IpcErrorCode::ResourceLimit,
                    "publisher scratch budget exhausted during baseline JSON decode".to_owned(),
                )
            })?;

        let manifest_slice = &epoch.manifest[rec.first_key_index as usize..end_key_index as usize];
        let decoded_accounts = parse_and_validate_rpc_batch(
            &batch.raw_request,
            &batch.raw_response,
            manifest_slice,
            rec.context_slot,
            rec.resolved_bank_id,
            epoch.activation_slot_exclusive,
            epoch.limits.account_data_bytes,
        )
        .map_err(|(code, msg)| {
            let reason = if code == IpcErrorCode::ResourceLimit {
                Invalidation::ResourceLimit
            } else {
                Invalidation::SourceConflict
            };
            epoch.invalidate_with_cause(reason, "baseline_parse_and_validate_rpc_batch");
            (code, msg)
        })?;

        // Reserve a dedicated long-lived retention ticket for decoded_accounts distinct from
        // `_raw_ticket`, since raw and decoded accounts have separate lifetimes (P1-07).
        let decoded_charge = decoded_accounts
            .iter()
            .try_fold(FIXED_ENTRY_OVERHEAD_BYTES, |sum, acc| {
                vec_capacity_charge(
                    acc.data.capacity(),
                    (std::mem::size_of::<OwnedAccountRecord>() as u64)
                        .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES),
                )
                .and_then(|c| {
                    sum.checked_add(c)
                        .ok_or(PublicationError::ArithmeticOverflow {
                            context: "baseline_decoded_charge",
                        })
                })
            })
            .map_err(|_| {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "baseline_decoded_retention_overflow",
                );
                (
                    IpcErrorCode::ResourceLimit,
                    "baseline decoded retention overflow".to_owned(),
                )
            })?;
        let decoded_ticket = epoch
            .budgets
            .retained_delta_bytes
            .reserve(decoded_charge)
            .map_err(|_| {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "baseline_decoded_retained_budget_exhausted",
                );
                (
                    IpcErrorCode::ResourceLimit,
                    "retained_delta_bytes exhausted by decoded baseline accounts".to_owned(),
                )
            })?;

        bank_mgr.mark_baseline_anchor((rec.context_slot, rec.resolved_bank_id));

        self.batches.push(StoredBaselineBatch {
            batch: OwnedBaselineBatch {
                record: rec,
                raw_request: batch.raw_request,
                raw_response: batch.raw_response,
            },
            context_slot: rec.context_slot,
            resolved_bank_id: rec.resolved_bank_id,
            first_key_index: rec.first_key_index as usize,
            decoded_accounts,
            _decoded_ticket: decoded_ticket,
            _raw_ticket: raw_ticket,
        });
        self.next_key_index = end_key_index;

        Ok((rec.batch_id, calc_resp_sha))
    }

    /// Normalizes all submitted baseline batches to the latest completely observed Rooted
    /// common descendant `F` (`F.slot >= max(B_i)`) and builds a U1 [`VerifiedPublication`] (§2.3.1).
    #[allow(clippy::too_many_arguments)]
    pub fn build_bootstrap_publication(
        &self,
        epoch: &ActiveEpoch,
        source: SourceRecord,
        bank_mgr: &BankManager,
        ancestry_ledger: &SourceAncestryLedger,
        expected_batch_count: u32,
        expected_baseline_digest: [u8; 32],
        now_mono_ns: u64,
        publish_ingress_high_seq: u64,
        collect_timing: bool,
    ) -> Result<NormalizedBootstrap, (IpcErrorCode, String)> {
        if epoch.is_revoked() {
            let reason = epoch.fatal_reason().unwrap_or(Invalidation::SourceChanged);
            return Err((
                IpcErrorCode::from(reason),
                "epoch already revoked".to_owned(),
            ));
        }
        if self.batches.is_empty()
            || (self.batches.len() as u32) != expected_batch_count
            || (self.next_key_index as usize) != epoch.manifest.len()
        {
            epoch.invalidate_with_cause(
                Invalidation::SourceGap,
                "bootstrap_incomplete_baseline_batches",
            );
            return Err((
                IpcErrorCode::InvalidRequest,
                "submitted baseline batches do not cover full manifest".to_owned(),
            ));
        }

        let batch_refs: Vec<&OwnedBaselineBatch> = self.batches.iter().map(|b| &b.batch).collect();
        let calc_digest = compute_baselines_digest_refs(&batch_refs).map_err(|e| {
            epoch.invalidate_with_cause(
                Invalidation::SourceGap,
                "bootstrap_compute_baselines_digest",
            );
            (IpcErrorCode::InvalidRequest, e.to_string())
        })?;
        if calc_digest != expected_baseline_digest {
            epoch.invalidate_with_cause(
                Invalidation::SourceConflict,
                "bootstrap_baseline_digest_mismatch",
            );
            return Err((
                IpcErrorCode::InvalidRequest,
                "baseline_digest mismatch on FinishBaseline".to_owned(),
            ));
        }

        let Some(earliest_b) = self.batches.iter().map(|b| b.context_slot).min() else {
            return Err((
                IpcErrorCode::InvalidRequest,
                "no baseline batches".to_owned(),
            ));
        };
        let Some(max_b) = self.batches.iter().map(|b| b.context_slot).max() else {
            return Err((
                IpcErrorCode::InvalidRequest,
                "no baseline batches".to_owned(),
            ));
        };

        let required_anchors: BTreeMap<u64, u64> = self
            .batches
            .iter()
            .map(|b| (b.context_slot, b.resolved_bank_id))
            .collect();

        // Find the latest Rooted + completed bank F with F.slot >= max(B_i) whose actual
        // parent chain passes through every baseline anchor (B_i, resolved_bank_id).
        let mut chosen: Option<(BankKey, Vec<BankKey>, Vec<BankKey>)> = None;
        for (&root_slot, root) in bank_mgr.roots().iter().rev() {
            if root_slot < max_b {
                break;
            }
            let f_key = (root_slot, root.bank_id);
            if bank_mgr.completed(f_key).is_none() {
                continue;
            }
            if let Some((full_chain, path_chain)) =
                resolve_ancestor_chains(bank_mgr, f_key, earliest_b, &required_anchors)
            {
                chosen = Some((f_key, full_chain, path_chain));
                break;
            }
        }

        let Some((f_key, full_chain, path_chain)) = chosen else {
            // NotReady does NOT invalidate the active epoch (§2.2.2).
            return Err((
                IpcErrorCode::NotReady,
                "common rooted completed descendant F not yet available".to_owned(),
            ));
        };

        let Some(f_delta) = bank_mgr.completed(f_key) else {
            return Err((
                IpcErrorCode::NotReady,
                "anchor delta disappeared before normalization".to_owned(),
            ));
        };

        // Pre-charge ALL simultaneously live copies for BootstrapRoot construction, encoding,
        // and re-decode inside VerifiedPublication::verify (P1-07):
        //   - normalized accounts (kept for PublishedHeadState via accounts_ticket + input copy + decoded ValidatedPage copy)
        //   - owned baseline batches (input copy + decoded ValidatedPage copy)
        //   - PathProof nodes (input copy + decoded ValidatedPage copy)
        //   - encoded 4096-aligned generation file bytes
        let baselines_bytes = self.raw_batches_charge().map_err(|_| {
            epoch.invalidate_with_cause(
                Invalidation::ResourceLimit,
                "bootstrap_baseline_bytes_overflow",
            );
            (
                IpcErrorCode::ResourceLimit,
                "baseline bytes charge overflow".to_owned(),
            )
        })?;
        let mut path_proof_bytes = FIXED_ENTRY_OVERHEAD_BYTES;
        for &node_key in &path_chain {
            let Some(delta) = bank_mgr.completed(node_key) else {
                epoch.invalidate_with_cause(
                    Invalidation::ForkUnproven,
                    "bootstrap_missing_path_node_sizing",
                );
                return Err((
                    IpcErrorCode::ForkUnproven,
                    "missing path node during PathProof sizing".to_owned(),
                ));
            };
            let kc_bytes = (delta.key_counts.len() as u64).saturating_mul(64);
            let da_bytes = delta
                .delta_accounts
                .iter()
                .try_fold(0u64, |sum, a| {
                    account_payload_charge(a.data.len()).and_then(|c| {
                        sum.checked_add(c)
                            .ok_or(PublicationError::ArithmeticOverflow {
                                context: "path_proof_delta_bytes",
                            })
                    })
                })
                .map_err(|_| {
                    epoch.invalidate_with_cause(
                        Invalidation::ResourceLimit,
                        "bootstrap_path_proof_delta_overflow",
                    );
                    (
                        IpcErrorCode::ResourceLimit,
                        "path proof size overflow".to_owned(),
                    )
                })?;
            path_proof_bytes = path_proof_bytes
                .checked_add(768 + kc_bytes)
                .and_then(|v| v.checked_add(da_bytes))
                .ok_or_else(|| {
                    epoch.invalidate_with_cause(
                        Invalidation::ResourceLimit,
                        "bootstrap_path_proof_total_overflow",
                    );
                    (
                        IpcErrorCode::ResourceLimit,
                        "path proof size overflow".to_owned(),
                    )
                })?;
        }

        // First compute exact normalized accounts bytes before cloning for inputs.
        let n = epoch.manifest.len();
        let mut est_accounts_bytes = FIXED_ENTRY_OVERHEAD_BYTES;
        for batch in &self.batches {
            for acc in &batch.decoded_accounts {
                est_accounts_bytes = est_accounts_bytes
                    .saturating_add(account_payload_charge(acc.data.len()).unwrap_or(u64::MAX));
            }
        }
        // Account for any larger delta replacement along path_chain.
        est_accounts_bytes = est_accounts_bytes.saturating_add(path_proof_bytes);
        let fixed_tables = 2048u64
            .saturating_add((n as u64).saturating_mul(64 + 256 + 64))
            .saturating_add((self.batches.len() as u64).saturating_mul(128));
        let raw_file_est = fixed_tables
            .checked_add(est_accounts_bytes)
            .and_then(|v| v.checked_add(baselines_bytes))
            .and_then(|v| v.checked_add(path_proof_bytes))
            .ok_or_else(|| {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "bootstrap_file_size_overflow",
                );
                (
                    IpcErrorCode::ResourceLimit,
                    "bootstrap file size estimate overflow".to_owned(),
                )
            })?;
        let encoded_file_est = align4096(raw_file_est).map_err(|_| {
            epoch.invalidate_with_cause(
                Invalidation::ResourceLimit,
                "bootstrap_aligned_file_size_overflow",
            );
            (
                IpcErrorCode::ResourceLimit,
                "bootstrap aligned file size overflow".to_owned(),
            )
        })?;
        // Simultaneously live during VerifiedPublication::verify:
        //   inputs (accounts + baselines + path_proof)
        //   + encoded bytes (encoded_file_est)
        //   + ValidatedPage re-decode (accounts + baselines + path_proof)
        //   + working copy while building normalized_accounts
        let live_copies_bytes = est_accounts_bytes
            .checked_add(baselines_bytes)
            .and_then(|v| v.checked_add(path_proof_bytes))
            .and_then(|v| v.checked_mul(2))
            .and_then(|v| v.checked_add(encoded_file_est))
            .and_then(|v| v.checked_add(fixed_tables))
            .ok_or_else(|| {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "bootstrap_scratch_calculation_overflow",
                );
                (
                    IpcErrorCode::ResourceLimit,
                    "bootstrap scratch calculation overflow".to_owned(),
                )
            })?;
        let bootstrap_scratch_ticket = epoch
            .budgets
            .publisher_scratch_bytes
            .reserve(live_copies_bytes)
            .map_err(|_| {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "bootstrap_scratch_budget_exhausted",
                );
                (
                    IpcErrorCode::ResourceLimit,
                    "publisher_scratch_bytes exhausted for BootstrapRoot assembly and encoding"
                        .to_owned(),
                )
            })?;

        let mut accounts: Vec<Option<(u64, OwnedAccountRecord)>> = vec![None; n];
        for batch in &self.batches {
            for (offset, acc) in batch.decoded_accounts.iter().enumerate() {
                accounts[batch.first_key_index + offset] = Some((batch.context_slot, acc.clone()));
            }
        }

        // Derive prefix covered_observed_seq for each key from verified root-chain completed banks
        // in `(S, B_i]` (§2.3.1 item 9 — NEVER sampled from live control watermark!).
        let mut normalized_accounts = Vec::with_capacity(n);
        for (key_idx, entry) in epoch.manifest.iter().enumerate() {
            let Some((b_slot, mut acc)) = accounts[key_idx].take() else {
                epoch.invalidate_with_cause(
                    Invalidation::SourceGap,
                    "bootstrap_missing_decoded_baseline_account",
                );
                return Err((
                    IpcErrorCode::InvalidRequest,
                    "missing decoded baseline account".to_owned(),
                ));
            };

            let mut prefix_seq: u64 = 0;
            for &anc_key in &full_chain {
                if anc_key.0 > b_slot {
                    break;
                }
                if let Some(delta) = bank_mgr.completed(anc_key) {
                    let kc = delta.key_counts[key_idx];
                    if kc.last_ingress_seq > prefix_seq {
                        prefix_seq = kc.last_ingress_seq;
                    }
                }
            }
            acc.record.covered_observed_seq = prefix_seq;

            // Fold completed deltas strictly in `(B_i, F]` along the verified parent chain.
            for &node_key in &path_chain {
                if node_key.0 <= b_slot {
                    continue;
                }
                let Some(delta) = bank_mgr.completed(node_key) else {
                    epoch.invalidate_with_cause(
                        Invalidation::ForkUnproven,
                        "bootstrap_missing_node_delta_folding",
                    );
                    return Err((
                        IpcErrorCode::ForkUnproven,
                        "missing node delta along normalization chain".to_owned(),
                    ));
                };
                let kc = delta.key_counts[key_idx];
                if kc.admitted > 0 {
                    let Ok(pos) = delta
                        .delta_accounts
                        .binary_search_by_key(&entry.key, |a| a.record.key)
                    else {
                        epoch.invalidate_with_cause(
                            Invalidation::SourceGap,
                            "bootstrap_delta_missing_declared_key",
                        );
                        return Err((
                            IpcErrorCode::SourceGap,
                            "delta missing key declared in KeyCount64".to_owned(),
                        ));
                    };
                    let mut updated = delta.delta_accounts[pos].clone();
                    updated.record.covered_observed_seq = kc.last_ingress_seq;
                    acc = updated;
                } else if kc.retained != 0 {
                    epoch.invalidate_with_cause(
                        Invalidation::SourceGap,
                        "bootstrap_nonzero_retained_with_zero_admitted",
                    );
                    return Err((
                        IpcErrorCode::SourceGap,
                        "non-zero retained count with zero admitted count".to_owned(),
                    ));
                }
            }

            if entry.presence_policy == PresencePolicy::MustPresent
                && acc.record.state != AccountState::Present
            {
                epoch.invalidate_with_cause(
                    Invalidation::SourceConflict,
                    "bootstrap_must_present_key_absent",
                );
                return Err((
                    IpcErrorCode::InvalidPublication,
                    "MustPresent manifest key is Absent after baseline normalization".to_owned(),
                ));
            }
            normalized_accounts.push(acc);
        }

        // Build PathProof nodes strictly in `(earliest_b, F]` in ancestor order.
        let mut path_nodes = Vec::with_capacity(path_chain.len());
        for &node_key in &path_chain {
            let Some(delta) = bank_mgr.completed(node_key) else {
                epoch.invalidate_with_cause(
                    Invalidation::ForkUnproven,
                    "bootstrap_missing_path_node_assembly",
                );
                return Err((
                    IpcErrorCode::ForkUnproven,
                    "missing path node during PathProof assembly".to_owned(),
                ));
            };
            path_nodes.push(delta.to_path_proof_node());
        }

        let snap = epoch.control_snapshot();
        let comp = f_delta.completion;
        let facts = CompletionFacts {
            kind: CompletionKind::BootstrapRoot,
            account_fence_seq: comp.account_fence_seq,
            signed_callbacks: comp.signed_callbacks,
            null_callbacks: comp.null_callbacks,
            expected_transactions: comp.expected_transactions,
            observed_transactions: comp.observed_transactions,
            expected_entries: comp.expected_entries,
            observed_entries: comp.observed_entries,
            first_account_seq: comp.first_account_seq,
            last_account_seq: comp.last_account_seq,
            duplicate_account_callbacks: comp.duplicate_account_callbacks,
            parent_publication_id: [0u8; 32],
            account_events_digest: comp.account_events_digest,
            transactions_digest: comp.transactions_digest,
            entries_digest: comp.entries_digest,
            first_account_mono_ns: comp.first_account_mono_ns,
            last_account_mono_ns: comp.last_account_mono_ns,
            seal_mono_ns: comp.seal_mono_ns,
        };

        let mut f_bank = f_delta.bank;
        // BootstrapRoot bank record must have parent_id_present = 1 in production publications (§2.1.4).
        // When `F.parent_slot <= activation_slot_exclusive`, resolve `parent_bank_id` from the
        // source-level bounded ancestry ledger, accepting ONLY a unique rooted bank at
        // `F.parent_slot` whose recorded BlockMeta `blockhash == F.parent_last_blockhash`.
        // If absent or ambiguous, leave `parent_id_present = 0` so U1 fails closed.
        if (f_bank.flags & BANK_FLAG_PARENT_ID_PRESENT) == 0
            && f_bank.parent_slot <= epoch.activation_slot_exclusive
        {
            if let Some(parent_bank_id) = ancestry_ledger
                .resolve_rooted_parent(f_bank.parent_slot, f_bank.parent_last_blockhash)
            {
                f_bank.parent_bank_id = parent_bank_id;
                f_bank.flags |= BANK_FLAG_PARENT_ID_PRESENT;
            }
        }

        let completion = VerifiedCompletion::verify(
            &facts,
            &f_bank,
            &epoch.manifest,
            &f_delta.key_counts,
            &f_delta.delta_accounts,
            &epoch.limits,
        )
        .map_err(|err| {
            epoch.invalidate_with_cause(
                invalidation_for_pub_err(&err),
                "bootstrap_verified_completion",
            );
            map_pub_err_to_ipc(err)
        })?;
        let t_completion_verified = if collect_timing {
            monotonic_now_ns().ok()
        } else {
            None
        };

        // Reserve persistent retained budget for PublishedHeadState's per-account
        // BudgetedAccountEncoding owners, the head Vec container, and the frozen epoch baseline
        // metadata table BEFORE publish_verified so installing head after Release cannot fail
        // on budget growth (P1-07 / design §b.2).
        let epoch_key = EpochKey {
            schema_id: epoch.coverage.schema_id,
            source_digest: solana_shm_accounts::publication::identity::domain_hash(
                "source",
                &solana_shm_accounts::publication::codec::encode_source(&source),
            ),
            coverage_epoch: epoch.coverage_epoch,
            manifest_digest: epoch.coverage.manifest_digest,
            limits_digest: epoch.coverage.limits_digest,
            activation_slot_exclusive: epoch.activation_slot_exclusive,
            activation_seq: epoch.activation_seq,
            registration_request_id: epoch.coverage.registration_request_id,
            anchor_slot: f_bank.slot,
            anchor_bank_id: f_bank.bank_id,
            anchor_last_blockhash: f_bank.last_blockhash,
        };
        let head_vec_charge = vec_capacity_charge(
            n.saturating_mul(std::mem::size_of::<Arc<BudgetedAccountEncoding>>()),
            FIXED_ENTRY_OVERHEAD_BYTES,
        )
        .map_err(|_| {
            epoch.invalidate_with_cause(
                Invalidation::ResourceLimit,
                "bootstrap_head_vec_charge_overflow",
            );
            (
                IpcErrorCode::ResourceLimit,
                "published head vec budget overflow".to_owned(),
            )
        })?;
        let head_vec_ticket = epoch
            .budgets
            .metadata_index_bytes
            .reserve(head_vec_charge)
            .map_err(|_| {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "bootstrap_head_vec_metadata_budget_exhausted",
                );
                (
                    IpcErrorCode::ResourceLimit,
                    "metadata_index_bytes exhausted by published head vec".to_owned(),
                )
            })?;
        let baseline_meta_est = (self.batches.len() as u64)
            .saturating_mul(512)
            .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES * 4);
        let baseline_meta_ticket = epoch
            .budgets
            .metadata_index_bytes
            .reserve(baseline_meta_est)
            .map_err(|_| {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "bootstrap_baseline_meta_budget_exhausted",
                );
                (
                    IpcErrorCode::ResourceLimit,
                    "metadata_index_bytes exhausted by frozen epoch baseline metadata".to_owned(),
                )
            })?;

        let mut shared_accounts: Vec<Arc<BudgetedAccountEncoding>> = Vec::with_capacity(n);
        for (acc, entry) in normalized_accounts.iter().zip(epoch.manifest.iter()) {
            let budgeted = BudgetedAccountEncoding::from_borrowed_data(
                epoch, epoch_key, entry, acc.record, &acc.data,
            )
            .map_err(|err| {
                epoch.invalidate_with_cause(
                    invalidation_for_pub_err(&err),
                    "bootstrap_published_head_retained_budget_exhausted",
                );
                map_pub_err_to_ipc(err)
            })?;
            shared_accounts.push(budgeted);
        }

        let owned_batches: Vec<OwnedBaselineBatch> =
            self.batches.iter().map(|b| b.batch.clone()).collect();
        let inputs = PublicationInputs {
            generation: 1,
            source,
            coverage_epoch: epoch.coverage_epoch,
            activation_slot_exclusive: epoch.activation_slot_exclusive,
            activation_seq: epoch.activation_seq,
            registration_request_id: epoch.coverage.registration_request_id,
            coverage_flags: COVERAGE_FLAG_FULL_MANIFEST_PRE_DROP,
            anchor_slot: f_bank.slot,
            anchor_bank_id: f_bank.bank_id,
            anchor_last_blockhash: f_bank.last_blockhash,
            limits: epoch.limits,
            bank: f_bank,
            completion,
            manifest: epoch.manifest.clone(),
            accounts: normalized_accounts,
            key_counts: f_delta.key_counts.clone(),
            baselines: owned_batches,
            path_proof: Some(PathProof { nodes: path_nodes }),
            parent: None,
            published_mono_ns: now_mono_ns,
            publish_ingress_high_seq,
            revocation_epoch: snap.revocation_epoch,
        };

        let verified = VerifiedPublication::verify(inputs).map_err(|err| {
            epoch.invalidate_with_cause(
                invalidation_for_pub_err(&err),
                "bootstrap_verified_publication",
            );
            map_pub_err_to_ipc(err)
        })?;
        let timing = if collect_timing {
            let t_encoded = monotonic_now_ns().ok();
            let changed_keys = f_delta.delta_accounts.len() as u64;
            let changed_data_bytes = f_delta
                .delta_accounts
                .iter()
                .fold(0u64, |sum, a| sum.saturating_add(a.data.len() as u64));
            Some(BootstrapBuildTimings {
                slot: f_bank.slot,
                bank_id: f_bank.bank_id,
                changed_keys,
                changed_data_bytes,
                scratch_est_bytes: live_copies_bytes,
                t_completion_verified,
                t_encoded,
            })
        } else {
            None
        };

        Ok(NormalizedBootstrap {
            anchor_key: f_key,
            full_chain,
            epoch_key,
            expected_baseline_digest: calc_digest,
            verified,
            accounts: shared_accounts,
            head_vec_ticket,
            baseline_meta_ticket,
            bootstrap_scratch_ticket,
            timing,
        })
    }
}

/// Walks actual parent links backwards from `f_key` down past `earliest_b`, verifying every
/// required `(B_i, resolved_bank_id)` anchor is on the unique ancestor chain.
///
/// Returns `(full_chain_in_ancestor_order, path_nodes_strictly_after_earliest_b)`.
fn resolve_ancestor_chains(
    bank_mgr: &BankManager,
    f_key: BankKey,
    earliest_b: u64,
    required_anchors: &BTreeMap<u64, u64>,
) -> Option<(Vec<BankKey>, Vec<BankKey>)> {
    let mut rev_full = Vec::new();
    let mut rev_path = Vec::new();
    let mut seen_anchors = BTreeMap::new();
    let mut cur = f_key;

    loop {
        let delta = bank_mgr.completed(cur)?;
        rev_full.push(cur);
        if cur.0 > earliest_b {
            rev_path.push(cur);
        }
        if let Some(&expected_bid) = required_anchors.get(&cur.0) {
            if cur.1 != expected_bid {
                return None;
            }
            seen_anchors.insert(cur.0, cur.1);
        }

        if (delta.bank.flags & BANK_FLAG_PARENT_ID_PRESENT) == 0 {
            break;
        }
        let parent_key = (delta.bank.parent_slot, delta.bank.parent_bank_id);
        if parent_key.0 >= cur.0 {
            return None;
        }
        let Some(parent_delta) = bank_mgr.completed(parent_key) else {
            break;
        };
        if parent_delta.bank.last_blockhash != delta.bank.parent_last_blockhash {
            return None;
        }
        cur = parent_key;
    }

    if seen_anchors.len() != required_anchors.len() {
        return None;
    }
    rev_full.reverse();
    rev_path.reverse();
    Some((rev_full, rev_path))
}

/// Strictly validates JSON syntax (no duplicate keys, bounded nesting), JSON-RPC request/response
/// binding, canonical padded base64, and account fields for a finalized `getMultipleAccounts` batch.
fn parse_and_validate_rpc_batch(
    raw_request: &[u8],
    raw_response: &[u8],
    manifest_slice: &[solana_shm_accounts::publication::identity::ManifestEntry],
    expected_context_slot: u64,
    resolved_bank_id: u64,
    activation_slot_exclusive: u64,
    max_account_data_bytes: u64,
) -> Result<Vec<OwnedAccountRecord>, (IpcErrorCode, String)> {
    let req_str = std::str::from_utf8(raw_request).map_err(|_| {
        (
            IpcErrorCode::InvalidRequest,
            "baseline raw_request is not valid UTF-8".to_owned(),
        )
    })?;
    let resp_str = std::str::from_utf8(raw_response).map_err(|_| {
        (
            IpcErrorCode::InvalidRequest,
            "baseline raw_response is not valid UTF-8".to_owned(),
        )
    })?;

    // Strict JSON duplicate-key and nesting-depth admission check (sol-review #5).
    let req_val = parse_strict_json(req_str)?;
    let resp_val = parse_strict_json(resp_str)?;

    let req_obj = req_val.as_object().ok_or_else(|| {
        (
            IpcErrorCode::InvalidRequest,
            "baseline request must be a JSON object".to_owned(),
        )
    })?;
    if req_obj.get("jsonrpc").and_then(serde_json::Value::as_str) != Some("2.0") {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline request jsonrpc must be \"2.0\"".to_owned(),
        ));
    }
    if req_obj.get("method").and_then(serde_json::Value::as_str) != Some("getMultipleAccounts") {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline request method must be getMultipleAccounts".to_owned(),
        ));
    }
    let req_id = req_obj.get("id").ok_or_else(|| {
        (
            IpcErrorCode::InvalidRequest,
            "baseline request missing id".to_owned(),
        )
    })?;
    let params = req_obj
        .get("params")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            (
                IpcErrorCode::InvalidRequest,
                "baseline request params must be an array".to_owned(),
            )
        })?;
    if params.len() != 2 {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline request params must have 2 elements".to_owned(),
        ));
    }
    let req_keys = params[0].as_array().ok_or_else(|| {
        (
            IpcErrorCode::InvalidRequest,
            "baseline request params[0] must be a key array".to_owned(),
        )
    })?;
    if req_keys.len() != manifest_slice.len() {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline request key count mismatch".to_owned(),
        ));
    }
    for (entry, k_val) in manifest_slice.iter().zip(req_keys.iter()) {
        let k_str = k_val.as_str().ok_or_else(|| {
            (
                IpcErrorCode::InvalidRequest,
                "baseline request key must be a base58 string".to_owned(),
            )
        })?;
        let decoded = bs58::decode(k_str).into_vec().map_err(|_| {
            (
                IpcErrorCode::InvalidRequest,
                "baseline request key invalid base58".to_owned(),
            )
        })?;
        if decoded.as_slice() != entry.key {
            return Err((
                IpcErrorCode::InvalidRequest,
                "baseline request key does not match manifest slice order".to_owned(),
            ));
        }
    }
    let req_cfg = params[1].as_object().ok_or_else(|| {
        (
            IpcErrorCode::InvalidRequest,
            "baseline request params[1] must be an object".to_owned(),
        )
    })?;
    if req_cfg
        .get("commitment")
        .and_then(serde_json::Value::as_str)
        != Some("finalized")
    {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline request commitment must be finalized".to_owned(),
        ));
    }
    if req_cfg.get("encoding").and_then(serde_json::Value::as_str) != Some("base64") {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline request encoding must be base64".to_owned(),
        ));
    }
    if req_cfg.contains_key("dataSlice") {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline request must not specify dataSlice".to_owned(),
        ));
    }
    let min_ctx = req_cfg
        .get("minContextSlot")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            (
                IpcErrorCode::InvalidRequest,
                "baseline request missing integer minContextSlot".to_owned(),
            )
        })?;
    if min_ctx <= activation_slot_exclusive {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline request minContextSlot must be > activation_slot_exclusive".to_owned(),
        ));
    }

    // Validate response JSON-RPC envelope & values.
    let resp_obj = resp_val.as_object().ok_or_else(|| {
        (
            IpcErrorCode::InvalidRequest,
            "baseline response must be a JSON object".to_owned(),
        )
    })?;
    if resp_obj.get("jsonrpc").and_then(serde_json::Value::as_str) != Some("2.0") {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline response jsonrpc must be \"2.0\"".to_owned(),
        ));
    }
    if resp_obj.get("id") != Some(req_id) {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline response id does not match request id".to_owned(),
        ));
    }
    if resp_obj.contains_key("error") {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline response contains RPC error".to_owned(),
        ));
    }
    let result = resp_obj
        .get("result")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| {
            (
                IpcErrorCode::InvalidRequest,
                "baseline response missing result object".to_owned(),
            )
        })?;
    let ctx_slot = result
        .get("context")
        .and_then(serde_json::Value::as_object)
        .and_then(|c| c.get("slot"))
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            (
                IpcErrorCode::InvalidRequest,
                "baseline response missing result.context.slot".to_owned(),
            )
        })?;
    if ctx_slot != expected_context_slot || ctx_slot < min_ctx {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline response context.slot mismatch or below minContextSlot".to_owned(),
        ));
    }
    let values = result
        .get("value")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            (
                IpcErrorCode::InvalidRequest,
                "baseline response missing result.value array".to_owned(),
            )
        })?;
    if values.len() != manifest_slice.len() {
        return Err((
            IpcErrorCode::InvalidRequest,
            "baseline response value count mismatch".to_owned(),
        ));
    }

    let mut out = Vec::with_capacity(manifest_slice.len());
    for (entry, val) in manifest_slice.iter().zip(values.iter()) {
        if val.is_null() {
            let record = AccountRecord {
                key: entry.key,
                owner: [0u8; 32],
                lamports: 0,
                rent_epoch: 0,
                data_offset: 0,
                data_len: 0,
                last_write_slot: 0,
                last_write_bank_id: 0,
                write_version: 0,
                baseline_observed_slot: ctx_slot,
                baseline_observed_bank_id: resolved_bank_id,
                covered_observed_seq: 0,
                signature: [0u8; 64],
                data_sha256: EMPTY_DATA_SHA256,
                state: AccountState::Absent,
                source_kind: AccountSourceKind::FinalizedRpc,
                executable: false,
                flags: ACCOUNT_FLAG_BASELINE_PAIR,
            };
            out.push(OwnedAccountRecord {
                record,
                data: Vec::new(),
            });
            continue;
        }

        let acc_obj = val.as_object().ok_or_else(|| {
            (
                IpcErrorCode::InconsistentRpcAccount,
                "baseline account value must be null or object".to_owned(),
            )
        })?;
        let lamports = acc_obj
            .get("lamports")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                (
                    IpcErrorCode::InconsistentRpcAccount,
                    "baseline account missing u64 lamports".to_owned(),
                )
            })?;
        if lamports == 0 {
            // Non-null zero-lamport RPC account is explicitly rejected (§2.3.1 item 6).
            return Err((
                IpcErrorCode::InconsistentRpcAccount,
                "non-null finalized RPC account has zero lamports".to_owned(),
            ));
        }
        let owner_str = acc_obj
            .get("owner")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                (
                    IpcErrorCode::InconsistentRpcAccount,
                    "baseline account missing owner".to_owned(),
                )
            })?;
        let owner_vec = bs58::decode(owner_str).into_vec().map_err(|_| {
            (
                IpcErrorCode::InconsistentRpcAccount,
                "baseline account owner invalid base58".to_owned(),
            )
        })?;
        let owner = <[u8; 32]>::try_from(owner_vec.as_slice()).map_err(|_| {
            (
                IpcErrorCode::InconsistentRpcAccount,
                "baseline account owner must be 32 bytes".to_owned(),
            )
        })?;
        let executable = acc_obj
            .get("executable")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| {
                (
                    IpcErrorCode::InconsistentRpcAccount,
                    "baseline account missing boolean executable".to_owned(),
                )
            })?;
        let rent_epoch = acc_obj
            .get("rentEpoch")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                (
                    IpcErrorCode::InconsistentRpcAccount,
                    "baseline account missing u64 rentEpoch".to_owned(),
                )
            })?;

        let data_arr = acc_obj
            .get("data")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                (
                    IpcErrorCode::InconsistentRpcAccount,
                    "baseline account data must be [base64, \"base64\"]".to_owned(),
                )
            })?;
        if data_arr.len() != 2 || data_arr[1].as_str() != Some("base64") {
            return Err((
                IpcErrorCode::InconsistentRpcAccount,
                "baseline account data encoding must be \"base64\"".to_owned(),
            ));
        }
        let b64_str = data_arr[0].as_str().ok_or_else(|| {
            (
                IpcErrorCode::InconsistentRpcAccount,
                "baseline account data[0] must be a string".to_owned(),
            )
        })?;
        let data = decode_canonical_base64(b64_str)?;

        if let Some(space_val) = acc_obj.get("space") {
            let space = space_val.as_u64().ok_or_else(|| {
                (
                    IpcErrorCode::InconsistentRpcAccount,
                    "baseline account space must be u64".to_owned(),
                )
            })?;
            if space != data.len() as u64 {
                return Err((
                    IpcErrorCode::InconsistentRpcAccount,
                    "baseline account space does not match decoded data length".to_owned(),
                ));
            }
        }
        let data_len = data.len() as u64;
        if data_len > entry.max_data_len || data_len > max_account_data_bytes {
            return Err((
                IpcErrorCode::ResourceLimit,
                "baseline account data exceeds manifest max_data_len or account_data_bytes"
                    .to_owned(),
            ));
        }

        let record = AccountRecord {
            key: entry.key,
            owner,
            lamports,
            rent_epoch,
            data_offset: 0,
            data_len,
            last_write_slot: 0,
            last_write_bank_id: 0,
            write_version: 0,
            baseline_observed_slot: ctx_slot,
            baseline_observed_bank_id: resolved_bank_id,
            covered_observed_seq: 0,
            signature: [0u8; 64],
            data_sha256: raw_sha256(&data),
            state: AccountState::Present,
            source_kind: AccountSourceKind::FinalizedRpc,
            executable,
            flags: ACCOUNT_FLAG_BASELINE_PAIR,
        };
        out.push(OwnedAccountRecord { record, data });
    }

    Ok(out)
}

/// Strictly decodes standard padded base64 (padding allowed ONLY at the end, canonical bits).
fn decode_canonical_base64(input: &str) -> Result<Vec<u8>, (IpcErrorCode, String)> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err((
            IpcErrorCode::InconsistentRpcAccount,
            "non-canonical base64 length".to_owned(),
        ));
    }
    if let Some(first_pad) = bytes.iter().position(|&b| b == b'=') {
        if first_pad + 2 < bytes.len() || !bytes[first_pad..].iter().all(|&b| b == b'=') {
            return Err((
                IpcErrorCode::InconsistentRpcAccount,
                "base64 padding may only appear at the end".to_owned(),
            ));
        }
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(bytes)
        .map_err(|_| {
            (
                IpcErrorCode::InconsistentRpcAccount,
                "invalid canonical base64".to_owned(),
            )
        })?;
    if base64::engine::general_purpose::STANDARD.encode(&decoded) != input {
        return Err((
            IpcErrorCode::InconsistentRpcAccount,
            "non-canonical base64 encoding".to_owned(),
        ));
    }
    Ok(decoded)
}

/// Parses JSON with strict rejection of duplicate object keys and excessive nesting depth
/// (sol-review checklist item 5).
fn parse_strict_json(input: &str) -> Result<serde_json::Value, (IpcErrorCode, String)> {
    use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
    use std::fmt;

    struct StrictSeed(usize);

    impl<'de> DeserializeSeed<'de> for StrictSeed {
        type Value = serde_json::Value;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            if self.0 > MAX_JSON_NESTING_DEPTH {
                return Err(serde::de::Error::custom("json nesting depth exceeded"));
            }
            deserializer.deserialize_any(StrictVisitor(self.0))
        }
    }

    struct StrictVisitor(usize);

    impl<'de> Visitor<'de> for StrictVisitor {
        type Value = serde_json::Value;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("valid JSON value")
        }

        fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
            Ok(serde_json::Value::Bool(v))
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(serde_json::Value::Number(v.into()))
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(serde_json::Value::Number(v.into()))
        }

        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
            serde_json::Number::from_f64(v)
                .map(serde_json::Value::Number)
                .ok_or_else(|| E::custom("non-finite float in JSON"))
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(serde_json::Value::String(v.to_owned()))
        }

        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
            Ok(serde_json::Value::String(v))
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(serde_json::Value::Null)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(serde_json::Value::Null)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut vec = Vec::new();
            while let Some(elem) = seq.next_element_seed(StrictSeed(self.0 + 1))? {
                vec.push(elem);
            }
            Ok(serde_json::Value::Array(vec))
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut obj = serde_json::Map::new();
            let mut seen = HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !seen.insert(key.clone()) {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate JSON object key: {key}"
                    )));
                }
                let val = map.next_value_seed(StrictSeed(self.0 + 1))?;
                obj.insert(key, val);
            }
            Ok(serde_json::Value::Object(obj))
        }
    }

    let mut de = serde_json::Deserializer::from_str(input);
    let value = StrictSeed(0)
        .deserialize(&mut de)
        .map_err(|e| (IpcErrorCode::InvalidRequest, format!("invalid JSON: {e}")))?;
    de.end()
        .map_err(|e| (IpcErrorCode::InvalidRequest, format!("trailing JSON: {e}")))?;
    Ok(value)
}
