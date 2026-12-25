//! LS-B coverage registration, sequencer linearization, control-region lifecycle, and Pin registry
//! (§2.1.1, §2.1.7, §2.2.2, §2.2.5).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};

use solana_shm_accounts::publication::codec::{
    compute_ack_digest, compute_manifest_digest, encode_source,
};
use solana_shm_accounts::publication::control::{
    check_fd_identity, create_new_private_file, current_euid, ensure_private_dir,
    format_coverage_dir_name, format_generation_file_name, format_source_dir_name,
    monotonic_now_ns, open_readonly_regular_file, ControlRegionWriter, ControlSnapshot, PinAck,
};
use solana_shm_accounts::publication::identity::{
    domain_hash, hash_limits, schema_id, CoverageRecord, ManifestEntry, PublicationIdentity,
    SourceRecord,
};
use solana_shm_accounts::publication::layout::{
    CompletionKind, ControlState, Limits, COVERAGE_FLAG_FULL_MANIFEST_PRE_DROP, MANIFEST_ROLES_MASK,
};
use solana_shm_accounts::publication::{
    Invalidation, PublicationError, PublicationWriter, VerifiedPublication,
};

use crate::publication::access::{grant_consumer_access, open_private_dir, AccessTarget};
use crate::publication::budget::{ExtraBudgetCaps, LsBudgets};
use crate::publication::ingress::{ControlEvent, EpochIntake, IntakeEvent};
use crate::publication::revocation_log::{
    BankFailureContext, RevocationEpisode, RevocationLogTracker,
};

/// Frozen `RegisterManifest` request payload (§2.2.2 / §2.2.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterManifest {
    pub request_id: u64,
    pub expected_source_digest: [u8; 32],
    pub previous_epoch: u64,
    pub requested_limits: Limits,
    pub manifest: Vec<ManifestEntry>,
}

/// Frozen `RegisterManifest` ACK response (§2.2.2 / §2.2.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationAck {
    pub source: SourceRecord,
    pub limits: Limits,
    pub coverage: CoverageRecord,
    pub manifest: Vec<ManifestEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct RetainedGeneration {
    pub file_len: u64,
    pub publication_id: [u8; 32],
    pub path: PathBuf,
    pub pin_count: usize,
}

#[derive(Debug)]
pub(crate) struct PinRegistryState {
    pub source_digest: [u8; 32],
    pub limits: Limits,
    pub first_generation: Option<u64>,
    pub latest_generation: u64,
    pub last_publication_id: Option<[u8; 32]>,
    pub revoked: bool,
    pub fatal_reason: Option<Invalidation>,
    pub retained: BTreeMap<u64, RetainedGeneration>,
    pub retained_shm_bytes: u64,
    pub active_readers: HashMap<u64, usize>, // session_id -> pin_count
    pub next_pin_id: u64,
    pub active_pins: HashMap<u64, (u64, u64)>, // pin_id -> (session_id, generation)
    pub test_fail_unlink: bool,
}

impl PinRegistryState {
    fn new(source_digest: [u8; 32], limits: Limits) -> Self {
        Self {
            source_digest,
            limits,
            first_generation: None,
            latest_generation: 0,
            last_publication_id: None,
            revoked: false,
            fatal_reason: None,
            retained: BTreeMap::new(),
            retained_shm_bytes: 0,
            active_readers: HashMap::new(),
            next_pin_id: 1,
            active_pins: HashMap::new(),
            test_fail_unlink: false,
        }
    }

    fn try_unlink_generation(&mut self, gen_id: u64) -> bool {
        let Some(path) = self.retained.get(&gen_id).map(|d| d.path.clone()) else {
            return false;
        };
        let unlink_ok = if self.test_fail_unlink {
            false
        } else {
            match fs::remove_file(&path) {
                Ok(()) => true,
                Err(err) if err.kind() == ErrorKind::NotFound => true,
                Err(_) => false,
            }
        };
        // P1-08: ONLY remove descriptor and refund retained_shm_bytes AFTER unlink succeeds (or NotFound).
        if unlink_ok {
            if let Some(desc) = self.retained.remove(&gen_id) {
                self.retained_shm_bytes = self.retained_shm_bytes.saturating_sub(desc.file_len);
            }
            true
        } else {
            false
        }
    }

    /// Reclaims unpinned old generations before publishing a new generation of `incoming_file_len`.
    ///
    /// - P1-15: preserves `first_generation` (BootstrapRoot + PathProof) so clients can retrieve
    ///   and verify normalization even after successors advance, reclaiming it only if strictly
    ///   required to stay within `retained_publications` or `retained_shm_bytes`.
    /// - P1-08: refunds `retained_shm_bytes` strictly after `remove_file` succeeds (or `NotFound`).
    pub(crate) fn reclaim_unpinned_old(&mut self, incoming_file_len: u64) {
        let latest = self.latest_generation;
        let first = self.first_generation;

        // Pass 1: reclaim all unpinned intermediate generations (neither latest nor first_generation).
        let intermediate: Vec<u64> = self
            .retained
            .iter()
            .filter(|&(&gen_id, desc)| {
                gen_id != latest && Some(gen_id) != first && desc.pin_count == 0
            })
            .map(|(&gen_id, _)| gen_id)
            .collect();
        for gen_id in intermediate {
            let _ = self.try_unlink_generation(gen_id);
        }

        // Pass 2: if capacity still cannot accommodate the incoming generation, reclaim unpinned
        // `first_generation` (when it is no longer `latest`).
        if let Some(first_gen) = first {
            let count_tight =
                (self.retained.len() as u64).saturating_add(1) > self.limits.retained_publications;
            let bytes_tight = self.retained_shm_bytes.saturating_add(incoming_file_len)
                > self.limits.retained_shm_bytes;
            if (count_tight || bytes_tight)
                && first_gen != latest
                && self
                    .retained
                    .get(&first_gen)
                    .is_some_and(|d| d.pin_count == 0)
            {
                let _ = self.try_unlink_generation(first_gen);
            }
        }
    }

    /// Reclaims ALL unpinned generation files of a revoked epoch, including its old `latest` (P1-08).
    pub(crate) fn reclaim_all_revoked_unpinned(&mut self) {
        let candidates: Vec<u64> = self
            .retained
            .iter()
            .filter(|&(_, desc)| desc.pin_count == 0)
            .map(|(&gen_id, _)| gen_id)
            .collect();
        for gen_id in candidates {
            let _ = self.try_unlink_generation(gen_id);
        }
    }

    pub(crate) fn release_session_pins(&mut self, session_id: u64) {
        let owned: Vec<(u64, u64)> = self
            .active_pins
            .iter()
            .filter(|&(_, &(sid, _))| sid == session_id)
            .map(|(&pid, &(_, gen_id))| (pid, gen_id))
            .collect();
        for (pid, gen_id) in owned {
            self.active_pins.remove(&pid);
            if let Some(desc) = self.retained.get_mut(&gen_id) {
                desc.pin_count = desc.pin_count.saturating_sub(1);
            }
        }
        self.active_readers.remove(&session_id);
    }
}

/// Diagnostic `CLOCK_MONOTONIC` timestamps captured inside
/// [`ActiveEpoch::publish_verified_with_timing`] when `diagnostic_timing` is enabled.
///
/// Diagnostic clock failures leave the corresponding field as `None` (`unmeasured`) and never
/// alter publish ordering, locks, or error behaviour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PublishRegistryTimings {
    pub file_len: u64,
    pub t_file_done: Option<u64>,
    pub t_acl_done: Option<u64>,
    pub t_release_before: Option<u64>,
    pub t_release_after: Option<u64>,
}

#[derive(Debug)]
pub(crate) enum PublishAttemptError {
    /// A new revocation obligation (`DeadSlot` / `ClearedBank`) was admitted after the worker
    /// snapshotted `revocation_obligation_seq` (or is still in flight). Non-fatal: the worker
    /// must discard the prepared generation, drain intake, re-validate the bank, and retry.
    RevocationObligationPending,
    Fatal(PublicationError),
}

impl From<PublicationError> for PublishAttemptError {
    fn from(err: PublicationError) -> Self {
        Self::Fatal(err)
    }
}

#[cfg(any(test, feature = "lsb-test-hooks"))]
type PreReleaseHook = Arc<dyn Fn(u64, bool) + Send + Sync>;

#[cfg(any(test, feature = "lsb-test-hooks"))]
#[derive(Clone, Default)]
struct PreReleaseHookSlot(Arc<Mutex<Option<PreReleaseHook>>>);

#[cfg(any(test, feature = "lsb-test-hooks"))]
impl std::fmt::Debug for PreReleaseHookSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PreReleaseHookSlot(..)")
    }
}

