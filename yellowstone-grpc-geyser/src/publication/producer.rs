//! Single-threaded LS-B publication producer loop, frozen §2.2.6 public interface, and IPC wiring.

use std::fmt;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use solana_shm_accounts::publication::codec::{
    CompletionFacts, EpochKey, SharedPublicationInputs, VerifiedAccountEncoding,
    VerifiedCompletion, VerifiedParentBinding, VerifiedPublication,
};
use solana_shm_accounts::publication::control::{monotonic_now_ns, ControlSnapshot};
use solana_shm_accounts::publication::identity::{
    CompletionRecord, KeyCountRecord, OwnedAccountRecord, PublicationIdentity,
};
use solana_shm_accounts::publication::layout::{
    align4096, CompletionKind, ACCOUNT_STRIDE, COVERAGE_FLAG_FULL_MANIFEST_PRE_DROP,
};
use solana_shm_accounts::publication::{Invalidation, IpcErrorCode, PublicationError};

use crate::publication::ancestry::{
    send_ancestry_event, AncestryLedgerEvent, AncestryLossState, SourceAncestryLedger,
    SOURCE_ANCESTRY_LEDGER_CHANNEL_CAP,
};
use crate::publication::bank::{
    BankKey, BankManager, DEFAULT_COMPLETION_DEADLINE_NS, DEFAULT_FENCE_DRAIN_DEADLINE_NS,
};
use crate::publication::baseline::{BaselineStore, BudgetedAccountEncoding, NormalizedBootstrap};
use crate::publication::budget::{
    account_payload_charge, vec_capacity_charge, BudgetTicket, FIXED_ENTRY_OVERHEAD_BYTES,
};
use crate::publication::ingress::{
    AccountIngress, BankMeta, BorrowedAccount, ControlEvent, EpochIntake, IntakeEvent,
    ReconstructionReceipt,
};
use crate::publication::protocol::{
    invalidation_for_pub_err, map_pub_err_to_ipc, BankAnchorAck, BaselineBatch, IpcBackend,
    PublicationIpcServer, ReadyAck,
};
use crate::publication::registry::{
    ActiveEpoch, PublicationRegistry, PublicationRegistryConfig, PublishAttemptError,
    PublishRegistryTimings, RegisterManifest, RegisteredEpochBundle, RegistrationAck,
};
use crate::publication::revocation_log::{CallbackErrorKind, CallbackLogOutcome};

/// Timing knobs for the producer loop (spec §2.1.6 defaults; overridable in tests).
#[derive(Debug, Clone, Copy)]
pub struct ProducerTimingConfig {
    pub completion_deadline_ns: u64,
    pub fence_drain_deadline_ns: u64,
    pub heartbeat_interval_ns: u64,
    /// When `true`, emit one `lsb_pub_timing` diagnostic log line per published generation (C9).
    /// Defaults to `false` (zero extra clock reads, allocations, or log emissions).
    pub diagnostic_timing: bool,
}

impl Default for ProducerTimingConfig {
    fn default() -> Self {
        Self {
            completion_deadline_ns: DEFAULT_COMPLETION_DEADLINE_NS,
            fence_drain_deadline_ns: DEFAULT_FENCE_DRAIN_DEADLINE_NS,
            heartbeat_interval_ns: 100_000_000, // 100ms per spec §2.1.6 (500ms timeout)
            diagnostic_timing: false,
        }
    }
}

/// Per-generation producer timing diagnostic record (C9; off by default).
///
/// Emitted once per successfully published generation (`BootstrapRoot` or `Descendant`) via
/// `log::info!(target: "lsb_pub_timing", "{record}")` strictly after the head Release-store
/// and outside every lock. Contains no account data and no secrets.
///
/// Stable single-line `key=value` format (space-separated):
/// ```text
/// source_uuid=<32-hex> coverage_epoch=<u64> generation=<u64> publication_id=<64-hex>
/// slot=<u64> bank_id=<u64> completion_kind=<bootstrap_root|descendant> file_len=<u64>
/// changed_keys=<u64> changed_data_bytes=<u64> scratch_est_bytes=<u64>
/// t_begin=<u64|unmeasured> t_wire=<u64|unmeasured> t_completion_verified=<u64|unmeasured>
/// t_encoded=<u64|unmeasured> t_file_done=<u64|unmeasured> t_acl_done=<u64|unmeasured>
/// t_release_before=<u64|unmeasured> t_release_after=<u64|unmeasured>
/// ```
///
/// Any diagnostic `CLOCK_MONOTONIC` read failure is represented as `None` and formatted as
/// `unmeasured` (never `0`), without revoking the epoch or changing publication behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicationTimingRecord {
    pub source_uuid: [u8; 16],
    pub coverage_epoch: u64,
    pub generation: u64,
    pub publication_id: [u8; 32],
    pub slot: u64,
    pub bank_id: u64,
    pub completion_kind: CompletionKind,
    pub file_len: u64,
    pub changed_keys: u64,
    pub changed_data_bytes: u64,
    pub scratch_est_bytes: u64,
    pub t_begin: Option<u64>,
    pub t_wire: Option<u64>,
    pub t_completion_verified: Option<u64>,
    pub t_encoded: Option<u64>,
    pub t_file_done: Option<u64>,
    pub t_acl_done: Option<u64>,
    pub t_release_before: Option<u64>,
    pub t_release_after: Option<u64>,
}

struct HexBytes<const N: usize>([u8; N]);

impl<const N: usize> fmt::Display for HexBytes<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

struct TimingValue(Option<u64>);

impl fmt::Display for TimingValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(ns) => write!(f, "{ns}"),
            None => f.write_str("unmeasured"),
        }
    }
}

const fn completion_kind_label(kind: CompletionKind) -> &'static str {
    match kind {
        CompletionKind::BootstrapRoot => "bootstrap_root",
        CompletionKind::Descendant => "descendant",
        CompletionKind::DeltaProof => "delta_proof",
    }
}

impl fmt::Display for PublicationTimingRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "source_uuid={} coverage_epoch={} generation={} publication_id={} slot={} bank_id={} completion_kind={} file_len={} changed_keys={} changed_data_bytes={} scratch_est_bytes={} t_begin={} t_wire={} t_completion_verified={} t_encoded={} t_file_done={} t_acl_done={} t_release_before={} t_release_after={}",
            HexBytes(self.source_uuid),
            self.coverage_epoch,
            self.generation,
            HexBytes(self.publication_id),
            self.slot,
            self.bank_id,
            completion_kind_label(self.completion_kind),
            self.file_len,
            self.changed_keys,
            self.changed_data_bytes,
            self.scratch_est_bytes,
            TimingValue(self.t_begin),
            TimingValue(self.t_wire),
            TimingValue(self.t_completion_verified),
            TimingValue(self.t_encoded),
            TimingValue(self.t_file_done),
            TimingValue(self.t_acl_done),
            TimingValue(self.t_release_before),
            TimingValue(self.t_release_after),
        )
    }
}

#[cfg(any(test, feature = "lsb-test-hooks"))]
struct TimingSink(Option<Sender<PublicationTimingRecord>>);

#[cfg(not(any(test, feature = "lsb-test-hooks")))]
struct TimingSink;

impl TimingSink {
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    const fn new() -> Self {
        Self(None)
    }

    #[cfg(not(any(test, feature = "lsb-test-hooks")))]
    const fn new() -> Self {
        Self
    }

    fn emit(&self, record: &PublicationTimingRecord) {
        log::info!(target: "lsb_pub_timing", "{record}");
        #[cfg(any(test, feature = "lsb-test-hooks"))]
        if let Some(sink) = self.0.as_ref() {
            let _ = sink.try_send(*record);
        }
    }
}

type SubmitBaselineReply = Result<(u64, [u8; 32]), (IpcErrorCode, String)>;

/// Read-only snapshot of a completed bank's `DeltaProof` metadata and per-key counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedBankSummary {
    pub completion: CompletionRecord,
    pub key_counts: Vec<KeyCountRecord>,
    pub delta_accounts: Vec<OwnedAccountRecord>,
}

/// Read-only status summary of the active epoch's bank tracker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BankTrackerStatus {
    pub pending_count: usize,
    pub target_completed: bool,
    pub target_retired: bool,
    pub summary: Option<CompletedBankSummary>,
}

enum WorkerCommand {
    InstallEpoch {
        epoch: Arc<ActiveEpoch>,
        intake: Arc<EpochIntake>,
        intake_rx: Receiver<IntakeEvent>,
        control_rx: Receiver<ControlEvent>,
        reply: Sender<()>,
    },
    SubmitBaseline {
        epoch_num: u64,
        batch: BaselineBatch,
        raw_ticket: BudgetTicket,
        reply: Sender<SubmitBaselineReply>,
    },
    FinishBaseline {
        epoch_num: u64,
        ack_digest: [u8; 32],
        batch_count: u32,
        baseline_digest: [u8; 32],
        reply: Sender<Result<ReadyAck, (IpcErrorCode, String)>>,
    },
    FinishBaselineDirect {
        epoch_num: u64,
        ack_digest: [u8; 32],
        reply: Sender<Result<ReadyAck, (IpcErrorCode, String)>>,
    },
    PollReady {
        epoch_num: u64,
        ack_digest: [u8; 32],
        reply: Sender<Result<ReadyAck, (IpcErrorCode, String)>>,
    },
    GetBankAnchor {
        slot: u64,
        reply: Sender<Result<BankAnchorAck, (IpcErrorCode, String)>>,
    },
    QueryBankStatus {
        key: BankKey,
        reply: Sender<Option<BankTrackerStatus>>,
    },
    TickNow {
        now_mono_ns: u64,
        reply: Sender<()>,
    },
    Flush {
        reply: Sender<()>,
    },
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    SetTimingSinkForTest {
        sink: Option<Sender<PublicationTimingRecord>>,
        reply: Sender<()>,
    },
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    ReplacePublishedHeadAccountForTest {
        key: [u8; 32],
        lamports: u64,
        data: Vec<u8>,
        reply: Sender<Result<(), PublicationError>>,
    },
    Shutdown,
}

struct PublishedHeadState {
    bank_key: BankKey,
    generation: u64,
    publication_id: [u8; 32],
    epoch_key: EpochKey,
    accounts: Vec<Arc<BudgetedAccountEncoding>>,
    parent_binding: VerifiedParentBinding,
    anchor_slot: u64,
    anchor_bank_id: u64,
    anchor_last_blockhash: [u8; 32],
    ready_ack: ReadyAck,
    // Tickets drop LAST, after `accounts` Vec (and any unshared Arc elements) and
    // `parent_binding` are freed (P1-07 / N1-01).
    _head_vec_ticket: BudgetTicket,
    _parent_binding_ticket: BudgetTicket,
}

