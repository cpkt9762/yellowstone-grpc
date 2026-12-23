//! LS-B coverage registration, sequencer linearization, control-region lifecycle, and Pin registry
//! (§2.1.1, §2.1.7, §2.2.2, §2.2.5).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};

use solana_shm_accounts::publication::codec::{
    compute_ack_digest, compute_manifest_digest, encode_source,
};
use solana_shm_accounts::publication::control::{
    create_new_private_file, current_euid, ensure_private_dir, format_coverage_dir_name,
    format_generation_file_name, format_source_dir_name, monotonic_now_ns, ControlRegionWriter,
    ControlSnapshot, PinAck,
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

use crate::publication::budget::{ExtraBudgetCaps, LsBudgets};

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
    pub latest_generation: u64,
    pub last_publication_id: Option<[u8; 32]>,
    pub revoked: bool,
    pub fatal_reason: Option<Invalidation>,
    pub retained: BTreeMap<u64, RetainedGeneration>,
    pub retained_shm_bytes: u64,
    pub active_readers: HashMap<u64, usize>, // session_id -> pin_count
    pub next_pin_id: u64,
    pub active_pins: HashMap<u64, (u64, u64)>, // pin_id -> (session_id, generation)
}

impl PinRegistryState {
    fn new(source_digest: [u8; 32], limits: Limits) -> Self {
        Self {
            source_digest,
            limits,
            latest_generation: 0,
            last_publication_id: None,
            revoked: false,
            fatal_reason: None,
            retained: BTreeMap::new(),
            retained_shm_bytes: 0,
            active_readers: HashMap::new(),
            next_pin_id: 1,
            active_pins: HashMap::new(),
        }
    }