/// Bit 63 of [`ActiveEpoch::publish_state`]: worker is inside the critical commit window around
/// `ControlRegionWriter::publish_generation` while holding `pins.lock()` (N0-01).
const PUBLISH_STATE_COMMITTING: u64 = 1u64 << 63;
/// Bit 62 of [`ActiveEpoch::publish_state`]: a revocation callback observed
/// `PUBLISH_STATE_COMMITTING` and flagged the in-flight commit without blocking (N0-01).
const PUBLISH_STATE_REVOKED_DURING_COMMIT: u64 = 1u64 << 62;
/// Lower 62 bits of [`ActiveEpoch::publish_state`]: monotonic revocation-obligation sequence
/// number incremented by `begin_revocation_obligation` inside `with_linearized_intake` (N0-01).
const PUBLISH_STATE_SEQ_MASK: u64 = (1u64 << 62) - 1;

/// Immutable per-epoch registration context, control region handle, budgets, and pin registry.
#[derive(Debug)]
pub struct ActiveEpoch {
    pub coverage_epoch: u64,
    pub activation_slot_exclusive: u64,
    pub activation_seq: u64,
    pub coverage: CoverageRecord,
    pub limits: Limits,
    pub manifest: Vec<ManifestEntry>,
    pub key_index: HashMap<[u8; 32], usize>,
    pub coverage_dir: PathBuf,
    pub consumer_uid: u32,
    pub control: ControlRegionWriter,
    pub budgets: Arc<LsBudgets>,
    pub(crate) pins: Mutex<PinRegistryState>,
    revocation_log: Arc<RevocationLogTracker>,
    revocation_episode: Arc<RevocationEpisode>,
    first_cause: OnceLock<(Invalidation, &'static str, Option<BankFailureContext>)>,
    revoked: AtomicBool,
    ready: AtomicBool,
    owner_ready_approved: AtomicBool,
    /// Count of admitted revocation obligations (`DeadSlot` / `ClearedBank`) not yet processed
    /// by the worker (P1-05 / P0-01 / N0-01).
    in_flight_revocations: AtomicU64,
    /// Shared publish/revocation arbitration word (N0-01):
    /// - bits `0..62`: monotonic revocation-obligation sequence bumped by callbacks via `fetch_add(1)`;
    /// - bit `63` (`PUBLISH_STATE_COMMITTING`): CAS-set by the worker under `pins.lock()` around
    ///   `control.publish_generation`;
    /// - bit `62` (`PUBLISH_STATE_REVOKED_DURING_COMMIT`): OR-set by callbacks that observe
    ///   `COMMITTING` so the worker invalidates the generation before releasing `pins.lock()`.
    publish_state: AtomicU64,
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    pre_release_hook: PreReleaseHookSlot,
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    post_check_pre_commit_hook: PreReleaseHookSlot,
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    during_commit_hook: PreReleaseHookSlot,
}

impl ActiveEpoch {
    #[must_use]
    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
            || self.control.read_snapshot().state == Some(ControlState::Invalid)
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.is_revoked()
    }

    /// Returns whether the owner has completed registration and received an approved Ready ACK
    /// (P1-10: reader Pin eligibility is tied to this owner-approved ACK).
    #[must_use]
    pub fn is_owner_ready_approved(&self) -> bool {
        self.owner_ready_approved.load(Ordering::Acquire) && self.is_ready()
    }

    pub(crate) fn mark_owner_ready_approved(&self) {
        if let Ok(guard) = self.pins.lock() {
            if !guard.revoked && !self.is_revoked() && self.ready.load(Ordering::Acquire) {
                self.owner_ready_approved.store(true, Ordering::Release);
            }
        }
    }

    /// Registers an admitted revocation obligation (`DeadSlot` / `ClearedBank`) inside the
    /// `with_linearized_intake` critical section (N0-01 / P0-01 / P1-05).
    ///
    /// Non-blocking and bounded O(1): never acquires `pins.lock()`.
    ///
    /// Ordering proof (Dekker + single commit-point word `publish_state`):
    /// - Callback executes:
    ///   1. `in_flight_revocations.fetch_add(1, SeqCst)` (C1)
    ///   2. `prev = publish_state.fetch_add(1, SeqCst)` (C2); if `COMMITTING` is set in `prev`,
    ///      sets `PUBLISH_STATE_REVOKED_DURING_COMMIT` (C3).
    /// - Worker (holding `pins.lock()`) executes:
    ///   1. CAS `publish_state: IDLE|s -> COMMITTING|s` with `SeqCst` (W1)
    ///   2. Load `in_flight_revocations` with `SeqCst` (W2)
    ///   3. `control.publish_generation(...)` (W3)
    ///   4. CAS `publish_state: COMMITTING|s -> IDLE|s` with `SeqCst` + load `in_flight` (W4)
    /// - Any revocation whose C1 precedes W2 either fails W1 (if C2 < W1) or is seen by W2
    ///   (if C1 < W2), aborting BEFORE W3 (`publish_generation` is never called).
    /// - Any revocation whose C1 lands in `(W2, W4)` either bumps `publish_state` before W4's CAS
    ///   (failing exit CAS and/or setting `REVOKED_DURING_COMMIT`) or is seen by W4's `in_flight`
    ///   load; W4 then invalidates the epoch in `control.shm` while still holding `pins.lock()`,
    ///   omits the generation from `guard.retained`, and leaves `ready`/`owner_ready_approved`
    ///   false so no reader can ever `pin_generation`.
    pub(crate) fn begin_revocation_obligation(&self) {
        self.in_flight_revocations.fetch_add(1, Ordering::SeqCst);
        let prev = self.publish_state.fetch_add(1, Ordering::SeqCst);
        if (prev & PUBLISH_STATE_COMMITTING) != 0 {
            self.publish_state
                .fetch_or(PUBLISH_STATE_REVOKED_DURING_COMMIT, Ordering::SeqCst);
        }
    }

    pub(crate) fn complete_revocation_obligation(&self) {
        self.in_flight_revocations.fetch_sub(1, Ordering::SeqCst);
    }

    #[must_use]
    pub fn in_flight_revocations(&self) -> u64 {
        self.in_flight_revocations.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn revocation_obligation_seq(&self) -> u64 {
        self.publish_state.load(Ordering::SeqCst) & PUBLISH_STATE_SEQ_MASK
    }

    #[cfg(any(test, feature = "lsb-test-hooks"))]
    fn fire_pre_release_hook(&self, generation: u64, is_bootstrap: bool) {
        let hook = self
            .pre_release_hook
            .0
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(Arc::clone));
        if let Some(h) = hook {
            h(generation, is_bootstrap);
        }
    }