struct WorkerEpochState {
    epoch: Arc<ActiveEpoch>,
    intake_rx: Receiver<IntakeEvent>,
    control_rx: Receiver<ControlEvent>,
    bank_mgr: BankManager,
    baseline: BaselineStore,
    pending_finish: Option<(u32, [u8; 32])>,
    published: Option<PublishedHeadState>,
    last_heartbeat_ns: u64,
}

/// Authoritative Yellowstone plugin LS-B processed frozen-bank publication producer (§2.2).
pub struct PublicationProducer {
    registry: Arc<PublicationRegistry>,
    cmd_tx: Sender<WorkerCommand>,
    ledger_tx: Sender<AncestryLedgerEvent>,
    ancestry_loss: Arc<AncestryLossState>,
    ipc_server: Mutex<Option<PublicationIpcServer>>,
    worker_thread: Mutex<Option<JoinHandle<()>>>,
    stopped: AtomicBool,
}

impl std::fmt::Debug for PublicationProducer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicationProducer")
            .field("active_epoch", &self.registry.active_epoch_number())
            .field("stopped", &self.stopped.load(Ordering::Acquire))
            .finish()
    }
}

impl PublicationProducer {
    /// Starts the producer worker thread and (optionally) the dedicated Unix control socket.
    pub fn start(
        reg_config: PublicationRegistryConfig,
        control_socket: Option<PathBuf>,
        timing: ProducerTimingConfig,
    ) -> Result<Arc<Self>, PublicationError> {
        let registry = Arc::new(PublicationRegistry::new(reg_config)?);
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<WorkerCommand>(256);
        let (ledger_tx, ledger_rx) =
            crossbeam_channel::bounded::<AncestryLedgerEvent>(SOURCE_ANCESTRY_LEDGER_CHANNEL_CAP);
        let ancestry_loss = Arc::new(AncestryLossState::new());

        let reg_for_worker = Arc::clone(&registry);
        let loss_for_worker = Arc::clone(&ancestry_loss);
        let worker_handle = thread::Builder::new()
            .name("solLsbProducer".to_owned())
            .spawn(move || {
                run_producer_worker(reg_for_worker, cmd_rx, ledger_rx, loss_for_worker, timing);
            })?;

        let producer = Arc::new(Self {
            registry,
            cmd_tx,
            ledger_tx,
            ancestry_loss,
            ipc_server: Mutex::new(None),
            worker_thread: Mutex::new(Some(worker_handle)),
            stopped: AtomicBool::new(false),
        });

        if let Some(socket_path) = control_socket {
            // Break the IPC accept-thread <-> PublicationProducer strong reference cycle (P1-10)
            // by passing a `Weak<dyn IpcBackend>` so Drop and shutdown complete cleanly.
            let weak: Weak<Self> = Arc::downgrade(&producer);
            let backend: Weak<dyn IpcBackend> = weak;
            let server = PublicationIpcServer::start(socket_path, backend)?;
            if let Ok(mut guard) = producer.ipc_server.lock() {
                *guard = Some(server);
            }
        }

        Ok(producer)
    }

    #[must_use]
    pub const fn registry(&self) -> &Arc<PublicationRegistry> {
        &self.registry
    }

    #[must_use]
    pub const fn ancestry_loss_state(&self) -> &Arc<AncestryLossState> {
        &self.ancestry_loss
    }

    #[must_use]
    pub fn active_epoch(&self) -> Option<Arc<ActiveEpoch>> {
        self.registry.active_epoch()
    }

    #[must_use]
    pub fn control_snapshot(&self) -> Option<ControlSnapshot> {
        self.registry.active_epoch().map(|e| e.control_snapshot())
    }

    /// Lock-free callback slot watermark observation (called at every callback entry).
    pub fn observe_callback(&self, slot: u64) {
        self.registry.observe_callback(slot);
    }

    // -----------------------------------------------------------------------
    // Frozen §2.2.6 Public Interface
    // -----------------------------------------------------------------------

    pub fn register(&self, request: RegisterManifest) -> Result<RegistrationAck, PublicationError> {
        self.register_internal(None, request)
    }

    pub fn admit_account(
        &self,
        input: BorrowedAccount<'_>,
    ) -> Result<AccountIngress, PublicationError> {
        EpochIntake::admit_account_linearized(&self.registry, input)
    }

    fn record_ancestry_event(&self, event: AncestryLedgerEvent) {
        // P1-01: never silently ignore channel loss; mark the sticky epoch-independent loss
        // tracker so `resolve_rooted_parent` fails closed until the window moves strictly past
        // the affected slots (or permanently on channel disconnect).
        send_ancestry_event(&self.ledger_tx, &self.ancestry_loss, event);
    }

    pub fn close_accounts(&self, meta: BankMeta) -> Result<(), PublicationError> {
        // Feed source-level bounded ancestry ledger non-blockingly before epoch intake (I1).
        self.record_ancestry_event(AncestryLedgerEvent::BlockMeta {
            slot: meta.slot,
            bank_id: meta.bank_id,
            blockhash: meta.last_blockhash,
            parent_slot: meta.parent_slot,
            parent_blockhash: meta.parent_last_blockhash,
        });
        EpochIntake::close_accounts_linearized(&self.registry, meta)
    }

    pub fn on_reconstructed(&self, receipt: ReconstructionReceipt) -> Result<(), PublicationError> {
        let Some(intake) = self.registry.active_intake() else {
            return Ok(());
        };
        intake.on_reconstructed(receipt)
    }