    pub(crate) fn reclaim_unpinned_old(&mut self) {
        let latest = self.latest_generation;
        let to_remove: Vec<u64> = self
            .retained
            .iter()
            .filter(|&(&gen_id, desc)| gen_id != latest && desc.pin_count == 0)
            .map(|(&gen_id, _)| gen_id)
            .collect();
        for gen_id in to_remove {
            if let Some(desc) = self.retained.remove(&gen_id) {
                self.retained_shm_bytes = self.retained_shm_bytes.saturating_sub(desc.file_len);
                let _ = fs::remove_file(&desc.path);
            }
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
    revoked: AtomicBool,
    fatal_code: AtomicU64,
    ready: AtomicBool,
}

impl ActiveEpoch {
    #[must_use]
    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.is_revoked()
    }

    #[must_use]
    pub fn fatal_reason(&self) -> Option<Invalidation> {
        let code = self.fatal_code.load(Ordering::Acquire);
        if code == 0 {
            None
        } else {
            Invalidation::from_code(code)
        }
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

    /// Invalidates this epoch in strict §2.2.5 order:
    /// 1. preserve first fatal code;
    /// 2. `revocation_epoch.fetch_add(1, AcqRel)`;
    /// 3. `state.store(Invalid, Release)`.
    pub fn invalidate(&self, reason: Invalidation) -> u64 {
        let _ =
            self.fatal_code
                .compare_exchange(0, reason.code(), Ordering::AcqRel, Ordering::Acquire);
        self.revoked.store(true, Ordering::Release);
        self.ready.store(false, Ordering::Release);
        if let Ok(mut guard) = self.pins.lock() {
            guard.revoked = true;
            if guard.fatal_reason.is_none() {
                guard.fatal_reason = Some(reason);
            }
        }
        self.control.invalidate(reason)
    }

    /// Publishes a U1-verified [`VerifiedPublication`] under the single publish/pin lock
    /// (§2.1.7, P1-14). Accepts only privately constructed `VerifiedPublication` values built
    /// from producer-verified facts.
    pub fn publish_verified(
        &self,
        verified: VerifiedPublication,
    ) -> Result<PublicationIdentity, PublicationError> {
        let prepared = PublicationWriter::verify_and_prepare(verified)?;
        let identity = *prepared.identity();
        let file_len = prepared.file_len();
        let gen_num = identity.generation;
        let is_bootstrap = prepared.validated().completion().kind == CompletionKind::BootstrapRoot;

        if identity.source_uuid != self.control.source_uuid()
            || prepared.validated().source().os_boot_id != self.control.os_boot_id()
        {
            return Err(PublicationError::SourceMismatch);
        }
        if identity.coverage_epoch != self.coverage_epoch {
            return Err(PublicationError::EpochMismatch {
                expected: self.coverage_epoch,
                actual: identity.coverage_epoch,
            });
        }
        if prepared.validated().coverage().manifest_digest != self.control.manifest_digest() {
            return Err(PublicationError::ManifestMismatch);
        }

        let gen_path = self.generation_path(gen_num);
        {
            let mut guard = self
                .pins
                .lock()
                .map_err(|_| PublicationError::SourceUnhealthy {
                    reason: "publish pin registry mutex poisoned",
                })?;
            self.check_publish_preconditions(&guard, &prepared, is_bootstrap)?;

            let max_file_bytes = guard.limits.publication_file_bytes;
            if file_len > max_file_bytes {
                return Err(self.fail_closed_resource_limit(
                    &mut guard,
                    "publication_file_bytes",
                    file_len,
                    max_file_bytes,
                ));
            }

            guard.reclaim_unpinned_old();

            let next_count = (guard.retained.len() as u64).checked_add(1).ok_or(
                PublicationError::ArithmeticOverflow {
                    context: "retained_publications",
                },
            )?;
            let max_pubs = guard.limits.retained_publications;
            if next_count > max_pubs {
                return Err(self.fail_closed_resource_limit(
                    &mut guard,
                    "retained_publications",
                    next_count,
                    max_pubs,
                ));
            }

            let next_bytes = guard.retained_shm_bytes.checked_add(file_len).ok_or(
                PublicationError::ArithmeticOverflow {
                    context: "retained_shm_bytes",
                },
            )?;
            let max_bytes = guard.limits.retained_shm_bytes;
            if next_bytes > max_bytes {
                return Err(self.fail_closed_resource_limit(
                    &mut guard,
                    "retained_shm_bytes",
                    next_bytes,
                    max_bytes,
                ));
            }
        }

        // Write full immutable generation file outside the publish lock using create-new.
        {
            let (mut file, _id) = match create_new_private_file(&gen_path, file_len) {
                Ok(v) => v,
                Err(err) => {
                    self.invalidate(Invalidation::IoFailure);
                    return Err(err);
                }
            };
            if let Err(err) = file
                .write_all(prepared.as_bytes())
                .and_then(|()| file.flush())
            {
                drop(file);
                let _ = fs::remove_file(&gen_path);
                self.invalidate(Invalidation::IoFailure);
                return Err(PublicationError::Io(err));
            }
            drop(file);
            if let Err(err) = apply_owner_if_privileged(&gen_path, self.consumer_uid) {
                let _ = fs::remove_file(&gen_path);
                self.invalidate(Invalidation::IoFailure);
                return Err(err);
            }
        }

        // Re-check preconditions & install immutable descriptor under the publish lock.
        let mut guard = self.pins.lock().map_err(|_| {
            let _ = fs::remove_file(&gen_path);
            PublicationError::SourceUnhealthy {
                reason: "publish pin registry mutex poisoned",
            }
        })?;
        if let Err(err) = self.check_publish_preconditions(&guard, &prepared, is_bootstrap) {
            let _ = fs::remove_file(&gen_path);
            return Err(err);
        }

        guard.reclaim_unpinned_old();
        let next_count = (guard.retained.len() as u64).saturating_add(1);
        let next_bytes = guard.retained_shm_bytes.saturating_add(file_len);
        let max_pubs = guard.limits.retained_publications;
        let max_bytes = guard.limits.retained_shm_bytes;
        if next_count > max_pubs {
            let _ = fs::remove_file(&gen_path);
            return Err(self.fail_closed_resource_limit(
                &mut guard,
                "retained_publications",
                next_count,
                max_pubs,
            ));
        }
        if next_bytes > max_bytes {
            let _ = fs::remove_file(&gen_path);
            return Err(self.fail_closed_resource_limit(
                &mut guard,
                "retained_shm_bytes",
                next_bytes,
                max_bytes,
            ));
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
        guard.latest_generation = gen_num;
        guard.last_publication_id = Some(identity.publication_id);

        // Release-store latest_generation, and CatchingUp -> Ready for BootstrapRoot.
        self.control.publish_generation(gen_num, is_bootstrap);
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
            let reason = guard
                .fatal_reason
                .or_else(|| Invalidation::from_code(snap.fatal_code))
                .unwrap_or(Invalidation::SourceChanged);
            return Err(PublicationError::Revoked {
                reason,
                revocation_epoch: snap.revocation_epoch,
            });
        }
        if *req_source_digest != guard.source_digest {
            return Err(PublicationError::SourceMismatch);
        }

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
            if *count == 0 {
                guard.active_readers.remove(&session_id);
            }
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
    ) -> Result<(), PublicationError> {
        let snap = self.control.read_snapshot();
        if guard.revoked
            || self.is_revoked()
            || snap.state == Some(ControlState::Invalid)
            || snap.fatal_code != 0
        {
            let reason = guard
                .fatal_reason
                .or_else(|| Invalidation::from_code(snap.fatal_code))
                .unwrap_or(Invalidation::SourceChanged);
            return Err(PublicationError::Revoked {
                reason,
                revocation_epoch: snap.revocation_epoch,
            });
        }
        if prepared.validated().publication().revocation_epoch != snap.revocation_epoch {
            return Err(PublicationError::Revoked {
                reason: Invalidation::SourceChanged,
                revocation_epoch: snap.revocation_epoch,
            });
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
            });
        }
        if is_bootstrap {
            if snap.state != Some(ControlState::CatchingUp) || guard.latest_generation != 0 {
                return Err(PublicationError::NotReady {
                    state: snap.state_raw,
                });
            }
        } else {
            if snap.state != Some(ControlState::Ready) {
                return Err(PublicationError::NotReady {
                    state: snap.state_raw,
                });
            }
            let Some(expected_parent) = guard.last_publication_id else {
                return Err(PublicationError::InvalidCompletionRecord {
                    reason: "Descendant published without prior parent publication",
                });
            };
            if prepared.validated().completion().parent_publication_id != expected_parent {
                return Err(PublicationError::PublicationIdMismatch);
            }
        }
        Ok(())
    }