    #[cfg(any(test, feature = "lsb-test-hooks"))]
    fn fire_post_check_pre_commit_hook(&self, generation: u64, is_bootstrap: bool) {
        let hook = self
            .post_check_pre_commit_hook
            .0
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(Arc::clone));
        if let Some(h) = hook {
            h(generation, is_bootstrap);
        }
    }

    #[cfg(any(test, feature = "lsb-test-hooks"))]
    fn fire_during_commit_hook(&self, generation: u64, is_bootstrap: bool) {
        let hook = self
            .during_commit_hook
            .0
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(Arc::clone));
        if let Some(h) = hook {
            h(generation, is_bootstrap);
        }
    }

    /// Returns the single authoritative first-rejection reason recorded in shared `control.shm`.
    #[must_use]
    pub fn fatal_reason(&self) -> Option<Invalidation> {
        let code = self.control.read_snapshot().fatal_code;
        if code == 0 {
            None
        } else {
            Invalidation::from_code(code)
        }
    }

    /// Returns the triggering check name that caused the first revocation transition, if any.
    #[must_use]
    pub fn fatal_trigger(&self) -> Option<&'static str> {
        self.first_cause.get().map(|&(_, trigger, _)| trigger)
    }

    /// Returns the per-bank diagnostic context captured by the winning first-cause revocation,
    /// if the first revocation originated from a per-bank deadline or fence check (D1).
    #[must_use]
    pub fn fatal_bank_context(&self) -> Option<BankFailureContext> {
        self.first_cause.get().and_then(|&(_, _, ctx)| ctx)
    }

    #[must_use]
    pub fn lookup_key(&self, key: &[u8; 32]) -> Option<usize> {
        self.key_index.get(key).copied()
    }

    #[must_use]
    pub fn control_snapshot(&self) -> ControlSnapshot {
        self.control.read_snapshot()
    }

    #[must_use]
    pub fn generation_path(&self, generation: u64) -> PathBuf {
        self.coverage_dir
            .join(format_generation_file_name(generation))
    }

    pub fn update_heartbeat(&self, mono_ns: u64) {
        self.control.update_heartbeat(mono_ns);
    }

    pub fn update_watermark(
        &self,
        key: &[u8; 32],
        ingress_seq: u64,
        callback_slot: u64,
    ) -> Result<(), PublicationError> {
        self.control
            .update_watermark(key, ingress_seq, callback_slot)
    }

    /// Invalidates this epoch in strict §2.2.5 order with a single first-rejection source of truth:
    /// 1. Atomically pick the single `(winning_reason, winning_trigger)` winner via `OnceLock`
    ///    and mark this epoch's [`RevocationEpisode`] revoking BEFORE touching `control.shm`, so
    ///    `control.shm` `fatal_code`, `fatal_reason()`, `fatal_trigger()`, and the one-time WARN
    ///    log line ALWAYS agree on the exact same winner and racing callbacks never lose counts
    ///    (P2-02);
    /// 2. Atomically record `winning_reason`, increment `revocation_epoch`, and store `Invalid`
    ///    in shared `control.shm` FIRST without ever waiting on `pins.lock()` (P1-03 / §4);
    /// 3. Activate the epoch's [`RevocationEpisode`] on the single winner, mirror `revoked`/`ready`,
    ///    and opportunistically mark `pins` via `try_lock()`.
    pub fn invalidate_with_cause(&self, reason: Invalidation, trigger: &'static str) -> u64 {
        self.invalidate_with_bank_context(reason, trigger, None)
    }

    /// Same strict §2.2.5 invalidation sequence as [`Self::invalidate_with_cause`], atomically
    /// binding an optional [`BankFailureContext`] to the winning first-cause transition (D1).
    pub fn invalidate_with_bank_context(
        &self,
        reason: Invalidation,
        trigger: &'static str,
        bank_context: Option<BankFailureContext>,
    ) -> u64 {
        let mut won_first_cause = false;
        let &(winning_reason, winning_trigger, winning_ctx) = self.first_cause.get_or_init(|| {
            won_first_cause = true;
            (reason, trigger, bank_context)
        });
        self.revocation_episode.mark_revoking();
        let rev = self.control.invalidate(winning_reason);
        if won_first_cause {
            let now_ns = monotonic_now_ns().unwrap_or(0);
            self.revocation_log.activate_episode_with_context(
                Arc::clone(&self.revocation_episode),
                rev,
                winning_reason,
                winning_trigger,
                winning_ctx,
                now_ns,
            );
        }
        self.revoked.store(true, Ordering::Release);
        self.ready.store(false, Ordering::Release);
        self.owner_ready_approved.store(false, Ordering::Release);
        if let Ok(mut guard) = self.pins.try_lock() {
            guard.revoked = true;
            if guard.fatal_reason.is_none() {
                guard.fatal_reason = Some(winning_reason);
            }
        }
        rev
    }

    /// Invalidates this epoch using a default `"explicit_invalidate"` trigger label.
    pub fn invalidate(&self, reason: Invalidation) -> u64 {
        self.invalidate_with_cause(reason, "explicit_invalidate")
    }

    /// Runs `f` while holding the internal pin registry mutex (used by deterministic P1-03
    /// non-blocking invalidation tests).
    pub fn with_pin_registry_lock_for_test<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = self.pins.lock();
        f()
    }

    /// Forces `remove_file` during generation reclamation to fail (deterministic P1-08 test hook).
    pub fn set_fail_unlink_for_test(&self, fail: bool) {
        if let Ok(mut guard) = self.pins.lock() {
            guard.test_fail_unlink = fail;
        }
    }

    /// Returns currently retained `(generation_count, retained_shm_bytes)` for accounting assertions.
    #[must_use]
    pub fn retained_shm_stats(&self) -> (usize, u64) {
        self.pins
            .lock()
            .map_or((0, 0), |g| (g.retained.len(), g.retained_shm_bytes))
    }

    /// Cleans up old generation files, `control.shm`, and the coverage directory once this epoch
    /// is revoked and no active pins remain (P1-08). Returns `true` when fully cleaned.
    pub fn cleanup_revoked_files(&self) -> bool {
        if !self.is_revoked() {
            return false;
        }
        let all_gens_gone = {
            let Ok(mut guard) = self.pins.lock() else {
                return false;
            };
            guard.reclaim_all_revoked_unpinned();
            guard.retained.is_empty() && guard.active_pins.is_empty()
        };
        if !all_gens_gone {
            return false;
        }
        let ctrl_removed = match fs::remove_file(self.control.path()) {
            Ok(()) => true,
            Err(err) if err.kind() == ErrorKind::NotFound => true,
            Err(_) => false,
        };
        if ctrl_removed {
            let _ = fs::remove_dir(&self.coverage_dir);
        }
        ctrl_removed
    }

    /// Publishes a U1-verified [`VerifiedPublication`] under the single publish/pin lock
    /// (§2.1.7, P1-14). Accepts only privately constructed `VerifiedPublication` values built
    /// from producer-verified facts.
    pub fn publish_verified(
        &self,
        verified: VerifiedPublication,
    ) -> Result<PublicationIdentity, PublicationError> {
        let expected_rev_obs_seq = self.revocation_obligation_seq();
        match self.publish_verified_with_timing(verified, expected_rev_obs_seq, None) {
            Ok(id) => Ok(id),
            Err(PublishAttemptError::RevocationObligationPending) => {
                Err(PublicationError::NotReady {
                    state: self.control.read_snapshot().state_raw,
                })
            }
            Err(PublishAttemptError::Fatal(err)) => Err(err),
        }
    }

    /// Publishes a U1-verified [`VerifiedPublication`] with optional diagnostic timing capture
    /// and a linearized `expected_revocation_obligation_seq` check (P0-01).
    ///
    /// Publish ordering, locks, and error paths are identical whether `timing_out` is `Some` or
    /// `None`. When `timing_out` is `None`, zero diagnostic clock reads are performed.
    pub(crate) fn publish_verified_with_timing(
        &self,
        verified: VerifiedPublication,
        expected_revocation_obligation_seq: u64,
        mut timing_out: Option<&mut PublishRegistryTimings>,
    ) -> Result<PublicationIdentity, PublishAttemptError> {
        let prepared = PublicationWriter::verify_and_prepare(verified)?;
        let identity = *prepared.identity();
        let file_len = prepared.file_len();
        let gen_num = identity.generation;
        let is_bootstrap = prepared.validated().completion().kind == CompletionKind::BootstrapRoot;

        if identity.source_uuid != self.control.source_uuid()
            || prepared.validated().source().os_boot_id != self.control.os_boot_id()
        {
            return Err(PublicationError::SourceMismatch.into());
        }
        if identity.coverage_epoch != self.coverage_epoch {
            return Err(PublicationError::EpochMismatch {
                expected: self.coverage_epoch,
                actual: identity.coverage_epoch,
            }
            .into());
        }
        if prepared.validated().coverage().manifest_digest != self.control.manifest_digest() {
            return Err(PublicationError::ManifestMismatch.into());
        }

        if let Some(t) = timing_out.as_deref_mut() {
            t.file_len = file_len;
        }

        let gen_path = self.generation_path(gen_num);
        {
            let mut guard = self
                .pins
                .lock()
                .map_err(|_| PublicationError::SourceUnhealthy {
                    reason: "publish pin registry mutex poisoned",
                })?;
            self.check_publish_preconditions(
                &guard,
                &prepared,
                is_bootstrap,
                expected_revocation_obligation_seq,
            )?;

            let max_file_bytes = guard.limits.publication_file_bytes;
            if file_len > max_file_bytes {
                return Err(self
                    .fail_closed_resource_limit(
                        &mut guard,
                        "publication_file_bytes",
                        file_len,
                        max_file_bytes,
                    )
                    .into());
            }

            guard.reclaim_unpinned_old(file_len);

            let next_count = (guard.retained.len() as u64).checked_add(1).ok_or(
                PublicationError::ArithmeticOverflow {
                    context: "retained_publications",
                },
            )?;
            let max_pubs = guard.limits.retained_publications;
            if next_count > max_pubs {
                return Err(self
                    .fail_closed_resource_limit(
                        &mut guard,
                        "retained_publications",
                        next_count,
                        max_pubs,
                    )
                    .into());
            }

            let next_bytes = guard.retained_shm_bytes.checked_add(file_len).ok_or(
                PublicationError::ArithmeticOverflow {
                    context: "retained_shm_bytes",
                },
            )?;
            let max_bytes = guard.limits.retained_shm_bytes;
            if next_bytes > max_bytes {
                return Err(self
                    .fail_closed_resource_limit(
                        &mut guard,
                        "retained_shm_bytes",
                        next_bytes,
                        max_bytes,
                    )
                    .into());
            }
        }

        // Write full immutable generation file outside the publish lock using create-new.
        {
            let (mut file, _id) = match create_new_private_file(&gen_path, file_len) {
                Ok(v) => v,
                Err(err) => {
                    self.invalidate_with_cause(
                        Invalidation::IoFailure,
                        "publish_create_generation_file",
                    );
                    return Err(err.into());
                }
            };
            if let Err(err) = file
                .write_all(prepared.as_bytes())
                .and_then(|()| file.flush())
            {
                drop(file);
                let _ = fs::remove_file(&gen_path);
                self.invalidate_with_cause(
                    Invalidation::IoFailure,
                    "publish_write_generation_file",
                );
                return Err(PublicationError::Io(err).into());
            }
            if let Some(t) = timing_out.as_deref_mut() {
                t.t_file_done = monotonic_now_ns().ok();
            }
            // Ordering: `create_new_private_file` sets 0600 at creation with no later `chmod`;
            // grant the consumer ACL on the open fd before closing to avoid path TOCTOU.
            if let Err(err) = grant_consumer_access(AccessTarget::File(&file), self.consumer_uid) {
                drop(file);
                let _ = fs::remove_file(&gen_path);
                self.invalidate_with_cause(Invalidation::IoFailure, "publish_grant_generation_acl");
                return Err(err.into());
            }
            drop(file);
            if let Some(t) = timing_out.as_deref_mut() {
                t.t_acl_done = monotonic_now_ns().ok();
            }
        }

        // Deterministic P0-01 test barrier between `verify_shared` + file write and final Release.
        #[cfg(any(test, feature = "lsb-test-hooks"))]
        self.fire_pre_release_hook(gen_num, is_bootstrap);

        // Re-check preconditions & install immutable descriptor under the publish lock.
        let mut guard = self.pins.lock().map_err(|_| {
            let _ = fs::remove_file(&gen_path);
            PublicationError::SourceUnhealthy {
                reason: "publish pin registry mutex poisoned",
            }
        })?;
        if let Err(err) = self.check_publish_preconditions(
            &guard,
            &prepared,
            is_bootstrap,
            expected_revocation_obligation_seq,
        ) {
            let _ = fs::remove_file(&gen_path);
            return Err(err);
        }

        guard.reclaim_unpinned_old(file_len);
        let next_count = (guard.retained.len() as u64).saturating_add(1);
        let next_bytes = guard.retained_shm_bytes.saturating_add(file_len);
        let max_pubs = guard.limits.retained_publications;
        let max_bytes = guard.limits.retained_shm_bytes;
        if next_count > max_pubs {
            let _ = fs::remove_file(&gen_path);
            return Err(self
                .fail_closed_resource_limit(
                    &mut guard,
                    "retained_publications",
                    next_count,
                    max_pubs,
                )
                .into());
        }
        if next_bytes > max_bytes {
            let _ = fs::remove_file(&gen_path);
            return Err(self
                .fail_closed_resource_limit(
                    &mut guard,
                    "retained_shm_bytes",
                    next_bytes,
                    max_bytes,
                )
                .into());
        }

        // Deterministic N0-01 test barrier AFTER `check_publish_preconditions`'s final atomic
        // reads and BEFORE the single commit-point CAS + `control.publish_generation`.
        // `pins.lock()` is held here, proving revocation callbacks remain non-blocking.
        #[cfg(any(test, feature = "lsb-test-hooks"))]
        self.fire_post_check_pre_commit_hook(gen_num, is_bootstrap);

        // N0-01 single commit-point arbitration on `publish_state` under `pins.lock()`:
        //   W1: CAS `IDLE|s -> COMMITTING|s` (fails if any callback already bumped seq).
        //   W2: load `in_flight_revocations == 0` (catches any callback between C1 and C2).
        // Failing either W1 or W2 aborts BEFORE `control.publish_generation`, so neither
        // `latest_generation`, `Ready`, nor `Pin` ever exposes `gen_num`.
        let expected_idle = expected_revocation_obligation_seq & PUBLISH_STATE_SEQ_MASK;
        let committing_word = PUBLISH_STATE_COMMITTING | expected_idle;
        if self
            .publish_state
            .compare_exchange(
                expected_idle,
                committing_word,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
        {
            let _ = fs::remove_file(&gen_path);
            return Err(PublishAttemptError::RevocationObligationPending);
        }
        if self.in_flight_revocations.load(Ordering::SeqCst) > 0 {
            self.publish_state.fetch_and(
                !(PUBLISH_STATE_COMMITTING | PUBLISH_STATE_REVOKED_DURING_COMMIT),
                Ordering::SeqCst,
            );
            let _ = fs::remove_file(&gen_path);
            return Err(PublishAttemptError::RevocationObligationPending);
        }

        if let Some(t) = timing_out.as_deref_mut() {
            t.t_release_before = monotonic_now_ns().ok();
        }
        // Release-store latest_generation, and CatchingUp -> Ready for BootstrapRoot.
        self.control.publish_generation(gen_num, is_bootstrap);
        if let Some(t) = timing_out {
            t.t_release_after = monotonic_now_ns().ok();
        }

        // Deterministic N0-01 test barrier inside COMMITTING (after `publish_generation` and
        // before exit-CAS while `pins.lock()` is still held).
        #[cfg(any(test, feature = "lsb-test-hooks"))]
        self.fire_during_commit_hook(gen_num, is_bootstrap);

        // W4: exit COMMITTING and verify no revocation arrived during W3. If any revocation
        // touched `publish_state` or incremented `in_flight_revocations` during COMMITTING,
        // invalidate the epoch in `control.shm` immediately BEFORE releasing `pins.lock()` and
        // omit `gen_num` from `guard.retained` so no reader can ever `pin_generation(gen_num)`.
        let clean_exit = self
            .publish_state
            .compare_exchange(
                committing_word,
                expected_idle,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok();
        let saw_in_flight_after = self.in_flight_revocations.load(Ordering::SeqCst) > 0;
        if !clean_exit || saw_in_flight_after {
            self.publish_state.fetch_and(
                !(PUBLISH_STATE_COMMITTING | PUBLISH_STATE_REVOKED_DURING_COMMIT),
                Ordering::SeqCst,
            );
            let _ = fs::remove_file(&gen_path);
            let rev = self.invalidate_under_pins(
                &mut guard,
                Invalidation::SourceChanged,
                "publish_revocation_admitted_during_commit",
            );
            return Err(PublicationError::Revoked {
                reason: Invalidation::SourceChanged,
                revocation_epoch: rev,
            }
            .into());
        }

        guard.retained.insert(
            gen_num,
            RetainedGeneration {
                file_len,
                publication_id: identity.publication_id,
                path: gen_path,
                pin_count: 0,
            },
        );
        guard.retained_shm_bytes = next_bytes;
        if is_bootstrap && guard.first_generation.is_none() {
            guard.first_generation = Some(gen_num);
        }
        guard.latest_generation = gen_num;
        guard.last_publication_id = Some(identity.publication_id);
        if is_bootstrap {
            self.ready.store(true, Ordering::Release);
        }
        Ok(identity)
    }

    pub fn pin_generation(
        &self,
        session_id: u64,
        req_source_digest: &[u8; 32],
        generation: u64,
        expected_publication_id: &[u8; 32],
    ) -> Result<PinAck, PublicationError> {
        let mut guard = self
            .pins
            .lock()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "publish pin registry mutex poisoned",
            })?;
        let snap = self.control.read_snapshot();
        if guard.revoked
            || self.is_revoked()
            || snap.state == Some(ControlState::Invalid)
            || snap.fatal_code != 0
        {
            let reason = Invalidation::from_code(snap.fatal_code)
                .or(guard.fatal_reason)
                .unwrap_or(Invalidation::SourceChanged);
            return Err(PublicationError::Revoked {
                reason,
                revocation_epoch: snap.revocation_epoch,
            });
        }
        if *req_source_digest != guard.source_digest {
            return Err(PublicationError::SourceMismatch);
        }
        // P1-10: reader Pin eligibility requires the owner-approved Ready ACK for this epoch.
        if !self.is_owner_ready_approved() {
            return Err(PublicationError::NotReady {
                state: snap.state_raw,
            });
        }
        // N0-01: refuse Pin while a commit is active, a commit-race revocation was flagged, or
        // any admitted revocation obligation has not yet been processed by the worker.
        let gate = self.publish_state.load(Ordering::SeqCst);
        let in_flight = self.in_flight_revocations.load(Ordering::SeqCst);
        if (gate & (PUBLISH_STATE_COMMITTING | PUBLISH_STATE_REVOKED_DURING_COMMIT)) != 0
            || in_flight > 0
        {
            let snap_after = self.control.read_snapshot();
            if guard.revoked
                || self.is_revoked()
                || snap_after.state == Some(ControlState::Invalid)
                || snap_after.fatal_code != 0
            {
                let reason = Invalidation::from_code(snap_after.fatal_code)
                    .or(guard.fatal_reason)
                    .unwrap_or(Invalidation::SourceChanged);
                return Err(PublicationError::Revoked {
                    reason,
                    revocation_epoch: snap_after.revocation_epoch,
                });
            }
            return Err(PublicationError::NotReady {
                state: snap_after.state_raw,
            });
        }
        // Re-check revocation after observing `in_flight == 0` so a revocation that invalidated
        // the epoch and then decremented `in_flight` to 0 cannot slip past `pin_generation`.
        let snap_after = self.control.read_snapshot();
        if guard.revoked
            || self.is_revoked()
            || snap_after.state == Some(ControlState::Invalid)
            || snap_after.fatal_code != 0
        {
            let reason = Invalidation::from_code(snap_after.fatal_code)
                .or(guard.fatal_reason)
                .unwrap_or(Invalidation::SourceChanged);
            return Err(PublicationError::Revoked {
                reason,
                revocation_epoch: snap_after.revocation_epoch,
            });
        }

        // P1-10: reader quota binds to the connection lifetime, NOT to the last ReleasePin.
        let is_new_reader = !guard.active_readers.contains_key(&session_id);
        if is_new_reader && (guard.active_readers.len() as u64) >= guard.limits.readers {
            return Err(PublicationError::ResourceLimit {
                resource: "readers",
                current: (guard.active_readers.len() as u64).saturating_add(1),
                limit: guard.limits.readers,
            });
        }
        let current_pins = guard.active_readers.get(&session_id).copied().unwrap_or(0) as u64;
        if current_pins >= guard.limits.pins_per_reader {
            return Err(PublicationError::ResourceLimit {
                resource: "pins_per_reader",
                current: current_pins.saturating_add(1),
                limit: guard.limits.pins_per_reader,
            });
        }

        let Some(desc) = guard.retained.get_mut(&generation) else {
            return Err(PublicationError::PublicationGone { generation });
        };
        if *expected_publication_id != [0u8; 32] && desc.publication_id != *expected_publication_id
        {
            return Err(PublicationError::PublicationIdMismatch);
        }
        desc.pin_count = desc.pin_count.saturating_add(1);
        let file_len = desc.file_len;
        let publication_id = desc.publication_id;
        let pin_id = guard.next_pin_id;
        guard.next_pin_id = guard.next_pin_id.saturating_add(1);
        guard.active_pins.insert(pin_id, (session_id, generation));
        *guard.active_readers.entry(session_id).or_insert(0) += 1;

        Ok(PinAck {
            pin_id,
            generation,
            file_len,
            publication_id,
        })
    }

    pub fn release_pin(&self, session_id: u64, pin_id: u64) -> Result<(), PublicationError> {
        let mut guard = self
            .pins
            .lock()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "publish pin registry mutex poisoned",
            })?;
        let Some(&(owner_sid, generation)) = guard.active_pins.get(&pin_id) else {
            return Err(PublicationError::UnknownPin { pin_id });
        };
        if owner_sid != session_id {
            return Err(PublicationError::UnknownPin { pin_id });
        }
        guard.active_pins.remove(&pin_id);
        if let Some(desc) = guard.retained.get_mut(&generation) {
            desc.pin_count = desc.pin_count.saturating_sub(1);
        }
        if let Some(count) = guard.active_readers.get_mut(&session_id) {
            *count = count.saturating_sub(1);
            // P1-10: keep `session_id` registered in `active_readers` for the lifetime of the
            // connection (removed only in `release_reader_session` on Close / disconnect) so
            // resident readers cannot exceed `limits.readers` by taking turns pinning.
        }
        Ok(())
    }

    pub fn release_reader_session(&self, session_id: u64) {
        if let Ok(mut guard) = self.pins.lock() {
            guard.release_session_pins(session_id);
        }
    }

    fn check_publish_preconditions(
        &self,
        guard: &PinRegistryState,
        prepared: &solana_shm_accounts::publication::PreparedGeneration,
        is_bootstrap: bool,
        expected_revocation_obligation_seq: u64,
    ) -> Result<(), PublishAttemptError> {
        let snap = self.control.read_snapshot();
        if guard.revoked
            || self.is_revoked()
            || snap.state == Some(ControlState::Invalid)
            || snap.fatal_code != 0
        {
            let reason = Invalidation::from_code(snap.fatal_code)
                .or(guard.fatal_reason)
                .unwrap_or(Invalidation::SourceChanged);
            return Err(PublicationError::Revoked {
                reason,
                revocation_epoch: snap.revocation_epoch,
            }
            .into());
        }
        if prepared.validated().publication().revocation_epoch != snap.revocation_epoch {
            return Err(PublicationError::Revoked {
                reason: Invalidation::SourceChanged,
                revocation_epoch: snap.revocation_epoch,
            }
            .into());
        }
        let expected_gen =
            guard
                .latest_generation
                .checked_add(1)
                .ok_or(PublicationError::ArithmeticOverflow {
                    context: "next_generation",
                })?;
        if prepared.identity().generation != expected_gen {
            return Err(PublicationError::GenerationMismatch {
                expected: expected_gen,
                actual: prepared.identity().generation,
            }
            .into());
        }
        if is_bootstrap {
            if snap.state != Some(ControlState::CatchingUp) || guard.latest_generation != 0 {
                return Err(PublicationError::NotReady {
                    state: snap.state_raw,
                }
                .into());
            }
        } else {
            if snap.state != Some(ControlState::Ready) {
                return Err(PublicationError::NotReady {
                    state: snap.state_raw,
                }
                .into());
            }
            let Some(expected_parent) = guard.last_publication_id else {
                return Err(PublicationError::InvalidCompletionRecord {
                    reason: "Descendant published without prior parent publication",
                }
                .into());
            };
            if prepared.validated().completion().parent_publication_id != expected_parent {
                return Err(PublicationError::PublicationIdMismatch.into());
            }
        }
        // P0-01: reject with a non-fatal retryable outcome if any revocation obligation
        // (`DeadSlot` / `ClearedBank`) was admitted after the worker snapshotted
        // `revocation_obligation_seq` or is still in flight.
        if self.revocation_obligation_seq() != expected_revocation_obligation_seq
            || self.in_flight_revocations() > 0
        {
            return Err(PublishAttemptError::RevocationObligationPending);
        }
        Ok(())
    }

    fn invalidate_under_pins(
        &self,
        guard: &mut PinRegistryState,
        reason: Invalidation,
        trigger: &'static str,
    ) -> u64 {
        let mut won_first_cause = false;
        let &(winning_reason, winning_trigger, winning_ctx) = self.first_cause.get_or_init(|| {
            won_first_cause = true;
            (reason, trigger, None)
        });
        self.revocation_episode.mark_revoking();
        let rev = self.control.invalidate(winning_reason);
        if won_first_cause {
            let now_ns = monotonic_now_ns().unwrap_or(0);
            self.revocation_log.activate_episode_with_context(
                Arc::clone(&self.revocation_episode),
                rev,
                winning_reason,
                winning_trigger,
                winning_ctx,
                now_ns,
            );
        }
        self.revoked.store(true, Ordering::Release);
        self.ready.store(false, Ordering::Release);
        self.owner_ready_approved.store(false, Ordering::Release);
        guard.revoked = true;
        if guard.fatal_reason.is_none() {
            guard.fatal_reason = Some(winning_reason);
        }
        rev
    }

    fn fail_closed_resource_limit(
        &self,
        guard: &mut PinRegistryState,
        resource: &'static str,
        current: u64,
        limit: u64,
    ) -> PublicationError {
        let _ = self.invalidate_under_pins(guard, Invalidation::ResourceLimit, resource);
        PublicationError::ResourceLimit {
            resource,
            current,
            limit,
        }
    }
}