    pub fn submit_baseline(&self, batch: BaselineBatch) -> Result<(), PublicationError> {
        let Some(epoch) = self.registry.active_epoch() else {
            return Err(PublicationError::NotReady { state: 0 });
        };
        let raw_charge = (batch.raw_request.len() as u64)
            .saturating_add(batch.raw_response.len() as u64)
            .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES);
        let raw_ticket = match epoch.budgets.baseline_raw_bytes.reserve(raw_charge) {
            Ok(t) => t,
            Err(err) => {
                epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "submit_baseline_raw_budget_exhausted",
                );
                return Err(err);
            }
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::SubmitBaseline {
                epoch_num: epoch.coverage_epoch,
                batch,
                raw_ticket,
                reply: reply_tx,
            })
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker stopped",
            })?;
        match reply_rx.recv() {
            Ok(Ok(_)) => Ok(()),
            Ok(Err((code, detail))) => Err(ipc_code_to_pub_err(code, detail)),
            Err(_) => Err(PublicationError::SourceUnhealthy {
                reason: "producer worker dropped reply",
            }),
        }
    }

    pub fn finish_baseline(&self) -> Result<PublicationIdentity, PublicationError> {
        let Some(epoch) = self.registry.active_epoch() else {
            return Err(PublicationError::NotReady { state: 0 });
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::FinishBaselineDirect {
                epoch_num: epoch.coverage_epoch,
                ack_digest: epoch.coverage.ack_digest,
                reply: reply_tx,
            })
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker stopped",
            })?;
        match reply_rx.recv() {
            Ok(Ok(ready)) => Ok(PublicationIdentity {
                schema_id: ready.coverage.schema_id,
                source_uuid: self.registry.source().source_uuid,
                coverage_epoch: ready.coverage.coverage_epoch,
                generation: ready.first_generation,
                publication_id: ready.publication_id,
            }),
            Ok(Err((code, detail))) => Err(ipc_code_to_pub_err(code, detail)),
            Err(_) => Err(PublicationError::SourceUnhealthy {
                reason: "producer worker dropped reply",
            }),
        }
    }

    pub fn invalidate(&self, reason: Invalidation) -> Result<(), PublicationError> {
        self.registry.invalidate_active(reason)
    }

    pub fn invalidate_with_cause(
        &self,
        reason: Invalidation,
        trigger: &'static str,
    ) -> Result<(), PublicationError> {
        self.registry.invalidate_active_with_cause(reason, trigger)
    }

    /// Lock-free callback error reporting with post-revocation WARN suppression and 60s summary (I2).
    pub fn report_callback_error(
        &self,
        kind: CallbackErrorKind,
        err: &PublicationError,
        now_mono_ns: u64,
    ) -> CallbackLogOutcome {
        self.registry
            .revocation_log()
            .report_callback_error(kind, err, now_mono_ns)
    }

    // -----------------------------------------------------------------------
    // Additional Callback & Lifecycle Hooks
    // -----------------------------------------------------------------------

    pub fn finish_baseline_checked(
        &self,
        ack_digest: [u8; 32],
        batch_count: u32,
        baseline_digest: [u8; 32],
    ) -> Result<ReadyAck, (IpcErrorCode, String)> {
        let Some(epoch) = self.registry.active_epoch() else {
            return Err((IpcErrorCode::NotReady, "no active epoch".to_owned()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::FinishBaseline {
                epoch_num: epoch.coverage_epoch,
                ack_digest,
                batch_count,
                baseline_digest,
                reply: reply_tx,
            })
            .map_err(|_| {
                (
                    IpcErrorCode::SourceUnhealthy,
                    "producer worker stopped".to_owned(),
                )
            })?;
        reply_rx.recv().map_err(|_| {
            (
                IpcErrorCode::SourceUnhealthy,
                "producer worker dropped reply".to_owned(),
            )
        })?
    }

    pub fn on_created_bank(
        &self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        EpochIntake::enqueue_created_bank_linearized(
            &self.registry,
            slot,
            bank_id,
            parent_slot,
            callback_mono_ns,
        )
    }

    pub fn on_processed(
        &self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        EpochIntake::enqueue_processed_linearized(
            &self.registry,
            slot,
            bank_id,
            parent_slot,
            callback_mono_ns,
        )
    }

    pub fn on_confirmed(
        &self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        EpochIntake::enqueue_confirmed_linearized(
            &self.registry,
            slot,
            bank_id,
            parent_slot,
            callback_mono_ns,
        )
    }

    pub fn on_rooted(
        &self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        // Feed source-level bounded ancestry ledger non-blockingly before epoch intake (I1).
        self.record_ancestry_event(AncestryLedgerEvent::Rooted {
            slot,
            bank_id,
            parent_slot,
        });
        EpochIntake::enqueue_rooted_linearized(
            &self.registry,
            slot,
            bank_id,
            parent_slot,
            callback_mono_ns,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_transaction(
        &self,
        slot: u64,
        bank_id: u64,
        index: u64,
        signature: [u8; 64],
        is_vote: bool,
        failed: bool,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        EpochIntake::enqueue_transaction_linearized(
            &self.registry,
            slot,
            bank_id,
            index,
            signature,
            is_vote,
            failed,
            callback_mono_ns,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_entry(
        &self,
        slot: u64,
        bank_id: u64,
        index: u64,
        starting_transaction_index: u64,
        executed_transaction_count: u64,
        num_hashes: u64,
        hash: [u8; 32],
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        EpochIntake::enqueue_entry_linearized(
            &self.registry,
            slot,
            bank_id,
            index,
            starting_transaction_index,
            executed_transaction_count,
            num_hashes,
            hash,
            callback_mono_ns,
        )
    }

    pub fn on_block_footer(
        &self,
        slot: u64,
        bank_id: u64,
        footer_digest: [u8; 32],
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        EpochIntake::enqueue_block_footer_linearized(
            &self.registry,
            slot,
            bank_id,
            footer_digest,
            callback_mono_ns,
        )
    }

    pub fn on_dead_slot(&self, slot: u64) -> Result<(), PublicationError> {
        EpochIntake::enqueue_dead_slot_linearized(&self.registry, slot)
    }

    pub fn on_cleared_bank(&self, slot: u64, cleared_bank_id: u64) -> Result<(), PublicationError> {
        EpochIntake::enqueue_cleared_bank_linearized(&self.registry, slot, cleared_bank_id)
    }

    pub fn on_reconstruction_gc(&self, cutoff_slot: u64) -> Result<(), PublicationError> {
        let Some(intake) = self.registry.active_intake() else {
            return Ok(());
        };
        intake.enqueue_reconstruction_gc(cutoff_slot)
    }

    pub fn get_bank_anchor(&self, slot: u64) -> Result<BankAnchorAck, (IpcErrorCode, String)> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::GetBankAnchor {
                slot,
                reply: reply_tx,
            })
            .map_err(|_| {
                (
                    IpcErrorCode::SourceUnhealthy,
                    "producer worker stopped".to_owned(),
                )
            })?;
        reply_rx.recv().map_err(|_| {
            (
                IpcErrorCode::SourceUnhealthy,
                "producer worker dropped reply".to_owned(),
            )
        })?
    }

    /// Synchronizes with the producer worker so all currently queued events are drained.
    pub fn flush(&self) -> Result<(), PublicationError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::Flush { reply: reply_tx })
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker stopped",
            })?;
        reply_rx
            .recv()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker dropped flush reply",
            })
    }

    /// Queries read-only completion/retirement status for `key` (synchronizes queued events first).
    pub fn query_bank_status(
        &self,
        key: BankKey,
    ) -> Result<Option<BankTrackerStatus>, PublicationError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::QueryBankStatus {
                key,
                reply: reply_tx,
            })
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker stopped",
            })?;
        reply_rx
            .recv()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker dropped query reply",
            })
    }

    /// Evaluates deadlines at an explicit monotonic timestamp (deterministic test helper).
    pub fn tick_deadlines_at(&self, now_mono_ns: u64) -> Result<(), PublicationError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::TickNow {
                now_mono_ns,
                reply: reply_tx,
            })
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker stopped",
            })?;
        reply_rx
            .recv()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker dropped tick reply",
            })
    }

    /// Installs a deterministic barrier hook invoked after `verify_shared` + file write and
    /// right before final Release-store (P0-01 testing; compiled only under `test` or
    /// `lsb-test-hooks`).
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    pub fn set_pre_release_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn(u64, bool) + Send + Sync>>,
    ) {
        self.registry.set_pre_release_hook_for_test(hook);
    }

    /// Installs a deterministic barrier hook invoked AFTER `check_publish_preconditions`'s final
    /// atomic reads and BEFORE the single commit-point CAS + `publish_generation` while holding
    /// `pins.lock()` (N0-01 testing; compiled only under `test` or `lsb-test-hooks`).
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    pub fn set_post_check_pre_commit_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn(u64, bool) + Send + Sync>>,
    ) {
        self.registry
            .set_post_check_pre_commit_hook_for_test(hook);
    }

    /// Installs a deterministic barrier hook invoked AFTER `control.publish_generation` and
    /// BEFORE the exit-commit CAS while `pins.lock()` is still held (N0-01 testing; compiled
    /// only under `test` or `lsb-test-hooks`).
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    pub fn set_during_commit_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn(u64, bool) + Send + Sync>>,
    ) {
        self.registry.set_during_commit_hook_for_test(hook);
    }

    /// Attaches a bounded test-only sink that receives each emitted [`PublicationTimingRecord`]
    /// directly from the same struct logged to `lsb_pub_timing`. Compiled only under `test` or
    /// the non-default `lsb-test-hooks` feature (P2-04).
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    pub fn set_timing_sink_for_test(
        &self,
        sink: Option<Sender<PublicationTimingRecord>>,
    ) -> Result<(), PublicationError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::SetTimingSinkForTest {
                sink,
                reply: reply_tx,
            })
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker stopped",
            })?;
        reply_rx
            .recv()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker dropped timing sink reply",
            })
    }

    /// Replaces one cached account certificate in `PublishedHeadState.accounts` while keeping
    /// `PublishedHeadState.parent_binding` unchanged (N1-01 testing; compiled only under `test`
    /// or `lsb-test-hooks`).
    #[cfg(any(test, feature = "lsb-test-hooks"))]
    pub fn replace_published_head_account_for_test(
        &self,
        key: [u8; 32],
        lamports: u64,
        data: Vec<u8>,
    ) -> Result<(), PublicationError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::ReplacePublishedHeadAccountForTest {
                key,
                lamports,
                data,
                reply: reply_tx,
            })
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker stopped",
            })?;
        reply_rx
            .recv()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker dropped head-account test reply",
            })?
    }

    /// Stops IPC server, invalidates active epoch (`SourceChanged`), and joins worker thread.
    pub fn shutdown(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        self.registry.shutdown();
        if let Ok(mut srv_guard) = self.ipc_server.lock() {
            if let Some(mut srv) = srv_guard.take() {
                srv.stop();
            }
        }
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
        if let Ok(mut worker_guard) = self.worker_thread.lock() {
            if let Some(handle) = worker_guard.take() {
                let _ = handle.join();
            }
        }
    }

    fn register_internal(
        &self,
        session_id: Option<u64>,
        request: RegisterManifest,
    ) -> Result<RegistrationAck, PublicationError> {
        // S, epoch, manifest, and prepared intake take effect atomically at one ordering point (P1-02).
        let RegisteredEpochBundle {
            ack,
            epoch,
            intake,
            intake_rx,
            control_rx,
        } = self.registry.register_for_session(session_id, request)?;

        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::InstallEpoch {
                epoch,
                intake,
                intake_rx,
                control_rx,
                reply: reply_tx,
            })
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker stopped",
            })?;
        reply_rx
            .recv()
            .map_err(|_| PublicationError::SourceUnhealthy {
                reason: "producer worker dropped install reply",
            })?;
        Ok(ack)
    }
}

impl Drop for PublicationProducer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl IpcBackend for PublicationProducer {
    fn registry(&self) -> &Arc<PublicationRegistry> {
        &self.registry
    }

    fn on_register_manifest(
        &self,
        session_id: u64,
        request: RegisterManifest,
    ) -> Result<RegistrationAck, (IpcErrorCode, String)> {
        self.register_internal(Some(session_id), request)
            .map_err(map_pub_err_to_ipc)
    }

    fn on_submit_baseline(
        &self,
        _session_id: u64,
        epoch: u64,
        batch: BaselineBatch,
        raw_ticket: BudgetTicket,
    ) -> Result<(u64, [u8; 32]), (IpcErrorCode, String)> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::SubmitBaseline {
                epoch_num: epoch,
                batch,
                raw_ticket,
                reply: reply_tx,
            })
            .map_err(|_| {
                (
                    IpcErrorCode::SourceUnhealthy,
                    "producer worker stopped".to_owned(),
                )
            })?;
        reply_rx.recv().map_err(|_| {
            (
                IpcErrorCode::SourceUnhealthy,
                "producer worker dropped reply".to_owned(),
            )
        })?
    }

    fn on_finish_baseline(
        &self,
        _session_id: u64,
        epoch: u64,
        ack_digest: [u8; 32],
        batch_count: u32,
        baseline_digest: [u8; 32],
    ) -> Result<ReadyAck, (IpcErrorCode, String)> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::FinishBaseline {
                epoch_num: epoch,
                ack_digest,
                batch_count,
                baseline_digest,
                reply: reply_tx,
            })
            .map_err(|_| {
                (
                    IpcErrorCode::SourceUnhealthy,
                    "producer worker stopped".to_owned(),
                )
            })?;
        reply_rx.recv().map_err(|_| {
            (
                IpcErrorCode::SourceUnhealthy,
                "producer worker dropped reply".to_owned(),
            )
        })?
    }

    fn on_poll_ready(
        &self,
        _session_id: u64,
        epoch: u64,
        ack_digest: [u8; 32],
    ) -> Result<ReadyAck, (IpcErrorCode, String)> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(WorkerCommand::PollReady {
                epoch_num: epoch,
                ack_digest,
                reply: reply_tx,
            })
            .map_err(|_| {
                (
                    IpcErrorCode::SourceUnhealthy,
                    "producer worker stopped".to_owned(),
                )
            })?;
        reply_rx.recv().map_err(|_| {
            (
                IpcErrorCode::SourceUnhealthy,
                "producer worker dropped reply".to_owned(),
            )
        })?
    }

    fn on_get_bank_anchor(&self, slot: u64) -> Result<BankAnchorAck, (IpcErrorCode, String)> {
        self.get_bank_anchor(slot)
    }

    fn on_owner_closed(&self, session_id: u64, reason: Invalidation, trigger: &'static str) {
        let _ = self
            .registry
            .close_owner_session_with_cause(session_id, reason, trigger);
    }

    fn on_reader_disconnected(&self, session_id: u64) {
        self.registry.disconnect_reader_session(session_id);
    }
}

/// Number of intake events drained per heartbeat check inside `solLsbProducer` (§2.1.1, §2.2.5).
const HEARTBEAT_DRAIN_STRIDE: usize = 128;

/// Maximum intake events drained per outer worker iteration in the main loop before returning
/// to the loop top to service heartbeat refreshes, `ancestry_ledger`, and `cmd_rx`.
const INTAKE_BOUNDED_MAX_EVENTS: usize = 256;
/// Maximum consecutive `RevocationObligationPending` retries inside a single publication call
/// before yielding back to the outer worker command loop / returning retryable `NotReady` (N0-01).
pub const MAX_REVOCATION_PUBLISH_RETRIES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntakeDrainOutcome {
    Empty,
    More,
    ClockFailed,
}