    fn fail_closed_resource_limit(
        &self,
        guard: &mut PinRegistryState,
        resource: &'static str,
        current: u64,
        limit: u64,
    ) -> PublicationError {
        let _ = self.fatal_code.compare_exchange(
            0,
            Invalidation::ResourceLimit.code(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.revoked.store(true, Ordering::Release);
        self.ready.store(false, Ordering::Release);
        guard.revoked = true;
        if guard.fatal_reason.is_none() {
            guard.fatal_reason = Some(Invalidation::ResourceLimit);
        }
        let _ = self.control.invalidate(Invalidation::ResourceLimit);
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

#[derive(Debug)]
struct RegistryState {
    last_epoch: u64,
    sampled_slot_high: u64,
    active_owner_session: Option<u64>,
    active_epoch: Option<Arc<ActiveEpoch>>,
    source_shutdown: bool,
}

/// Linearizes callback watermarks, `ingress_seq`, owner registration, and epoch invalidation (§2.2.2).
#[derive(Debug)]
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
    state: Mutex<RegistryState>,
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
        apply_owner_if_privileged(&config.data_root, config.consumer_uid)?;
        let source_dir = config
            .data_root
            .join(format_source_dir_name(&config.source.source_uuid));
        ensure_private_dir(&source_dir)?;
        apply_owner_if_privileged(&source_dir, config.consumer_uid)?;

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
            state: Mutex::new(RegistryState {
                last_epoch: 0,
                sampled_slot_high: 0,
                active_owner_session: None,
                active_epoch: None,
                source_shutdown: false,
            }),
        })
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
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_add(1))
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