/// Configuration validated at startup for `PublicationRegistry`.
#[derive(Debug, Clone)]
pub struct PublicationRegistryConfig {
    pub data_root: PathBuf,
    pub consumer_uid: u32,
    pub source: SourceRecord,
    pub configured_limits: Limits,
    pub extra_caps: ExtraBudgetCaps,
}

/// Returned from atomic epoch registration so the caller can hand receivers to the worker thread.
pub struct RegisteredEpochBundle {
    pub ack: RegistrationAck,
    pub epoch: Arc<ActiveEpoch>,
    pub intake: Arc<EpochIntake>,
    pub intake_rx: crossbeam_channel::Receiver<IntakeEvent>,
    pub control_rx: crossbeam_channel::Receiver<ControlEvent>,
}

type TestPauseHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug)]
struct RegistryState {
    last_epoch: u64,
    sampled_slot_high: u64,
    active_owner_session: Option<u64>,
    active_epoch: Option<Arc<ActiveEpoch>>,
    active_intake: Option<Arc<EpochIntake>>,
    retired_epochs: Vec<Arc<ActiveEpoch>>,
    source_shutdown: bool,
}

/// Linearizes callback watermarks, `ingress_seq`, owner registration, intake installation,
/// per-bank account admission/fence, and epoch invalidation (§2.2.2, P1-02, P1-03).
pub struct PublicationRegistry {
    data_root: PathBuf,
    source_dir: PathBuf,
    consumer_uid: u32,
    source: SourceRecord,
    source_digest: [u8; 32],
    configured_limits: Limits,
    extra_caps: ExtraBudgetCaps,
    callback_slot_high_water: AtomicU64,
    ingress_seq: AtomicU64,
    active_epoch_num: AtomicU64,
    active_or_registering: AtomicUsize,
    revocation_log: Arc<RevocationLogTracker>,
    state: Mutex<RegistryState>,
    test_after_sample_s_hook: Mutex<Option<TestPauseHook>>,
    test_after_admit_seq_hook: Mutex<Option<TestPauseHook>>,
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    test_pre_release_hook: PreReleaseHookSlot,
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    test_post_check_pre_commit_hook: PreReleaseHookSlot,
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    test_during_commit_hook: PreReleaseHookSlot,
}