/// Refreshes the shared-memory heartbeat strictly from the `solLsbProducer` worker loop on real
/// forward progress (spec §2.1.1, §2.2.5; never on an independent timer, never on a revoked
/// epoch). Does not extend any P1-06 completion or fence-drain deadlines.
fn maybe_update_heartbeat(st: &mut WorkerEpochState, timing: ProducerTimingConfig, now: u64) {
    if st.epoch.is_revoked() {
        return;
    }
    if now.saturating_sub(st.last_heartbeat_ns) >= timing.heartbeat_interval_ns {
        st.epoch.update_heartbeat(now);
        st.last_heartbeat_ns = now;
    }
}

fn read_monotonic_or_fail(epoch: &ActiveEpoch) -> Option<u64> {
    match monotonic_now_ns() {
        Ok(now) => Some(now),
        Err(_) => {
            epoch.invalidate_with_cause(
                Invalidation::SourceUnhealthy,
                "worker_monotonic_clock_read",
            );
            None
        }
    }
}

fn drain_ancestry_ledger(
    ledger_rx: &Receiver<AncestryLedgerEvent>,
    ancestry_ledger: &mut SourceAncestryLedger,
) -> bool {
    loop {
        match ledger_rx.try_recv() {
            Ok(ev) => ancestry_ledger.apply_event(ev),
            Err(crossbeam_channel::TryRecvError::Empty) => return true,
            Err(crossbeam_channel::TryRecvError::Disconnected) => return false,
        }
    }
}

fn run_producer_worker(
    registry: Arc<PublicationRegistry>,
    cmd_rx: Receiver<WorkerCommand>,
    ledger_rx: Receiver<AncestryLedgerEvent>,
    ancestry_loss: Arc<AncestryLossState>,
    timing: ProducerTimingConfig,
) {
    let mut state: Option<WorkerEpochState> = None;
    let mut ancestry_ledger = SourceAncestryLedger::with_loss_state(ancestry_loss);
    let mut timing_sink = TimingSink::new();
    // Keep the default 20 ms idle select timeout for production (100 ms heartbeat interval),
    // while scaling down for shorter test intervals so idle waits do not outpace the interval.
    let idle_select_timeout =
        Duration::from_nanos((timing.heartbeat_interval_ns / 2).clamp(1_000_000, 20_000_000));

    loop {
        let _ = drain_ancestry_ledger(&ledger_rx, &mut ancestry_ledger);
        if let Some(ref mut st) = state {
            // Refresh heartbeat at the top of the `solLsbProducer` loop BEFORE draining epoch
            // queues (spec §2.1.1, §2.2.5: forward progress only, never on a revoked epoch;
            // monotonic clock failure still revokes with SourceUnhealthy; P1-06 deadlines
            // unchanged).
            if let Some(now) = read_monotonic_or_fail(&st.epoch) {
                maybe_update_heartbeat(st, timing, now);
                if st.epoch.is_revoked() {
                    let _ = registry.revocation_log().maybe_emit_periodic_summary(now);
                }
            }

            // Service queued worker commands (e.g. Shutdown/Flush) before bounded intake slices
            // or descendant publications so backlogs cannot starve command handling.
            if let Ok(cmd) = cmd_rx.try_recv() {
                let _ = drain_ancestry_ledger(&ledger_rx, &mut ancestry_ledger);
                if !handle_worker_command(
                    &registry,
                    &mut state,
                    &ledger_rx,
                    &mut ancestry_ledger,
                    cmd,
                    timing,
                    &mut timing_sink,
                ) {
                    break;
                }
                continue;
            }

            // Bounded intake drain in the main loop: when more intake events remain, return to
            // the loop top WITHOUT touching `control_rx` or publishing descendants. This preserves
            // P1-05 (all intake events including DeadSlot/ClearedBank drain before any
            // ReconstructionReceipt or publication) while keeping heartbeat and commands fresh.
            if drain_intake_bounded(st, timing, INTAKE_BOUNDED_MAX_EVENTS)
                == IntakeDrainOutcome::More
            {
                continue;
            }

            // Drain control & intake non-blockingly before waiting, publishing at most one
            // descendant generation per outer iteration. If one was published, return to the loop
            // top immediately to pick up the next ready descendant without sleeping in `select`.
            if drain_epoch_queues(&registry, st, timing, &timing_sink) {
                continue;
            }

            if let Some(now) = read_monotonic_or_fail(&st.epoch) {
                maybe_update_heartbeat(st, timing, now);
                if st.epoch.is_revoked() {
                    let _ = registry.revocation_log().maybe_emit_periodic_summary(now);
                }
                let _ = st.bank_mgr.poll_pending_and_deadlines(now);
                if try_publish_descendants(&registry, st, timing, 1, &timing_sink) {
                    continue;
                }
            }

            let mut sel = crossbeam_channel::Select::new();
            let idx_cmd = sel.recv(&cmd_rx);
            let idx_ctrl = sel.recv(&st.control_rx);
            let idx_intake = sel.recv(&st.intake_rx);
            let idx_ledger = sel.recv(&ledger_rx);

            match sel.ready_timeout(idle_select_timeout) {
                Ok(idx) if idx == idx_cmd => {
                    let _ = drain_ancestry_ledger(&ledger_rx, &mut ancestry_ledger);
                    if let Ok(cmd) = cmd_rx.try_recv() {
                        if !handle_worker_command(
                            &registry,
                            &mut state,
                            &ledger_rx,
                            &mut ancestry_ledger,
                            cmd,
                            timing,
                            &mut timing_sink,
                        ) {
                            break;
                        }
                    }
                }
                Ok(idx) if idx == idx_ledger => {
                    if !drain_ancestry_ledger(&ledger_rx, &mut ancestry_ledger) {
                        break;
                    }
                }
                Ok(idx) if idx == idx_ctrl => {
                    // P1-05: always drain all already-enqueued intake events (including Dead/Cleared)
                    // BEFORE consuming a ReconstructionReceipt and attempting publication. If more
                    // intake remains beyond the bounded slice, go back to the loop top without
                    // touching control_rx or publishing.
                    if drain_intake_bounded(st, timing, INTAKE_BOUNDED_MAX_EVENTS)
                        != IntakeDrainOutcome::Empty
                    {
                        continue;
                    }
                    if let Ok(ev) = st.control_rx.try_recv() {
                        if let Some(now) = read_monotonic_or_fail(&st.epoch) {
                            maybe_update_heartbeat(st, timing, now);
                            let _ = st.bank_mgr.handle_control_event(ev, now);
                            if drain_intake_bounded(st, timing, INTAKE_BOUNDED_MAX_EVENTS)
                                != IntakeDrainOutcome::Empty
                            {
                                continue;
                            }
                            let _ = try_publish_descendants(
                                &registry,
                                st,
                                timing,
                                1,
                                &timing_sink,
                            );
                        }
                    }
                }
                Ok(idx) if idx == idx_intake => {
                    // Bounded intake drain (max 256 events per iteration): if more intake remains,
                    // return to the loop top without touching control_rx or publishing (P1-05).
                    if drain_intake_bounded(st, timing, INTAKE_BOUNDED_MAX_EVENTS)
                        == IntakeDrainOutcome::Empty
                    {
                        let _ =
                            try_publish_descendants(&registry, st, timing, 1, &timing_sink);
                    }
                }
                Ok(_) | Err(_) => {}
            }
        } else {
            let mut sel = crossbeam_channel::Select::new();
            let idx_cmd = sel.recv(&cmd_rx);
            let idx_ledger = sel.recv(&ledger_rx);
            match sel.ready() {
                idx if idx == idx_cmd => {
                    let _ = drain_ancestry_ledger(&ledger_rx, &mut ancestry_ledger);
                    match cmd_rx.try_recv() {
                        Ok(cmd) => {
                            if !handle_worker_command(
                                &registry,
                                &mut state,
                                &ledger_rx,
                                &mut ancestry_ledger,
                                cmd,
                                timing,
                                &mut timing_sink,
                            ) {
                                break;
                            }
                        }
                        Err(crossbeam_channel::TryRecvError::Disconnected) => break,
                        Err(crossbeam_channel::TryRecvError::Empty) => {}
                    }
                }
                idx if idx == idx_ledger => {
                    if !drain_ancestry_ledger(&ledger_rx, &mut ancestry_ledger) {
                        break;
                    }
                }
                _ => {}
            }
        }
    }
}

/// Drains up to one queue-full (`limits.intake_jobs`) of currently queued data-plane intake
/// events (including Dead/Cleared/Confirmed/Rooted) using a fresh monotonic timestamp per event
/// (P1-05 / P1-06 / N0-01), refreshing the heartbeat every `HEARTBEAT_DRAIN_STRIDE` events on
/// real forward progress (spec §2.1.1, §2.2.5; never on a revoked epoch; monotonic clock failure
/// revokes with SourceUnhealthy). Bounding each call prevents an infinite concurrent callback
/// stream from starving the worker command loop.
fn drain_intake_only(st: &mut WorkerEpochState, timing: ProducerTimingConfig) {
    let max_events = usize::try_from(st.epoch.limits.intake_jobs)
        .unwrap_or(usize::MAX)
        .max(INTAKE_BOUNDED_MAX_EVENTS);
    let mut drained = 0usize;
    while drained < max_events {
        let Ok(ev) = st.intake_rx.try_recv() else {
            break;
        };
        let Some(now) = read_monotonic_or_fail(&st.epoch) else {
            return;
        };
        let _ = st.bank_mgr.handle_intake_event(ev, now);
        drained += 1;
        if drained.is_multiple_of(HEARTBEAT_DRAIN_STRIDE) {
            maybe_update_heartbeat(st, timing, now);
        }
    }
}

/// Drains at most `max_events` queued data-plane intake events, refreshing the heartbeat every
/// `HEARTBEAT_DRAIN_STRIDE` events on real forward progress (spec §2.1.1, §2.2.5).
///
/// Callers receiving `IntakeDrainOutcome::More` MUST return to the outer loop without consuming
/// `control_rx` or attempting publication so P1-05 strictly holds.
fn drain_intake_bounded(
    st: &mut WorkerEpochState,
    timing: ProducerTimingConfig,
    max_events: usize,
) -> IntakeDrainOutcome {
    let mut drained = 0usize;
    while drained < max_events {
        match st.intake_rx.try_recv() {
            Ok(ev) => {
                let Some(now) = read_monotonic_or_fail(&st.epoch) else {
                    return IntakeDrainOutcome::ClockFailed;
                };
                let _ = st.bank_mgr.handle_intake_event(ev, now);
                drained += 1;
                if drained.is_multiple_of(HEARTBEAT_DRAIN_STRIDE) {
                    maybe_update_heartbeat(st, timing, now);
                }
            }
            Err(_) => return IntakeDrainOutcome::Empty,
        }
    }
    if st.intake_rx.is_empty() {
        IntakeDrainOutcome::Empty
    } else {
        IntakeDrainOutcome::More
    }
}