    /// Registers a new manifest coverage epoch for `owner_session_id` (or direct API caller).
    pub fn register_for_session(
        &self,
        owner_session_id: Option<u64>,
        request: RegisterManifest,
    ) -> Result<(RegistrationAck, Arc<ActiveEpoch>), PublicationError> {
        if request.expected_source_digest != self.source_digest {
            return Err(PublicationError::SourceMismatch);
        }

        let negotiated_limits = negotiate_limits(self.configured_limits, request.requested_limits)?;
        validate_manifest(&request.manifest, &negotiated_limits)?;
        let manifest_digest = compute_manifest_digest(&request.manifest)?;
        let limits_digest = hash_limits(&negotiated_limits);
        let keys: Vec<[u8; 32]> = request.manifest.iter().map(|m| m.key).collect();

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

        if request.previous_epoch != guard.last_epoch {
            return Err(PublicationError::EpochMismatch {
                expected: guard.last_epoch,
                actual: request.previous_epoch,
            });
        }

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

        let coverage_epoch =
            guard
                .last_epoch
                .checked_add(1)
                .ok_or(PublicationError::ArithmeticOverflow {
                    context: "coverage_epoch",
                })?;

        // Ensure any previous epoch control file is Invalid before opening the new epoch.
        if let Some(old_epoch) = guard.active_epoch.take() {
            if !old_epoch.is_revoked() {
                old_epoch.invalidate(Invalidation::CoverageChanged);
            }
        }

        let coverage_dir = self
            .source_dir
            .join(format_coverage_dir_name(coverage_epoch));
        ensure_private_dir(&coverage_dir)?;
        apply_owner_if_privileged(&coverage_dir, self.consumer_uid)?;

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
        apply_owner_if_privileged(&control_path, self.consumer_uid)?;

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

        let budgets = Arc::new(LsBudgets::new(negotiated_limits, self.extra_caps)?);
        let mut key_index = HashMap::with_capacity(request.manifest.len());
        for (idx, entry) in request.manifest.iter().enumerate() {
            key_index.insert(entry.key, idx);
        }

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
            revoked: AtomicBool::new(false),
            fatal_code: AtomicU64::new(0),
            ready: AtomicBool::new(false),
        });

        guard.last_epoch = coverage_epoch;
        guard.active_owner_session = owner_session_id;
        guard.active_epoch = Some(Arc::clone(&active));
        self.active_epoch_num
            .store(coverage_epoch, Ordering::Release);

        let ack = RegistrationAck {
            source: self.source,
            limits: negotiated_limits,
            coverage,
            manifest: request.manifest,
        };
        Ok((ack, active))
    }

    /// Invalidates the current active epoch (if any) in strict §2.2.5 order.
    pub fn invalidate_active(&self, reason: Invalidation) -> Result<(), PublicationError> {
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
            epoch.invalidate(reason);
        }
        Ok(())
    }

    /// Closes an owner session (explicit `Close` or owner socket disconnect): revokes its epoch.
    pub fn close_owner_session(
        &self,
        session_id: u64,
        reason: Invalidation,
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
            epoch.invalidate(reason);
            Ok(true)
        } else {
            Ok(false)
        }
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
    }

    /// Permanently marks this source shut down (plugin unload/reload) and invalidates any epoch.
    pub fn shutdown(&self) {
        let active = {
            if let Ok(mut guard) = self.state.lock() {
                guard.source_shutdown = true;
                guard.active_owner_session = None;
                guard.active_epoch.as_ref().map(Arc::clone)
            } else {
                None
            }
        };
        if let Some(epoch) = active {
            epoch.invalidate(Invalidation::SourceChanged);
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

pub(crate) fn apply_owner_if_privileged(
    path: &Path,
    consumer_uid: u32,
) -> Result<(), PublicationError> {
    let euid = current_euid();
    if euid == 0 && consumer_uid != 0 {
        std::os::unix::fs::chown(path, Some(consumer_uid), None)?;
    }
    Ok(())
}

pub(crate) fn set_socket_permissions(
    path: &Path,
    consumer_uid: u32,
) -> Result<(), PublicationError> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    apply_owner_if_privileged(path, consumer_uid)?;
    Ok(())
}