impl std::fmt::Debug for PublicationRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicationRegistry")
            .field(
                "active_epoch_num",
                &self.active_epoch_num.load(Ordering::Acquire),
            )
            .field(
                "callback_slot_high_water",
                &self.callback_slot_high_water.load(Ordering::Acquire),
            )
            .finish()
    }
}

impl PublicationRegistry {
    pub fn new(config: PublicationRegistryConfig) -> Result<Self, PublicationError> {
        config.configured_limits.validate()?;
        config.extra_caps.validate()?;

        if config.data_root == Path::new("/dev/shm/solana-tsw-accounts") {
            return Err(PublicationError::UnsafePath {
                reason: "publication data_root must never reuse legacy v1 SHM path",
            });
        }

        // Enforce UID ownership capability up front (§2.1): never open group/world permissions.
        let euid = current_euid();
        if euid != config.consumer_uid && euid != 0 {
            return Err(PublicationError::PeerRejected {
                expected_uid: config.consumer_uid,
                actual_uid: euid,
            });
        }

        ensure_private_dir(&config.data_root)?;
        // Ordering: `ensure_private_dir` unconditionally chmods 0700 (even when `data_root` is
        // reused across reloads), which rewrites the POSIX ACL mask. Grant access strictly after
        // `ensure_private_dir` via an `O_DIRECTORY | O_NOFOLLOW` descriptor.
        let data_root_dir = open_private_dir(&config.data_root)?;
        grant_consumer_access(AccessTarget::Dir(&data_root_dir), config.consumer_uid)?;
        let source_dir = config
            .data_root
            .join(format_source_dir_name(&config.source.source_uuid));
        ensure_private_dir(&source_dir)?;
        // Ordering: `ensure_private_dir` chmods 0700, rewriting the ACL mask; grant strictly after.
        let source_dir_fd = open_private_dir(&source_dir)?;
        grant_consumer_access(AccessTarget::Dir(&source_dir_fd), config.consumer_uid)?;

        let source_bytes = encode_source(&config.source);
        let source_digest = domain_hash("source", &source_bytes);

        Ok(Self {
            data_root: config.data_root,
            source_dir,
            consumer_uid: config.consumer_uid,
            source: config.source,
            source_digest,
            configured_limits: config.configured_limits,
            extra_caps: config.extra_caps,
            callback_slot_high_water: AtomicU64::new(0),
            ingress_seq: AtomicU64::new(0),
            active_epoch_num: AtomicU64::new(0),
            active_or_registering: AtomicUsize::new(0),
            revocation_log: Arc::new(RevocationLogTracker::new(config.source.source_uuid)),
            state: Mutex::new(RegistryState {
                last_epoch: 0,
                sampled_slot_high: 0,
                active_owner_session: None,
                active_epoch: None,
                active_intake: None,
                retired_epochs: Vec::new(),
                source_shutdown: false,
            }),
            test_after_sample_s_hook: Mutex::new(None),
            test_after_admit_seq_hook: Mutex::new(None),
            #[cfg(any(test, feature = "lsb-test-hooks"))]
            test_pre_release_hook: PreReleaseHookSlot::default(),
            #[cfg(any(test, feature = "lsb-test-hooks"))]
            test_post_check_pre_commit_hook: PreReleaseHookSlot::default(),
            #[cfg(any(test, feature = "lsb-test-hooks"))]
            test_during_commit_hook: PreReleaseHookSlot::default(),
        })
    }