/// Drains intake and control queues using fresh monotonic timestamps (P1-05 / P1-06) and publishes
/// at most one ready descendant generation. Returns `true` if a generation was published.
fn drain_epoch_queues(
    registry: &PublicationRegistry,
    st: &mut WorkerEpochState,
    timing: ProducerTimingConfig,
    timing_sink: &TimingSink,
) -> bool {
    drain_intake_only(st, timing);
    while let Ok(ev) = st.control_rx.try_recv() {
        drain_intake_only(st, timing);
        let Some(now) = read_monotonic_or_fail(&st.epoch) else {
            return false;
        };
        maybe_update_heartbeat(st, timing, now);
        let _ = st.bank_mgr.handle_control_event(ev, now);
    }
    drain_intake_only(st, timing);
    let Some(now) = read_monotonic_or_fail(&st.epoch) else {
        return false;
    };
    maybe_update_heartbeat(st, timing, now);
    let _ = st.bank_mgr.poll_pending_and_deadlines(now);
    try_publish_descendants(registry, st, timing, 1, timing_sink)
}

fn handle_worker_command(
    registry: &PublicationRegistry,
    state: &mut Option<WorkerEpochState>,
    ledger_rx: &Receiver<AncestryLedgerEvent>,
    ancestry_ledger: &mut SourceAncestryLedger,
    cmd: WorkerCommand,
    timing: ProducerTimingConfig,
    timing_sink: &mut TimingSink,
) -> bool {
    match cmd {
        WorkerCommand::InstallEpoch {
            epoch,
            intake,
            intake_rx,
            control_rx,
            reply,
        } => {
            let now = match monotonic_now_ns() {
                Ok(ts) => ts,
                Err(_) => {
                    epoch.invalidate_with_cause(
                        Invalidation::SourceUnhealthy,
                        "install_epoch_monotonic_clock_read",
                    );
                    epoch.control_snapshot().heartbeat_mono_ns
                }
            };
            let bank_mgr = BankManager::new(
                Arc::clone(&epoch),
                intake,
                timing.completion_deadline_ns,
                timing.fence_drain_deadline_ns,
            );
            *state = Some(WorkerEpochState {
                epoch,
                intake_rx,
                control_rx,
                bank_mgr,
                baseline: BaselineStore::new(),
                pending_finish: None,
                published: None,
                last_heartbeat_ns: now,
            });
            let _ = reply.send(());
            true
        }
        WorkerCommand::SubmitBaseline {
            epoch_num,
            batch,
            raw_ticket,
            reply,
        } => {
            let res = match state.as_mut() {
                Some(st) if st.epoch.coverage_epoch == epoch_num => {
                    // Synchronous command path keeps full intake drain with stride heartbeat refreshes.
                    let _ = drain_epoch_queues(registry, st, timing, timing_sink);
                    st.baseline
                        .submit_batch(&st.epoch, &mut st.bank_mgr, batch, raw_ticket)
                }
                _ => Err((
                    IpcErrorCode::CoverageChanged,
                    "epoch not active for SubmitBaseline".to_owned(),
                )),
            };
            let _ = reply.send(res);
            true
        }
        WorkerCommand::FinishBaseline {
            epoch_num,
            ack_digest,
            batch_count,
            baseline_digest,
            reply,
        } => {
            let res = match state.as_mut() {
                Some(st) if st.epoch.coverage_epoch == epoch_num => {
                    let _ = drain_epoch_queues(registry, st, timing, timing_sink);
                    st.pending_finish = Some((batch_count, baseline_digest));
                    finish_baseline_in_worker(
                        registry,
                        st,
                        ledger_rx,
                        ancestry_ledger,
                        timing,
                        ack_digest,
                        Some((batch_count, baseline_digest)),
                        timing_sink,
                    )
                }
                _ => Err((
                    IpcErrorCode::CoverageChanged,
                    "epoch not active for FinishBaseline".to_owned(),
                )),
            };
            let _ = reply.send(res);
            true
        }
        WorkerCommand::FinishBaselineDirect {
            epoch_num,
            ack_digest,
            reply,
        } => {
            let res = match state.as_mut() {
                Some(st) if st.epoch.coverage_epoch == epoch_num => {
                    let _ = drain_epoch_queues(registry, st, timing, timing_sink);
                    match st.baseline.submitted_summary() {
                        Ok(summary) => {
                            st.pending_finish = Some(summary);
                            finish_baseline_in_worker(
                                registry,
                                st,
                                ledger_rx,
                                ancestry_ledger,
                                timing,
                                ack_digest,
                                Some(summary),
                                timing_sink,
                            )
                        }
                        Err(e) => Err(e),
                    }
                }
                _ => Err((
                    IpcErrorCode::CoverageChanged,
                    "epoch not active for finish_baseline".to_owned(),
                )),
            };
            let _ = reply.send(res);
            true
        }
        WorkerCommand::PollReady {
            epoch_num,
            ack_digest,
            reply,
        } => {
            let res = match state.as_mut() {
                Some(st) if st.epoch.coverage_epoch == epoch_num => {
                    let _ = drain_epoch_queues(registry, st, timing, timing_sink);
                    let pending = st.pending_finish;
                    finish_baseline_in_worker(
                        registry,
                        st,
                        ledger_rx,
                        ancestry_ledger,
                        timing,
                        ack_digest,
                        pending,
                        timing_sink,
                    )
                }
                _ => Err((
                    IpcErrorCode::CoverageChanged,
                    "epoch not active for PollReady".to_owned(),
                )),
            };
            let _ = reply.send(res);
            true
        }
        WorkerCommand::GetBankAnchor { slot, reply } => {
            let res = match state.as_mut() {
                Some(st) => {
                    let _ = drain_epoch_queues(registry, st, timing, timing_sink);
                    if let Some(root) = st.bank_mgr.root_for_slot(slot) {
                        if let Some(delta) = st.bank_mgr.completed((slot, root.bank_id)) {
                            Ok(BankAnchorAck {
                                bank: delta.bank,
                                rooted_ingress_seq: root.rooted_ingress_seq,
                            })
                        } else {
                            Err((
                                IpcErrorCode::NotReady,
                                "rooted bank has not completed yet".to_owned(),
                            ))
                        }
                    } else {
                        Err((
                            IpcErrorCode::NotReady,
                            "no unique rooted anchor observed for slot".to_owned(),
                        ))
                    }
                }
                None => Err((
                    IpcErrorCode::NotReady,
                    "no active coverage epoch".to_owned(),
                )),
            };
            let _ = reply.send(res);
            true
        }
        WorkerCommand::QueryBankStatus { key, reply } => {
            let res = state.as_mut().map(|st| {
                let _ = drain_epoch_queues(registry, st, timing, timing_sink);
                let summary = st.bank_mgr.completed(key).map(|d| CompletedBankSummary {
                    completion: d.completion,
                    key_counts: d.key_counts.clone(),
                    delta_accounts: d.delta_accounts.clone(),
                });
                BankTrackerStatus {
                    pending_count: st.bank_mgr.pending_count(),
                    target_completed: summary.is_some(),
                    target_retired: st.bank_mgr.is_retired(key),
                    summary,
                }
            });
            let _ = reply.send(res);
            true
        }
        WorkerCommand::TickNow { now_mono_ns, reply } => {
            if let Some(st) = state.as_mut() {
                let _ = drain_epoch_queues(registry, st, timing, timing_sink);
                let _ = st.bank_mgr.poll_pending_and_deadlines(now_mono_ns);
                while try_publish_descendants(registry, st, timing, 1, timing_sink) {}
            }
            let _ = reply.send(());
            true
        }
        WorkerCommand::Flush { reply } => {
            if let Some(st) = state.as_mut() {
                // Synchronous Flush keeps full drain semantics while stepping through
                // ready descendants one generation at a time with heartbeat refreshes.
                let _ = drain_epoch_queues(registry, st, timing, timing_sink);
                while try_publish_descendants(registry, st, timing, 1, timing_sink) {}
            }
            let _ = reply.send(());
            true
        }
        #[cfg(any(test, feature = "lsb-test-hooks"))]
        WorkerCommand::SetTimingSinkForTest { sink, reply } => {
            timing_sink.0 = sink;
            let _ = reply.send(());
            true
        }
        #[cfg(any(test, feature = "lsb-test-hooks"))]
        WorkerCommand::ReplacePublishedHeadAccountForTest {
            key,
            lamports,
            data,
            reply,
        } => {
            let res = (|| -> Result<(), PublicationError> {
                let Some(st) = state.as_mut() else {
                    return Err(PublicationError::NotReady { state: 0 });
                };
                let Some(head) = st.published.as_mut() else {
                    return Err(PublicationError::NotReady { state: 1 });
                };
                let idx = st
                    .epoch
                    .manifest
                    .binary_search_by_key(&key, |m| m.key)
                    .map_err(|_| PublicationError::MissingManifestKey { key })?;
                let mut rec = *head.accounts[idx].encoding().record();
                rec.lamports = lamports;
                rec.data_len = u64::try_from(data.len()).map_err(|_| {
                    PublicationError::ArithmeticOverflow {
                        context: "test_account_data_len",
                    }
                })?;
                rec.data_sha256 =
                    solana_shm_accounts::publication::identity::raw_sha256(&data);
                rec.data_offset = 0;
                let replacement = BudgetedAccountEncoding::from_borrowed_data(
                    &st.epoch,
                    head.epoch_key,
                    &st.epoch.manifest[idx],
                    rec,
                    &data,
                )?;
                head.accounts[idx] = replacement;
                Ok(())
            })();
            let _ = reply.send(res);
            true
        }
        WorkerCommand::Shutdown => false,
    }
}

/// Reserves `metadata_index_bytes` before extracting [`VerifiedParentBinding`] from a verified
/// publication, then reconciles the ticket to [`VerifiedParentBinding::metadata_bytes_charge`].
///
/// Returns `(ticket, binding)` so destructuring `let (ticket, binding) = ...` guarantees
/// `binding` drops BEFORE `ticket` on every early exit or retry path (P1-07 / N1-01).
fn extract_budgeted_parent_binding(
    epoch: &ActiveEpoch,
    verified: &VerifiedPublication,
    exhaust_trigger: &'static str,
    extract_trigger: &'static str,
) -> Result<(BudgetTicket, VerifiedParentBinding), PublicationError> {
    let key_count = verified.validated().accounts().len() as u64;
    let pre_charge = key_count
        .checked_mul(ACCOUNT_STRIDE as u64)
        .and_then(|v| v.checked_add(std::mem::size_of::<VerifiedParentBinding>() as u64))
        .ok_or_else(|| {
            epoch.invalidate_with_cause(Invalidation::ResourceLimit, exhaust_trigger);
            PublicationError::ResourceLimit {
                resource: "metadata_index_bytes",
                current: u64::MAX,
                limit: epoch.budgets.metadata_index_bytes.limit(),
            }
        })?;
    let mut ticket = epoch
        .budgets
        .metadata_index_bytes
        .reserve(pre_charge)
        .inspect_err(|_| {
            epoch.invalidate_with_cause(Invalidation::ResourceLimit, exhaust_trigger);
        })?;
    let binding = verified.parent_binding().inspect_err(|err| {
        epoch.invalidate_with_cause(invalidation_for_pub_err(err), extract_trigger);
    })?;
    let actual_charge = binding.metadata_bytes_charge();
    if actual_charge > ticket.amount() {
        if let Err(err) = ticket.grow(actual_charge - ticket.amount()) {
            drop(binding);
            epoch.invalidate_with_cause(Invalidation::ResourceLimit, exhaust_trigger);
            return Err(err);
        }
    } else if actual_charge < ticket.amount() {
        ticket.shrink(ticket.amount() - actual_charge);
    }
    Ok((ticket, binding))
}

#[allow(clippy::too_many_arguments)]
fn finish_baseline_in_worker(
    registry: &PublicationRegistry,
    st: &mut WorkerEpochState,
    ledger_rx: &Receiver<AncestryLedgerEvent>,
    ancestry_ledger: &mut SourceAncestryLedger,
    timing: ProducerTimingConfig,
    ack_digest: [u8; 32],
    checked_args: Option<(u32, [u8; 32])>,
    timing_sink: &TimingSink,
) -> Result<ReadyAck, (IpcErrorCode, String)> {
    if st.epoch.is_revoked() {
        let reason = st
            .epoch
            .fatal_reason()
            .unwrap_or(Invalidation::SourceChanged);
        return Err((IpcErrorCode::from(reason), "epoch revoked".to_owned()));
    }
    if ack_digest != st.epoch.coverage.ack_digest {
        st.epoch.invalidate_with_cause(
            Invalidation::CoverageChanged,
            "finish_baseline_ack_digest_mismatch",
        );
        return Err((
            IpcErrorCode::CoverageChanged,
            "ack_digest mismatch".to_owned(),
        ));
    }
    if let Some(ref pub_state) = st.published {
        return Ok(pub_state.ready_ack);
    }

    let (batch_count, baseline_digest) = match checked_args {
        Some(v) => v,
        None => {
            return Err((
                IpcErrorCode::NotReady,
                "FinishBaseline has not been submitted yet".to_owned(),
            ));
        }
    };

    let mut revocation_retries: usize = 0;
    loop {
        // N0-01 / P0-01 / P1-05: drain a bounded slice of admitted revocation obligations and
        // snapshot `revocation_obligation_seq` BEFORE checking `in_flight_revocations` and
        // building. Returning `NotReady` when backlog remains keeps the worker responsive.
        let drain_outcome = drain_intake_bounded(st, timing, INTAKE_BOUNDED_MAX_EVENTS);
        let _ = drain_ancestry_ledger(ledger_rx, ancestry_ledger);
        if drain_outcome == IntakeDrainOutcome::ClockFailed || st.epoch.is_revoked() {
            let reason = st
                .epoch
                .fatal_reason()
                .unwrap_or(Invalidation::SourceChanged);
            return Err((IpcErrorCode::from(reason), "epoch revoked".to_owned()));
        }
        if drain_outcome == IntakeDrainOutcome::More {
            return Err((
                IpcErrorCode::NotReady,
                "intake backlog still draining before bootstrap publication".to_owned(),
            ));
        }
        let expected_rev_obs_seq = st.epoch.revocation_obligation_seq();
        if st.epoch.in_flight_revocations() > 0 {
            return Err((
                IpcErrorCode::NotReady,
                "pending revocation obligations must be processed before publication".to_owned(),
            ));
        }

        let t_begin = if timing.diagnostic_timing {
            monotonic_now_ns().ok()
        } else {
            None
        };

        let now_mono_ns = monotonic_now_ns().map_err(|_| {
            st.epoch.invalidate_with_cause(
                Invalidation::SourceUnhealthy,
                "finish_baseline_monotonic_clock_read",
            );
            (
                IpcErrorCode::SourceUnhealthy,
                "monotonic clock read failed".to_owned(),
            )
        })?;
        let publish_seq = registry.current_ingress_seq();

        // Full simultaneous-copy scratch accounting is enforced inside build_bootstrap_publication
        // (P1-07 / N1-10). Bind `bootstrap_scratch_ticket` BEFORE `verified` so on any early exit
        // reverse local drop order frees `verified` before refunding `publisher_scratch_bytes`.
        let NormalizedBootstrap {
            bootstrap_scratch_ticket,
            anchor_key: f_key,
            full_chain,
            epoch_key,
            expected_baseline_digest,
            verified,
            accounts: normalized_accounts,
            head_vec_ticket,
            baseline_meta_ticket,
            timing: build_timing,
        } = st.baseline.build_bootstrap_publication(
            &st.epoch,
            *registry.source(),
            &st.bank_mgr,
            ancestry_ledger,
            batch_count,
            baseline_digest,
            now_mono_ns,
            publish_seq,
            timing.diagnostic_timing,
        )?;

        // P1-01: re-drain and re-verify pre-activation parent completeness right before publish.
        let _ = drain_ancestry_ledger(ledger_rx, ancestry_ledger);
        {
            let bank = verified.validated().bank();
            if bank.parent_slot <= st.epoch.activation_slot_exclusive
                && ancestry_ledger
                    .resolve_rooted_parent(bank.parent_slot, bank.parent_last_blockhash)
                    != Some(bank.parent_bank_id)
            {
                st.epoch.invalidate_with_cause(
                    Invalidation::ForkUnproven,
                    "bootstrap_parent_ancestry_incomplete_before_publish",
                );
                return Err((
                    IpcErrorCode::ForkUnproven,
                    "pre-activation parent ancestry became incomplete or ambiguous before publish"
                        .to_owned(),
                ));
            }
        }
        if st.epoch.is_revoked() {
            let reason = st
                .epoch
                .fatal_reason()
                .unwrap_or(Invalidation::SourceChanged);
            return Err((
                IpcErrorCode::from(reason),
                "epoch revoked before publish".to_owned(),
            ));
        }

        let coverage = *verified.validated().coverage();
        // N1-01: extract and budget the direct-parent binding BEFORE publish consumes `verified`.
        // Bind `parent_binding_ticket` before `parent_binding` so reverse local drop order always
        // drops `parent_binding` before refunding `metadata_index_bytes`.
        let (parent_binding_ticket, parent_binding) = extract_budgeted_parent_binding(
            &st.epoch,
            &verified,
            "bootstrap_parent_binding_metadata_budget_exhausted",
            "bootstrap_parent_binding_extract",
        )
        .map_err(map_pub_err_to_ipc)?;
        let mut reg_timing = timing
            .diagnostic_timing
            .then(PublishRegistryTimings::default);
        let publish_result = st.epoch.publish_verified_with_timing(
            verified,
            expected_rev_obs_seq,
            reg_timing.as_mut(),
        );
        // N1-10: `verified` (and its prepared encoded file + ValidatedPage) was consumed and
        // dropped by `publish_verified_with_timing` after file write and publish/rollback.
        drop(bootstrap_scratch_ticket);
        let identity = match publish_result {
            Ok(id) => id,
            Err(PublishAttemptError::RevocationObligationPending) => {
                // N0-01 / P0-01: a revocation arrived during build/write/pre-commit. Discard this
                // prepared generation (dropping payloads before tickets cleanly), drain bounded
                // intake, and retry up to `MAX_REVOCATION_PUBLISH_RETRIES` before returning
                // non-fatal `NotReady` so a continuous revocation stream cannot livelock the worker.
                drop(parent_binding);
                drop(parent_binding_ticket);
                drop(normalized_accounts);
                drop(head_vec_ticket);
                drop(baseline_meta_ticket);
                revocation_retries += 1;
                if revocation_retries >= MAX_REVOCATION_PUBLISH_RETRIES {
                    let _ = drain_intake_bounded(st, timing, INTAKE_BOUNDED_MAX_EVENTS);
                    if st.epoch.is_revoked() {
                        let reason = st
                            .epoch
                            .fatal_reason()
                            .unwrap_or(Invalidation::SourceChanged);
                        return Err((IpcErrorCode::from(reason), "epoch revoked".to_owned()));
                    }
                    return Err((
                        IpcErrorCode::NotReady,
                        "revocation publish retry bound reached; retry PollReady".to_owned(),
                    ));
                }
                continue;
            }
            Err(PublishAttemptError::Fatal(err)) => {
                return Err(map_pub_err_to_ipc(err));
            }
        };

        // C2 / P1-07: release decoded baseline accounts and freeze epoch baselines without cloning Q.
        if let Err(err) = st.baseline.freeze_after_bootstrap(
            epoch_key,
            &st.epoch,
            expected_baseline_digest,
            baseline_meta_ticket,
        ) {
            st.epoch.invalidate_with_cause(
                invalidation_for_pub_err(&err),
                "bootstrap_freeze_epoch_baselines",
            );
            return Err(map_pub_err_to_ipc(err));
        }
        st.bank_mgr.mark_normalization_chain(&full_chain);
        st.bank_mgr.mark_published_bank(f_key);
        // N0-01: drain any revocation admitted immediately after Release against the freshly
        // registered bootstrap chain before granting owner Ready approval.
        let post_drain = drain_intake_bounded(st, timing, INTAKE_BOUNDED_MAX_EVENTS);
        if post_drain == IntakeDrainOutcome::ClockFailed || st.epoch.is_revoked() {
            let reason = st
                .epoch
                .fatal_reason()
                .unwrap_or(Invalidation::SourceChanged);
            return Err((
                IpcErrorCode::from(reason),
                "epoch revoked before owner Ready approval".to_owned(),
            ));
        }
        // P1-10: mark this epoch owner-approved Ready so authorized readers may now Pin.
        st.epoch.mark_owner_ready_approved();
        let ready_ack = ReadyAck {
            coverage,
            first_generation: identity.generation,
            publication_id: identity.publication_id,
        };
        st.published = Some(PublishedHeadState {
            bank_key: f_key,
            generation: identity.generation,
            publication_id: identity.publication_id,
            epoch_key,
            accounts: normalized_accounts,
            parent_binding,
            anchor_slot: coverage.anchor_slot,
            anchor_bank_id: coverage.anchor_bank_id,
            anchor_last_blockhash: coverage.anchor_last_blockhash,
            ready_ack,
            _head_vec_ticket: head_vec_ticket,
            _parent_binding_ticket: parent_binding_ticket,
        });

        if let (Some(bt), Some(rt)) = (build_timing, reg_timing) {
            let record = PublicationTimingRecord {
                source_uuid: identity.source_uuid,
                coverage_epoch: identity.coverage_epoch,
                generation: identity.generation,
                publication_id: identity.publication_id,
                slot: bt.slot,
                bank_id: bt.bank_id,
                completion_kind: CompletionKind::BootstrapRoot,
                file_len: rt.file_len,
                changed_keys: bt.changed_keys,
                changed_data_bytes: bt.changed_data_bytes,
                scratch_est_bytes: bt.scratch_est_bytes,
                t_begin,
                t_wire: Some(now_mono_ns),
                t_completion_verified: bt.t_completion_verified,
                t_encoded: bt.t_encoded,
                t_file_done: rt.t_file_done,
                t_acl_done: rt.t_acl_done,
                t_release_before: rt.t_release_before,
                t_release_after: rt.t_release_after,
            };
            timing_sink.emit(&record);
        }

        // P1-15 (strict policy): do NOT publish successor Descendants before returning the
        // FinishBaseline/PollReady ACK so the client observes `latest_generation == first_generation`
        // and can immediately pin & verify BootstrapRoot + PathProof. Subsequent worker ticks will
        // publish completed descendants while PinRegistryState preserves `first_generation`.
        return Ok(ready_ack);
    }
}