    /// Installs a deterministic synchronization hook invoked inside `publish_verified_with_timing`
    /// after `verify_shared` + generation file write and right before the final `pins.lock()` and
    /// Release-store (P0-01 testing; compiled only under `test` or `lsb-test-hooks`).
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    pub fn set_pre_release_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn(u64, bool) + Send + Sync>>,
    ) {
        if let Ok(mut guard) = self.test_pre_release_hook.0.lock() {
            *guard = hook;
        }
    }

    /// Installs a deterministic barrier invoked inside `publish_verified_with_timing` AFTER
    /// `check_publish_preconditions`'s final atomic reads and BEFORE the single commit-point CAS
    /// and `control.publish_generation`, while holding `pins.lock()` (N0-01 testing; compiled only
    /// under `test` or `lsb-test-hooks`).
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    pub fn set_post_check_pre_commit_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn(u64, bool) + Send + Sync>>,
    ) {
        if let Ok(mut guard) = self.test_post_check_pre_commit_hook.0.lock() {
            *guard = hook;
        }
    }

    /// Installs a deterministic barrier invoked inside `publish_verified_with_timing` AFTER
    /// `control.publish_generation` and BEFORE the exit-commit CAS while `pins.lock()` is still
    /// held (N0-01 testing; compiled only under `test` or `lsb-test-hooks`).
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    pub fn set_during_commit_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn(u64, bool) + Send + Sync>>,
    ) {
        if let Ok(mut guard) = self.test_during_commit_hook.0.lock() {
            *guard = hook;
        }
    }

    /// Installs a deterministic synchronization hook invoked inside registration after sampling
    /// `S` and before installing the new epoch/intake (P1-02 testing).
    pub fn set_after_sample_s_hook_for_test(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Ok(mut guard) = self.test_after_sample_s_hook.lock() {
            *guard = hook;
        }
    }

    /// Installs a deterministic synchronization hook invoked inside account admission right after
    /// the `(seq, gate)` linearization point and before budget/commit (P1-03 testing).
    pub fn set_after_admit_seq_hook_for_test(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Ok(mut guard) = self.test_after_admit_seq_hook.lock() {
            *guard = hook;
        }
    }

    fn fire_after_sample_s_hook(&self) {
        let hook = self
            .test_after_sample_s_hook
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(Arc::clone));
        if let Some(h) = hook {
            h();
        }
    }

    pub(crate) fn fire_after_admit_seq_hook(&self) {
        let hook = self
            .test_after_admit_seq_hook
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(Arc::clone));
        if let Some(h) = hook {
            h();
        }
    }

    #[must_use]
    pub const fn source(&self) -> &SourceRecord {
        &self.source
    }

    #[must_use]
    pub const fn source_digest(&self) -> [u8; 32] {
        self.source_digest
    }

    #[must_use]
    pub const fn configured_limits(&self) -> Limits {
        self.configured_limits
    }

    #[must_use]
    pub const fn consumer_uid(&self) -> u32 {
        self.consumer_uid
    }

    #[must_use]
    pub const fn revocation_log(&self) -> &Arc<RevocationLogTracker> {
        &self.revocation_log
    }

    #[must_use]
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    #[must_use]
    pub fn source_dir(&self) -> &Path {
        &self.source_dir
    }

    #[must_use]
    pub fn callback_slot_high_water(&self) -> u64 {
        self.callback_slot_high_water.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn current_ingress_seq(&self) -> u64 {
        self.ingress_seq.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn active_epoch_number(&self) -> u64 {
        self.active_epoch_num.load(Ordering::Acquire)
    }

    /// Lock-free callback watermark update called at callback ingress before owner/filter checks.
    pub fn observe_callback(&self, slot: u64) {
        self.callback_slot_high_water
            .fetch_max(slot, Ordering::SeqCst);
    }

    /// Allocates the next strictly monotonic ingress sequence number and records `slot`.
    pub fn next_ingress_seq(&self, slot: u64) -> Result<u64, PublicationError> {
        self.observe_callback(slot);
        let prev = self
            .ingress_seq
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_add(1))
            .map_err(|_| PublicationError::ArithmeticOverflow {
                context: "ingress_seq",
            })?;
        Ok(prev + 1)
    }

    /// Returns a snapshot of the active epoch (if any).
    pub fn active_epoch(&self) -> Option<Arc<ActiveEpoch>> {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.active_epoch.as_ref().map(Arc::clone))
    }

    /// Returns a snapshot of the active epoch's intake (if any).
    pub fn active_intake(&self) -> Option<Arc<EpochIntake>> {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.active_intake.as_ref().map(Arc::clone))
    }

    /// Returns whether an epoch is active or currently in registration (Dekker fast-path check).
    #[inline]
    pub(crate) fn has_active_or_registering(&self) -> bool {
        self.active_or_registering.load(Ordering::SeqCst) > 0
    }

    /// Linearizes callback admission with registration under the same short critical section (§2.2.2).
    pub fn admit_sequence_point(
        &self,
        slot: u64,
    ) -> Result<(u64, Option<Arc<ActiveEpoch>>), PublicationError> {
        self.observe_callback(slot);
        let mut guard = self
            .state
            .lock()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "publication registry mutex poisoned",
            })?;
        guard.sampled_slot_high = guard.sampled_slot_high.max(slot);
        let seq = self.next_ingress_seq(slot)?;
        let active = guard.active_epoch.as_ref().map(Arc::clone);
        Ok((seq, active))
    }

    /// Atomically sequences a callback and runs `f` with the active [`EpochIntake`] under the
    /// single registration/admission linearization lock (P1-02 / P1-03).
    pub(crate) fn with_linearized_intake<R>(
        &self,
        slot: u64,
        f: impl FnOnce(u64, Option<&Arc<EpochIntake>>) -> Result<R, PublicationError>,
    ) -> Result<R, PublicationError> {
        self.observe_callback(slot);
        if !self.has_active_or_registering() {
            return f(0, None);
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "publication registry mutex poisoned",
            })?;
        guard.sampled_slot_high = guard.sampled_slot_high.max(slot);
        let seq = self.next_ingress_seq(slot)?;
        f(seq, guard.active_intake.as_ref())
    }

    /// Registers a new manifest coverage epoch and installs its prepared [`EpochIntake`] at the
    /// exact same ordering point as sampling `S` (P1-02 / §2.2.2).
    pub fn register_for_session(
        &self,
        owner_session_id: Option<u64>,
        request: RegisterManifest,
    ) -> Result<RegisteredEpochBundle, PublicationError> {
        if request.expected_source_digest != self.source_digest {
            return Err(PublicationError::SourceMismatch);
        }

        let negotiated_limits = negotiate_limits(self.configured_limits, request.requested_limits)?;
        validate_manifest(&request.manifest, &negotiated_limits)?;
        let manifest_digest = compute_manifest_digest(&request.manifest)?;
        let limits_digest = hash_limits(&negotiated_limits);
        let keys: Vec<[u8; 32]> = request.manifest.iter().map(|m| m.key).collect();

        // Prepare bounded queues, budgets, and key lookup table BEFORE entering the critical
        // section and BEFORE sampling S (P1-02).
        let budgets = Arc::new(LsBudgets::new(negotiated_limits, self.extra_caps)?);
        let intake_cap = usize::try_from(negotiated_limits.intake_jobs).map_err(|_| {
            PublicationError::ArithmeticOverflow {
                context: "intake_jobs_capacity",
            }
        })?;
        let control_cap = usize::try_from(budgets.control_queue_jobs.limit()).map_err(|_| {
            PublicationError::ArithmeticOverflow {
                context: "control_queue_jobs_capacity",
            }
        })?;
        let (intake_tx, intake_rx) = crossbeam_channel::bounded(intake_cap.max(1));
        let (control_tx, control_rx) = crossbeam_channel::bounded(control_cap.max(1));
        let mut key_index = HashMap::with_capacity(request.manifest.len());
        for (idx, entry) in request.manifest.iter().enumerate() {
            key_index.insert(entry.key, idx);
        }

        let mut guard = self
            .state
            .lock()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "publication registry mutex poisoned",
            })?;

        if guard.source_shutdown {
            return Err(PublicationError::Revoked {
                reason: Invalidation::SourceChanged,
                revocation_epoch: 0,
            });
        }

        // Reject concurrent owner while an active non-invalid epoch exists (§2.2.2).
        if let Some(ref existing) = guard.active_epoch {
            if !existing.is_revoked() {
                return Err(PublicationError::SessionBusy);
            }
        }

        // Require exact match against `guard.last_epoch` only when the caller declares a non-zero
        // prior epoch. `previous_epoch == 0` denotes a stateless fresh-process cold registration
        // and is allowed only when no live (non-revoked) owner exists (enforced by the
        // `SessionBusy` check above). Allocation below remains strictly monotonic
        // (`last_epoch + 1`) with a new `coverage-*` directory (`O_CREAT | O_EXCL`) and a full
        // `CatchingUp` baseline; stale non-zero `previous_epoch` values still fail closed with
        // `EpochMismatch`.
        if request.previous_epoch != 0 && request.previous_epoch != guard.last_epoch {
            return Err(PublicationError::EpochMismatch {
                expected: guard.last_epoch,
                actual: request.previous_epoch,
            });
        }

        // Dekker barrier (SeqCst): force any concurrent callback that observes `slot > S` to enter
        // `self.state.lock()` and wait until S, epoch, manifest, and intake are all installed.
        struct RegisteringGuard<'a> {
            counter: &'a AtomicUsize,
            committed: bool,
        }
        impl Drop for RegisteringGuard<'_> {
            fn drop(&mut self) {
                if !self.committed {
                    self.counter.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }
        self.active_or_registering.fetch_add(1, Ordering::SeqCst);
        let mut reg_guard = RegisteringGuard {
            counter: &self.active_or_registering,
            committed: false,
        };

        // Linearization point: sample callback slot high-water S and ingress_seq under lock.
        let s = self
            .callback_slot_high_water
            .load(Ordering::SeqCst)
            .max(guard.sampled_slot_high);
        guard.sampled_slot_high = s;
        let _ = s
            .checked_add(1)
            .ok_or(PublicationError::ArithmeticOverflow {
                context: "activation_slot_plus_one",
            })?;
        let activation_seq = self.ingress_seq.load(Ordering::SeqCst);

        // Deterministic P1-02 test hook: pause AFTER sampling S and BEFORE installing intake.
        self.fire_after_sample_s_hook();

        let coverage_epoch =
            guard
                .last_epoch
                .checked_add(1)
                .ok_or(PublicationError::ArithmeticOverflow {
                    context: "coverage_epoch",
                })?;

        // Ensure any previous epoch control file is Invalid and move it to retired cleanup (P1-08).
        if let Some(old_epoch) = guard.active_epoch.take() {
            if !old_epoch.is_revoked() {
                old_epoch.invalidate_with_cause(
                    Invalidation::CoverageChanged,
                    "register_superseded_previous_epoch",
                );
            }
            guard.retired_epochs.push(old_epoch);
        }
        guard.active_intake = None;
        guard
            .retired_epochs
            .retain(|ep| !ep.cleanup_revoked_files());

        let coverage_dir = self
            .source_dir
            .join(format_coverage_dir_name(coverage_epoch));
        ensure_private_dir(&coverage_dir)?;
        // Ordering: `ensure_private_dir` chmods 0700, rewriting the ACL mask; grant strictly after.
        let coverage_dir_fd = open_private_dir(&coverage_dir)?;
        grant_consumer_access(AccessTarget::Dir(&coverage_dir_fd), self.consumer_uid)?;

        let control_path = coverage_dir.join("control.shm");
        let now_ns = monotonic_now_ns()?;
        let control = ControlRegionWriter::create_new(
            &control_path,
            self.source.source_uuid,
            self.source.os_boot_id,
            coverage_epoch,
            manifest_digest,
            &keys,
            now_ns,
        )?;
        // Ordering: `ControlRegionWriter::create_new` creates 0600 via `create_new_private_file`
        // with no later `chmod`. Re-open with `O_NOFOLLOW`, verify exact `(dev, ino, len)`, and
        // grant the consumer ACL on the fd.
        let control_grant_res = (|| -> Result<(), PublicationError> {
            let (control_file, _id) =
                open_readonly_regular_file(&control_path, Some(control.file_identity().len))?;
            check_fd_identity(&control_file, control.file_identity())?;
            grant_consumer_access(AccessTarget::File(&control_file), self.consumer_uid)
        })();
        if let Err(err) = control_grant_res {
            drop(control);
            let _ = fs::remove_file(&control_path);
            return Err(err);
        }

        let key_count_u32 = u32::try_from(request.manifest.len()).map_err(|_| {
            PublicationError::ArithmeticOverflow {
                context: "manifest_key_count",
            }
        })?;

        let mut coverage = CoverageRecord {
            coverage_epoch,
            activation_slot_exclusive: s,
            activation_seq,
            registration_request_id: request.request_id,
            manifest_digest,
            ack_digest: [0u8; 32],
            limits_digest,
            baseline_digest: [0u8; 32],
            schema_id: schema_id(),
            key_count: key_count_u32,
            baseline_count: 0,
            flags: COVERAGE_FLAG_FULL_MANIFEST_PRE_DROP,
            anchor_slot: 0,
            anchor_bank_id: 0,
            anchor_last_blockhash: [0u8; 32],
        };
        coverage.ack_digest = compute_ack_digest(&self.source, &negotiated_limits, &coverage);

        let revocation_episode = Arc::new(RevocationEpisode::new(
            self.source.source_uuid,
            coverage_epoch,
        ));
        let active = Arc::new(ActiveEpoch {
            coverage_epoch,
            activation_slot_exclusive: s,
            activation_seq,
            coverage,
            limits: negotiated_limits,
            manifest: request.manifest.clone(),
            key_index,
            coverage_dir,
            consumer_uid: self.consumer_uid,
            control,
            budgets,
            pins: Mutex::new(PinRegistryState::new(self.source_digest, negotiated_limits)),
            revocation_log: Arc::clone(&self.revocation_log),
            revocation_episode: Arc::clone(&revocation_episode),
            first_cause: OnceLock::new(),
            revoked: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            owner_ready_approved: AtomicBool::new(false),
            in_flight_revocations: AtomicU64::new(0),
            publish_state: AtomicU64::new(0),
            #[cfg(any(test, feature = "lsb-test-hooks"))]
            pre_release_hook: self.test_pre_release_hook.clone(),
            #[cfg(any(test, feature = "lsb-test-hooks"))]
            post_check_pre_commit_hook: self.test_post_check_pre_commit_hook.clone(),
            #[cfg(any(test, feature = "lsb-test-hooks"))]
            during_commit_hook: self.test_during_commit_hook.clone(),
        });
        let intake =
            EpochIntake::from_prepared_channels(Arc::clone(&active), intake_tx, control_tx);

        // Install the new epoch's pre-zeroed RevocationEpisode and flush any prior revoked
        // episode BEFORE exposing the new epoch to callbacks (P2-02).
        let _ = self
            .revocation_log
            .install_epoch_episode(revocation_episode);

        // Install epoch and intake atomically under the same lock that sampled S (P1-02).
        guard.last_epoch = coverage_epoch;
        guard.active_owner_session = owner_session_id;
        guard.active_epoch = Some(Arc::clone(&active));
        guard.active_intake = Some(Arc::clone(&intake));
        self.active_epoch_num
            .store(coverage_epoch, Ordering::SeqCst);
        reg_guard.committed = true;
        // Keep active_or_registering at 1 (avoid unbounded growth across re-registrations).
        self.active_or_registering.store(1, Ordering::SeqCst);

        let ack = RegistrationAck {
            source: self.source,
            limits: negotiated_limits,
            coverage,
            manifest: request.manifest,
        };
        Ok(RegisteredEpochBundle {
            ack,
            epoch: active,
            intake,
            intake_rx,
            control_rx,
        })
    }

    /// Invalidates the current active epoch (if any) in strict §2.2.5 order with an explicit
    /// first-cause trigger label (I2).
    pub fn invalidate_active_with_cause(
        &self,
        reason: Invalidation,
        trigger: &'static str,
    ) -> Result<(), PublicationError> {
        let active = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| PublicationError::SourceUnhealthy {
                    reason: "publication registry mutex poisoned",
                })?;
            let active = guard.active_epoch.as_ref().map(Arc::clone);
            if active.is_some() {
                guard.active_owner_session = None;
            }
            active
        };
        if let Some(epoch) = active {
            epoch.invalidate_with_cause(reason, trigger);
        }
        Ok(())
    }

    /// Invalidates the current active epoch (if any) in strict §2.2.5 order.
    pub fn invalidate_active(&self, reason: Invalidation) -> Result<(), PublicationError> {
        self.invalidate_active_with_cause(reason, "registry_invalidate_active")
    }

    /// Closes an owner session (explicit `Close`, IPC rejection, or owner socket disconnect)
    /// and revokes its epoch with the specific triggering check name (P2-02).
    pub fn close_owner_session_with_cause(
        &self,
        session_id: u64,
        reason: Invalidation,
        trigger: &'static str,
    ) -> Result<bool, PublicationError> {
        let owned_epoch = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| PublicationError::SourceUnhealthy {
                    reason: "publication registry mutex poisoned",
                })?;
            if guard.active_owner_session == Some(session_id) {
                guard.active_owner_session = None;
                guard.active_epoch.as_ref().map(Arc::clone)
            } else {
                None
            }
        };
        if let Some(epoch) = owned_epoch {
            epoch.invalidate_with_cause(reason, trigger);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Closes an owner session using the default `"owner_session_closed"` trigger label.
    pub fn close_owner_session(
        &self,
        session_id: u64,
        reason: Invalidation,
    ) -> Result<bool, PublicationError> {
        self.close_owner_session_with_cause(session_id, reason, "owner_session_closed")
    }

    /// Returns whether `session_id` is currently the active manifest owner.
    #[must_use]
    pub fn is_owner_session(&self, session_id: u64) -> bool {
        self.state
            .lock()
            .ok()
            .is_some_and(|guard| guard.active_owner_session == Some(session_id))
    }

    /// Releases only a reader session's pins without touching the epoch's validity (§2.2.2).
    pub fn disconnect_reader_session(&self, session_id: u64) {
        if let Some(epoch) = self.active_epoch() {
            epoch.release_reader_session(session_id);
        }
        if let Ok(mut guard) = self.state.lock() {
            for ep in &guard.retired_epochs {
                ep.release_reader_session(session_id);
            }
            guard
                .retired_epochs
                .retain(|ep| !ep.cleanup_revoked_files());
        }
    }

    /// Attempts to reclaim files from all retired/revoked epochs (P1-08).
    pub fn cleanup_retired_epochs(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard
                .retired_epochs
                .retain(|ep| !ep.cleanup_revoked_files());
        }
    }

    /// Permanently marks this source shut down (plugin unload/reload) and invalidates any epoch.
    pub fn shutdown(&self) {
        let (active, mut retired) = {
            if let Ok(mut guard) = self.state.lock() {
                guard.source_shutdown = true;
                guard.active_owner_session = None;
                guard.active_intake = None;
                self.active_or_registering.store(0, Ordering::SeqCst);
                let active = guard.active_epoch.as_ref().map(Arc::clone);
                let retired = std::mem::take(&mut guard.retired_epochs);
                (active, retired)
            } else {
                (None, Vec::new())
            }
        };
        // Flush one summary line if shutting down / reloading while revoked (I2).
        let _ = self.revocation_log.on_shutdown_or_reload();
        if let Some(epoch) = active {
            epoch.invalidate_with_cause(Invalidation::SourceChanged, "producer_shutdown");
            let _ = epoch.cleanup_revoked_files();
        }
        for ep in retired.drain(..) {
            let _ = ep.cleanup_revoked_files();
        }
    }
}