/// Publishes up to `max_generations` ready descendant banks (callers in the main loop and
/// `drain_epoch_queues` pass `1`). Returns `true` if at least one generation was published.
///
/// Heartbeat invariants (spec §2.1.1, §2.2.5):
/// - Written only by the `solLsbProducer` worker loop on real forward progress (no independent
///   timer), never on a revoked epoch.
/// - Monotonic clock read failures still revoke the epoch with `SourceUnhealthy`.
/// - P1-06 completion/fence-drain deadlines are not extended.
/// - Refreshing before verify and after `publish_verified` bounds the worst-case heartbeat gap
///   to `<= heartbeat_interval_ns + one publication` (~270 ms at 3515 keys).
fn try_publish_descendants(
    registry: &PublicationRegistry,
    st: &mut WorkerEpochState,
    timing: ProducerTimingConfig,
    max_generations: usize,
    timing_sink: &TimingSink,
) -> bool {
    let mut published_any = false;
    let mut published_count = 0usize;
    let mut revocation_retries: usize = 0;
    while published_count < max_generations {
        // N0-01 / P0-01 / P1-05: drain a bounded slice of admitted intake/revocation events and
        // snapshot `revocation_obligation_seq` BEFORE checking `in_flight_revocations` and
        // building. If more intake remains, yield back to the outer worker command loop.
        if drain_intake_bounded(st, timing, INTAKE_BOUNDED_MAX_EVENTS) != IntakeDrainOutcome::Empty
        {
            return published_any;
        }
        if st.epoch.is_revoked() || !st.epoch.is_ready() {
            return published_any;
        }
        let expected_rev_obs_seq = st.epoch.revocation_obligation_seq();
        if st.epoch.in_flight_revocations() > 0 {
            return published_any;
        }
        let Some(ref head) = st.published else {
            return published_any;
        };
        let children = st.bank_mgr.completed_children_of(head.bank_key);
        if children.is_empty() {
            return published_any;
        }
        if children.len() > 1 {
            // Multiple competing child banks at the next step: never guess (§2.2.5).
            st.epoch.invalidate_with_cause(
                Invalidation::ForkUnproven,
                "descendant_multiple_competing_children",
            );
            return published_any;
        }
        let child_key = children[0];
        // N0-02: pre-publish check verifying `child_key` is still permitted under `head.bank_key`
        // and not excluded by any validated Confirmed/Rooted authoritative sibling edge.
        if !st.bank_mgr.check_can_publish_child(head.bank_key, child_key) {
            return published_any;
        }
        let Some(child_delta) = st.bank_mgr.completed(child_key) else {
            return published_any;
        };
        let t_begin = if timing.diagnostic_timing {
            monotonic_now_ns().ok()
        } else {
            None
        };
        let diag_ctx = if timing.diagnostic_timing {
            let changed_keys = child_delta.delta_accounts.len() as u64;
            let changed_data_bytes = child_delta
                .delta_accounts
                .iter()
                .fold(0u64, |sum, a| sum.saturating_add(a.data.len() as u64));
            Some((
                child_delta.bank.slot,
                child_delta.bank.bank_id,
                changed_keys,
                changed_data_bytes,
            ))
        } else {
            None
        };

        // P1-07 / C2-C5: charge EVERY simultaneously live temporary allocation during Descendant
        // construction and VerifiedPublication::verify_shared:
        //   - encoded 4096-aligned output buffer (`encoded_file_est`)
        //   - 1x compatibility ValidatedPage materialization (`next_accounts_bytes + baselines_bytes`)
        //   - temporary working copy/verification overhead for changed keys (`changed_delta_bytes`)
        //   - fixed planning/verification tables (`fixed_tables`)
        // Unchanged accounts and frozen baselines are borrowed without cloning inputs or self-decode.
        let mut next_accounts_bytes = FIXED_ENTRY_OVERHEAD_BYTES;
        let mut changed_delta_bytes = 0u64;
        for (idx, entry) in st.epoch.manifest.iter().enumerate() {
            let kc = child_delta.key_counts[idx];
            if kc.admitted > 0 {
                let Ok(pos) = child_delta
                    .delta_accounts
                    .binary_search_by_key(&entry.key, |a| a.record.key)
                else {
                    st.epoch.invalidate_with_cause(
                        Invalidation::SourceGap,
                        "descendant_delta_missing_declared_key_sizing",
                    );
                    return published_any;
                };
                let d_len = child_delta.delta_accounts[pos].data.len();
                let Ok(c) = account_payload_charge(d_len) else {
                    st.epoch.invalidate_with_cause(
                        Invalidation::ResourceLimit,
                        "descendant_changed_account_charge_overflow",
                    );
                    return published_any;
                };
                let Ok(ret_c) = vec_capacity_charge(
                    d_len,
                    (std::mem::size_of::<BudgetedAccountEncoding>() as u64)
                        .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES),
                ) else {
                    st.epoch.invalidate_with_cause(
                        Invalidation::ResourceLimit,
                        "descendant_changed_retained_charge_overflow",
                    );
                    return published_any;
                };
                next_accounts_bytes = next_accounts_bytes.saturating_add(c);
                changed_delta_bytes = changed_delta_bytes.saturating_add(ret_c);
            } else {
                let a = head.accounts[idx].encoding();
                let Ok(c) = account_payload_charge(a.data().len()) else {
                    st.epoch.invalidate_with_cause(
                        Invalidation::ResourceLimit,
                        "descendant_unchanged_account_charge_overflow",
                    );
                    return published_any;
                };
                next_accounts_bytes = next_accounts_bytes.saturating_add(c);
            }
        }
        let Ok(baselines_bytes) = st.baseline.raw_batches_charge() else {
            st.epoch.invalidate_with_cause(
                Invalidation::ResourceLimit,
                "descendant_baselines_bytes_overflow",
            );
            return published_any;
        };
        let fixed_tables = 2048u64
            .saturating_add((st.epoch.manifest.len() as u64).saturating_mul(64 + 256 + 64 + 16))
            .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES * 4);
        let raw_file_est = fixed_tables
            .saturating_add(next_accounts_bytes)
            .saturating_add(baselines_bytes);
        let Ok(encoded_file_est) = align4096(raw_file_est) else {
            st.epoch.invalidate_with_cause(
                Invalidation::ResourceLimit,
                "descendant_aligned_file_size_overflow",
            );
            return published_any;
        };
        let Some(scratch_est) = next_accounts_bytes
            .checked_add(baselines_bytes)
            .and_then(|v| v.checked_add(encoded_file_est))
            .and_then(|v| v.checked_add(changed_delta_bytes))
            .and_then(|v| v.checked_add(fixed_tables))
        else {
            st.epoch.invalidate_with_cause(
                Invalidation::ResourceLimit,
                "descendant_scratch_calculation_overflow",
            );
            return published_any;
        };
        let Ok(_scratch) = st
            .epoch
            .budgets
            .publisher_scratch_bytes
            .reserve(scratch_est)
        else {
            st.epoch.invalidate_with_cause(
                Invalidation::ResourceLimit,
                "descendant_scratch_budget_exhausted",
            );
            return published_any;
        };

        // Pre-reserve the next head Vec container ticket BEFORE allocating or publishing so
        // installing the new head after Release cannot fail (design §b.2).
        let head_vec_charge = match vec_capacity_charge(
            head.accounts
                .len()
                .saturating_mul(std::mem::size_of::<Arc<BudgetedAccountEncoding>>()),
            FIXED_ENTRY_OVERHEAD_BYTES,
        ) {
            Ok(c) => c,
            Err(_) => {
                st.epoch.invalidate_with_cause(
                    Invalidation::ResourceLimit,
                    "descendant_head_vec_charge_overflow",
                );
                return published_any;
            }
        };
        let Ok(next_head_vec_ticket) = st
            .epoch
            .budgets
            .metadata_index_bytes
            .reserve(head_vec_charge)
        else {
            st.epoch.invalidate_with_cause(
                Invalidation::ResourceLimit,
                "descendant_head_vec_metadata_budget_exhausted",
            );
            return published_any;
        };

        // Build next_shared_accounts: unchanged keys clone only the Arc (zero copy, zero SHA,
        // existing BudgetTicket stays alive); changed keys construct a newly certified
        // BudgetedAccountEncoding AFTER setting covered_observed_seq = kc.last_ingress_seq.
        let head_epoch_key = head.epoch_key;
        let mut next_shared_accounts: Vec<Arc<BudgetedAccountEncoding>> =
            Vec::with_capacity(head.accounts.len());
        for (idx, entry) in st.epoch.manifest.iter().enumerate() {
            let kc = child_delta.key_counts[idx];
            if kc.admitted > 0 {
                let Ok(pos) = child_delta
                    .delta_accounts
                    .binary_search_by_key(&entry.key, |a| a.record.key)
                else {
                    st.epoch.invalidate_with_cause(
                        Invalidation::SourceGap,
                        "descendant_delta_missing_declared_key_build",
                    );
                    return published_any;
                };
                let delta_acc = &child_delta.delta_accounts[pos];
                let mut updated_rec = delta_acc.record;
                updated_rec.covered_observed_seq = kc.last_ingress_seq;
                let budgeted = match BudgetedAccountEncoding::from_borrowed_data(
                    &st.epoch,
                    head_epoch_key,
                    entry,
                    updated_rec,
                    &delta_acc.data,
                ) {
                    Ok(b) => b,
                    Err(err) => {
                        st.epoch.invalidate_with_cause(
                            invalidation_for_pub_err(&err),
                            "descendant_changed_account_certify_or_budget",
                        );
                        return published_any;
                    }
                };
                next_shared_accounts.push(budgeted);
            } else {
                next_shared_accounts.push(Arc::clone(&head.accounts[idx]));
            }
        }

        let Some(next_gen) = head.generation.checked_add(1) else {
            st.epoch.invalidate_with_cause(
                Invalidation::ResourceLimit,
                "descendant_generation_overflow",
            );
            return published_any;
        };
        let snap = st.epoch.control_snapshot();
        if st.epoch.is_revoked() {
            return published_any;
        }
        let comp = child_delta.completion;
        let head_publication_id = head.publication_id;
        let head_anchor_slot = head.anchor_slot;
        let head_anchor_bank_id = head.anchor_bank_id;
        let head_anchor_last_blockhash = head.anchor_last_blockhash;
        let Some(now_mono_ns) = read_monotonic_or_fail(&st.epoch) else {
            return published_any;
        };
        // End borrows of `st.published` / `st.bank_mgr` before refreshing the heartbeat (zero
        // extra clones of `delta_accounts` so P1-07 scratch accounting is unchanged).
        // Refresh heartbeat before heavy verify/encode/publish work (bounded gap <= interval +
        // one publication; spec §2.1.1, §2.2.5).
        maybe_update_heartbeat(st, timing, now_mono_ns);
        let Some(child_delta) = st.bank_mgr.completed(child_key) else {
            return published_any;
        };
        let facts = CompletionFacts {
            kind: CompletionKind::Descendant,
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
            parent_publication_id: head_publication_id,
            account_events_digest: comp.account_events_digest,
            transactions_digest: comp.transactions_digest,
            entries_digest: comp.entries_digest,
            first_account_mono_ns: comp.first_account_mono_ns,
            last_account_mono_ns: comp.last_account_mono_ns,
            seal_mono_ns: comp.seal_mono_ns,
        };
        let completion = match VerifiedCompletion::verify(
            &facts,
            &child_delta.bank,
            &st.epoch.manifest,
            &child_delta.key_counts,
            &child_delta.delta_accounts,
            &st.epoch.limits,
        ) {
            Ok(c) => c,
            Err(err) => {
                st.epoch.invalidate_with_cause(
                    invalidation_for_pub_err(&err),
                    "descendant_verified_completion",
                );
                return published_any;
            }
        };
        let t_completion_verified = if timing.diagnostic_timing {
            monotonic_now_ns().ok()
        } else {
            None
        };
        let Some((frozen_baselines, expected_baseline_digest)) = st.baseline.frozen_baselines()
        else {
            st.epoch.invalidate_with_cause(
                Invalidation::SourceGap,
                "descendant_missing_frozen_epoch_baselines",
            );
            return published_any;
        };
        let account_refs: Vec<&VerifiedAccountEncoding> =
            next_shared_accounts.iter().map(|a| a.encoding()).collect();
        let Some(head_for_parent) = st.published.as_ref() else {
            return published_any;
        };
        let source = *registry.source();
        let shared_inputs = SharedPublicationInputs {
            generation: next_gen,
            source: &source,
            coverage_epoch: st.epoch.coverage_epoch,
            activation_slot_exclusive: st.epoch.activation_slot_exclusive,
            activation_seq: st.epoch.activation_seq,
            registration_request_id: st.epoch.coverage.registration_request_id,
            coverage_flags: COVERAGE_FLAG_FULL_MANIFEST_PRE_DROP,
            anchor_slot: head_anchor_slot,
            anchor_bank_id: head_anchor_bank_id,
            anchor_last_blockhash: head_anchor_last_blockhash,
            limits: &st.epoch.limits,
            bank: &child_delta.bank,
            completion: &completion,
            manifest: &st.epoch.manifest,
            accounts: &account_refs,
            key_counts: &child_delta.key_counts,
            baselines: frozen_baselines,
            expected_baseline_digest,
            path_proof: None,
            parent: Some(&head_for_parent.parent_binding),
            published_mono_ns: now_mono_ns,
            publish_ingress_high_seq: registry.current_ingress_seq(),
            revocation_epoch: snap.revocation_epoch,
        };

        let verified = match VerifiedPublication::verify_shared(shared_inputs) {
            Ok(v) => v,
            Err(err) => {
                st.epoch.invalidate_with_cause(
                    invalidation_for_pub_err(&err),
                    "descendant_verified_publication",
                );
                return published_any;
            }
        };
        let t_encoded = if timing.diagnostic_timing {
            monotonic_now_ns().ok()
        } else {
            None
        };
        // N1-01: extract and budget the next direct-parent binding BEFORE publish consumes
        // `verified`, while the previous head's binding is still live (simultaneous accounting).
        // Bind `next_parent_binding_ticket` before `next_parent_binding` so reverse local drop
        // order always drops the binding before refunding `metadata_index_bytes`.
        let Ok((next_parent_binding_ticket, next_parent_binding)) =
            extract_budgeted_parent_binding(
                &st.epoch,
                &verified,
                "descendant_parent_binding_metadata_budget_exhausted",
                "descendant_parent_binding_extract",
            )
        else {
            return published_any;
        };
        let mut reg_timing = timing
            .diagnostic_timing
            .then(PublishRegistryTimings::default);
        let identity = match st.epoch.publish_verified_with_timing(
            verified,
            expected_rev_obs_seq,
            reg_timing.as_mut(),
        ) {
            Ok(id) => id,
            Err(PublishAttemptError::RevocationObligationPending) => {
                // N0-01 / P0-01: a revocation obligation was admitted during encoding/writing/pre-commit.
                // Discard prepared generation & temporary tickets without invalidating, drain a
                // bounded intake slice, refresh heartbeat on progress, and retry up to
                // `MAX_REVOCATION_PUBLISH_RETRIES` before yielding to the outer worker loop.
                drop(next_parent_binding);
                drop(next_parent_binding_ticket);
                drop(next_shared_accounts);
                drop(next_head_vec_ticket);
                drop(_scratch);
                let drain_outcome = drain_intake_bounded(st, timing, INTAKE_BOUNDED_MAX_EVENTS);
                let Some(now_retry) = read_monotonic_or_fail(&st.epoch) else {
                    return published_any;
                };
                maybe_update_heartbeat(st, timing, now_retry);
                revocation_retries += 1;
                if drain_outcome != IntakeDrainOutcome::Empty
                    || st.epoch.is_revoked()
                    || !st.epoch.is_ready()
                    || st.epoch.in_flight_revocations() > 0
                    || revocation_retries >= MAX_REVOCATION_PUBLISH_RETRIES
                {
                    return published_any;
                }
                continue;
            }
            Err(PublishAttemptError::Fatal(err)) => {
                if !st.epoch.is_revoked() {
                    st.epoch.invalidate_with_cause(
                        invalidation_for_pub_err(&err),
                        "descendant_publish_verified",
                    );
                }
                return published_any;
            }
        };

        st.bank_mgr.mark_published_bank(child_key);
        if let Some(ref mut head_mut) = st.published {
            // Infallible head swap: all new per-account tickets, next_head_vec_ticket, and
            // next_parent_binding_ticket were reserved before publish_verified. Drop old payloads
            // (`old_accounts`, `old_parent_binding`) strictly BEFORE refunding their tickets.
            let old_accounts = std::mem::replace(&mut head_mut.accounts, next_shared_accounts);
            let old_parent_binding =
                std::mem::replace(&mut head_mut.parent_binding, next_parent_binding);
            let old_vec_ticket =
                std::mem::replace(&mut head_mut._head_vec_ticket, next_head_vec_ticket);
            let old_parent_binding_ticket = std::mem::replace(
                &mut head_mut._parent_binding_ticket,
                next_parent_binding_ticket,
            );
            drop(old_accounts);
            drop(old_parent_binding);
            drop(old_vec_ticket);
            drop(old_parent_binding_ticket);
            head_mut.bank_key = child_key;
            head_mut.generation = identity.generation;
            head_mut.publication_id = identity.publication_id;
        }
        published_any = true;
        published_count += 1;
        revocation_retries = 0;

        // Refresh heartbeat immediately after `publish_verified` using a fresh monotonic clock
        // read (failure revokes with SourceUnhealthy; never updates on a revoked epoch).
        let Some(after_publish_ns) = read_monotonic_or_fail(&st.epoch) else {
            return published_any;
        };
        maybe_update_heartbeat(st, timing, after_publish_ns);

        if let (Some((slot, bank_id, changed_keys, changed_data_bytes)), Some(rt)) =
            (diag_ctx, reg_timing)
        {
            let record = PublicationTimingRecord {
                source_uuid: identity.source_uuid,
                coverage_epoch: identity.coverage_epoch,
                generation: identity.generation,
                publication_id: identity.publication_id,
                slot,
                bank_id,
                completion_kind: CompletionKind::Descendant,
                file_len: rt.file_len,
                changed_keys,
                changed_data_bytes,
                scratch_est_bytes: scratch_est,
                t_begin,
                t_wire: Some(now_mono_ns),
                t_completion_verified,
                t_encoded,
                t_file_done: rt.t_file_done,
                t_acl_done: rt.t_acl_done,
                t_release_before: rt.t_release_before,
                t_release_after: rt.t_release_after,
            };
            timing_sink.emit(&record);
        }
    }
    published_any
}

fn ipc_code_to_pub_err(code: IpcErrorCode, detail: String) -> PublicationError {
    if let Some(inv) = Invalidation::from_code(u64::from(code.code())) {
        return PublicationError::Revoked {
            reason: inv,
            revocation_epoch: 0,
        };
    }
    match code {
        IpcErrorCode::NotReady => PublicationError::NotReady { state: 1 },
        IpcErrorCode::SessionBusy => PublicationError::SessionBusy,
        IpcErrorCode::PublicationGone => PublicationError::PublicationGone { generation: 0 },
        IpcErrorCode::UnknownPin => PublicationError::UnknownPin { pin_id: 0 },
        IpcErrorCode::PeerRejected => PublicationError::PeerRejected {
            expected_uid: 0,
            actual_uid: 0,
        },
        _ => PublicationError::InvalidProtocol { detail },
    }
}