fn negotiate_limits(configured: Limits, requested: Limits) -> Result<Limits, PublicationError> {
    configured.validate()?;
    requested.validate()?;

    let checks: [(&'static str, u64, u64); 16] = [
        (
            "manifest_keys",
            requested.manifest_keys,
            configured.manifest_keys,
        ),
        (
            "account_data_bytes",
            requested.account_data_bytes,
            configured.account_data_bytes,
        ),
        (
            "publication_file_bytes",
            requested.publication_file_bytes,
            configured.publication_file_bytes,
        ),
        (
            "retained_shm_bytes",
            requested.retained_shm_bytes,
            configured.retained_shm_bytes,
        ),
        (
            "retained_publications",
            requested.retained_publications,
            configured.retained_publications,
        ),
        (
            "intake_bytes",
            requested.intake_bytes,
            configured.intake_bytes,
        ),
        ("intake_jobs", requested.intake_jobs, configured.intake_jobs),
        (
            "retained_delta_bytes",
            requested.retained_delta_bytes,
            configured.retained_delta_bytes,
        ),
        (
            "pending_banks",
            requested.pending_banks,
            configured.pending_banks,
        ),
        (
            "bank_account_callbacks",
            requested.bank_account_callbacks,
            configured.bank_account_callbacks,
        ),
        (
            "bank_transactions",
            requested.bank_transactions,
            configured.bank_transactions,
        ),
        (
            "bank_entries",
            requested.bank_entries,
            configured.bank_entries,
        ),
        (
            "control_frame_bytes",
            requested.control_frame_bytes,
            configured.control_frame_bytes,
        ),
        (
            "baseline_raw_bytes",
            requested.baseline_raw_bytes,
            configured.baseline_raw_bytes,
        ),
        ("readers", requested.readers, configured.readers),
        (
            "pins_per_reader",
            requested.pins_per_reader,
            configured.pins_per_reader,
        ),
    ];

    for (field, req, cfg) in checks {
        if req > cfg {
            return Err(PublicationError::InvalidLimits {
                field,
                value: req,
                max: cfg,
            });
        }
    }
    Ok(requested)
}

fn validate_manifest(manifest: &[ManifestEntry], limits: &Limits) -> Result<(), PublicationError> {
    if manifest.is_empty() || (manifest.len() as u64) > limits.manifest_keys {
        return Err(PublicationError::InvalidLength {
            section: "manifest_keys",
            expected: limits.manifest_keys,
            actual: manifest.len() as u64,
        });
    }
    for (i, entry) in manifest.iter().enumerate() {
        if entry.roles == 0 || (entry.roles & !MANIFEST_ROLES_MASK) != 0 {
            return Err(PublicationError::UnknownFlags {
                section: "manifest_roles",
                flags: entry.roles,
            });
        }
        if entry.max_data_len > limits.account_data_bytes {
            return Err(PublicationError::InvalidLength {
                section: "manifest_max_data_len",
                expected: limits.account_data_bytes,
                actual: entry.max_data_len,
            });
        }
        if i > 0 {
            if manifest[i - 1].key == entry.key {
                return Err(PublicationError::DuplicateKey { key: entry.key });
            }
            if manifest[i - 1].key > entry.key {
                return Err(PublicationError::UnsortedKeys { index: i });
            }
        }
    }
    Ok(())
}

pub(crate) fn set_socket_permissions(
    path: &Path,
    consumer_uid: u32,
) -> Result<(), PublicationError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(PublicationError::UnsafePath {
            reason: "control socket path is a symlink",
        });
    }
    if !meta.file_type().is_socket() {
        return Err(PublicationError::UnsafePath {
            reason: "control socket path is not a unix socket",
        });
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    // Ordering: `set_permissions(0o600)` rewrites the POSIX ACL mask, so
    // `grant_consumer_access` must execute strictly after `set_permissions`.
    grant_consumer_access(AccessTarget::Socket(path), consumer_uid)?;
    Ok(())
}
