//! Single-threaded LS-B publication producer loop, frozen §2.2.6 public interface, and IPC wiring.

use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use arc_swap::ArcSwapOption;
use crossbeam_channel::{Receiver, Sender};
use solana_shm_accounts::publication::codec::{
    CompletionFacts, PublicationInputs, VerifiedCompletion, VerifiedPublication,
};
use solana_shm_accounts::publication::control::{monotonic_now_ns, ControlSnapshot};
use solana_shm_accounts::publication::identity::{
    CompletionRecord, KeyCountRecord, OwnedAccountRecord, OwnedBaselineBatch, PublicationIdentity,
};
use solana_shm_accounts::publication::layout::{
    CompletionKind, COVERAGE_FLAG_FULL_MANIFEST_PRE_DROP,
};
use solana_shm_accounts::publication::{Invalidation, IpcErrorCode, PublicationError};

use crate::publication::bank::{
    BankKey, BankManager, DEFAULT_COMPLETION_DEADLINE_NS, DEFAULT_FENCE_DRAIN_DEADLINE_NS,
};
use crate::publication::baseline::{BaselineStore, NormalizedBootstrap};
use crate::publication::budget::{BudgetTicket, FIXED_ENTRY_OVERHEAD_BYTES};
use crate::publication::ingress::{
    AccountIngress, BankMeta, BorrowedAccount, ControlEvent, EpochIntake, EpochIntakeChannels,
    IntakeEvent, ReconstructionReceipt,
};
use crate::publication::protocol::{
    invalidation_for_pub_err, map_pub_err_to_ipc, BankAnchorAck, BaselineBatch, IpcBackend,
    PublicationIpcServer, ReadyAck,
};
use crate::publication::registry::{
    ActiveEpoch, PublicationRegistry, PublicationRegistryConfig, RegisterManifest, RegistrationAck,
};

/// Timing knobs for the producer loop (spec §2.1.6 defaults; overridable in tests).
#[derive(Debug, Clone, Copy)]
pub struct ProducerTimingConfig {
    pub completion_deadline_ns: u64,
    pub fence_drain_deadline_ns: u64,
    pub heartbeat_interval_ns: u64,
}

impl Default for ProducerTimingConfig {
    fn default() -> Self {
        Self {
            completion_deadline_ns: DEFAULT_COMPLETION_DEADLINE_NS,
            fence_drain_deadline_ns: DEFAULT_FENCE_DRAIN_DEADLINE_NS,
            heartbeat_interval_ns: 100_000_000, // 100ms per spec §2.1.6 (500ms timeout)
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
    Shutdown,
}

struct PublishedHeadState {
    bank_key: BankKey,
    generation: u64,
    publication_id: [u8; 32],
    accounts: Vec<OwnedAccountRecord>,
    baselines: Vec<OwnedBaselineBatch>,
    anchor_slot: u64,
    anchor_bank_id: u64,
    anchor_last_blockhash: [u8; 32],
    ready_ack: ReadyAck,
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
    current_intake: Arc<ArcSwapOption<EpochIntake>>,
    cmd_tx: Sender<WorkerCommand>,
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
        let current_intake = Arc::new(ArcSwapOption::from(None));
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<WorkerCommand>(256);

        let reg_for_worker = Arc::clone(&registry);
        let worker_handle = thread::Builder::new()
            .name("solLsbProducer".to_owned())
            .spawn(move || {
                run_producer_worker(reg_for_worker, cmd_rx, timing);
            })?;

        let producer = Arc::new(Self {
            registry,
            current_intake,
            cmd_tx,
            ipc_server: Mutex::new(None),
            worker_thread: Mutex::new(Some(worker_handle)),
            stopped: AtomicBool::new(false),
        });

        if let Some(socket_path) = control_socket {
            let cloned = Arc::clone(&producer);
            let backend: Arc<dyn IpcBackend> = cloned;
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
        self.registry.observe_callback(input.slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(AccountIngress::noop());
        };
        intake.admit_account(&self.registry, input)
    }

    pub fn close_accounts(&self, meta: BankMeta) -> Result<(), PublicationError> {
        self.registry.observe_callback(meta.slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(());
        };
        intake.close_accounts(&self.registry, meta)
    }

    pub fn on_reconstructed(&self, receipt: ReconstructionReceipt) -> Result<(), PublicationError> {
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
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
                epoch.invalidate(Invalidation::ResourceLimit);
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
        self.registry.observe_callback(slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(());
        };
        intake.enqueue_created_bank(&self.registry, slot, bank_id, parent_slot, callback_mono_ns)
    }

    pub fn on_processed(
        &self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        self.registry.observe_callback(slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(());
        };
        intake.enqueue_processed(&self.registry, slot, bank_id, parent_slot, callback_mono_ns)
    }

    pub fn on_confirmed(
        &self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        self.registry.observe_callback(slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(());
        };
        intake.enqueue_confirmed(&self.registry, slot, bank_id, parent_slot, callback_mono_ns)
    }

    pub fn on_rooted(
        &self,
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        callback_mono_ns: u64,
    ) -> Result<(), PublicationError> {
        self.registry.observe_callback(slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(());
        };
        intake.enqueue_rooted(&self.registry, slot, bank_id, parent_slot, callback_mono_ns)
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
        self.registry.observe_callback(slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(());
        };
        intake.enqueue_transaction(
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
        self.registry.observe_callback(slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(());
        };
        intake.enqueue_entry(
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
        self.registry.observe_callback(slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(());
        };
        intake.enqueue_block_footer(
            &self.registry,
            slot,
            bank_id,
            footer_digest,
            callback_mono_ns,
        )
    }

    pub fn on_dead_slot(&self, slot: u64) -> Result<(), PublicationError> {
        self.registry.observe_callback(slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(());
        };
        intake.enqueue_dead_slot(&self.registry, slot)
    }

    pub fn on_cleared_bank(&self, slot: u64, cleared_bank_id: u64) -> Result<(), PublicationError> {
        self.registry.observe_callback(slot);
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
            return Ok(());
        };
        intake.enqueue_cleared_bank(&self.registry, slot, cleared_bank_id)
    }

    pub fn on_reconstruction_gc(&self, cutoff_slot: u64) -> Result<(), PublicationError> {
        let guard = self.current_intake.load();
        let Some(ref intake) = *guard else {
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

    /// Stops IPC server, invalidates active epoch (`SourceChanged`), and joins worker thread.
    pub fn shutdown(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        self.registry.shutdown();
        self.current_intake.store(None);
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
        let (ack, epoch) = self.registry.register_for_session(session_id, request)?;
        let EpochIntakeChannels {
            intake,
            intake_rx,
            control_rx,
        } = EpochIntake::create(Arc::clone(&epoch))?;
        self.current_intake.store(Some(Arc::clone(&intake)));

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

    fn on_owner_closed(&self, session_id: u64, reason: Invalidation) {
        let _ = self.registry.close_owner_session(session_id, reason);
    }

    fn on_reader_disconnected(&self, session_id: u64) {
        self.registry.disconnect_reader_session(session_id);
    }
}

fn read_monotonic_or_fail(epoch: &ActiveEpoch) -> Option<u64> {
    match monotonic_now_ns() {
        Ok(now) => Some(now),
        Err(_) => {
            epoch.invalidate(Invalidation::SourceUnhealthy);
            None
        }
    }
}

fn run_producer_worker(
    registry: Arc<PublicationRegistry>,
    cmd_rx: Receiver<WorkerCommand>,
    timing: ProducerTimingConfig,
) {
    let mut state: Option<WorkerEpochState> = None;

    loop {
        if let Some(ref mut st) = state {
            // Drain control & intake non-blockingly before waiting, so flush/commands observe latest state.
            drain_epoch_queues(&registry, st);

            if let Some(now) = read_monotonic_or_fail(&st.epoch) {
                if now.saturating_sub(st.last_heartbeat_ns) >= timing.heartbeat_interval_ns {
                    if !st.epoch.is_revoked() {
                        st.epoch.update_heartbeat(now);
                    }
                    st.last_heartbeat_ns = now;
                }
                let _ = st.bank_mgr.poll_pending_and_deadlines(now);
                try_publish_descendants(&registry, st);
            }

            let mut sel = crossbeam_channel::Select::new();
            let idx_cmd = sel.recv(&cmd_rx);
            let idx_ctrl = sel.recv(&st.control_rx);
            let idx_intake = sel.recv(&st.intake_rx);

            match sel.ready_timeout(Duration::from_millis(20)) {
                Ok(idx) if idx == idx_cmd => {
                    if let Ok(cmd) = cmd_rx.try_recv() {
                        if !handle_worker_command(&registry, &mut state, cmd, timing) {
                            break;
                        }
                    }
                }
                Ok(idx) if idx == idx_ctrl => {
                    if let Ok(ev) = st.control_rx.try_recv() {
                        if let Some(now) = read_monotonic_or_fail(&st.epoch) {
                            let _ = st.bank_mgr.handle_control_event(ev, now);
                            try_publish_descendants(&registry, st);
                        }
                    }
                }
                Ok(idx) if idx == idx_intake => {
                    if let Ok(ev) = st.intake_rx.try_recv() {
                        if let Some(now) = read_monotonic_or_fail(&st.epoch) {
                            let _ = st.bank_mgr.handle_intake_event(ev, now);
                            try_publish_descendants(&registry, st);
                        }
                    }
                }
                Ok(_) | Err(_) => {}
            }
        } else {
            match cmd_rx.recv() {
                Ok(cmd) => {
                    if !handle_worker_command(&registry, &mut state, cmd, timing) {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }
}

fn drain_epoch_queues(registry: &PublicationRegistry, st: &mut WorkerEpochState) {
    while let Ok(ev) = st.intake_rx.try_recv() {
        let Some(now) = read_monotonic_or_fail(&st.epoch) else {
            return;
        };
        let _ = st.bank_mgr.handle_intake_event(ev, now);
    }
    while let Ok(ev) = st.control_rx.try_recv() {
        let Some(now) = read_monotonic_or_fail(&st.epoch) else {
            return;
        };
        let _ = st.bank_mgr.handle_control_event(ev, now);
    }
    let Some(now) = read_monotonic_or_fail(&st.epoch) else {
        return;
    };
    let _ = st.bank_mgr.poll_pending_and_deadlines(now);
    try_publish_descendants(registry, st);
}

fn handle_worker_command(
    registry: &PublicationRegistry,
    state: &mut Option<WorkerEpochState>,
    cmd: WorkerCommand,
    timing: ProducerTimingConfig,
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
                    epoch.invalidate(Invalidation::SourceUnhealthy);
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
                    drain_epoch_queues(registry, st);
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
                    drain_epoch_queues(registry, st);
                    st.pending_finish = Some((batch_count, baseline_digest));
                    finish_baseline_in_worker(
                        registry,
                        st,
                        ack_digest,
                        Some((batch_count, baseline_digest)),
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
                    drain_epoch_queues(registry, st);
                    match st.baseline.submitted_summary() {
                        Ok(summary) => {
                            st.pending_finish = Some(summary);
                            finish_baseline_in_worker(registry, st, ack_digest, Some(summary))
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
                    drain_epoch_queues(registry, st);
                    let pending = st.pending_finish;
                    finish_baseline_in_worker(registry, st, ack_digest, pending)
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
                    drain_epoch_queues(registry, st);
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
                drain_epoch_queues(registry, st);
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
                drain_epoch_queues(registry, st);
                let _ = st.bank_mgr.poll_pending_and_deadlines(now_mono_ns);
                try_publish_descendants(registry, st);
            }
            let _ = reply.send(());
            true
        }
        WorkerCommand::Flush { reply } => {
            if let Some(st) = state.as_mut() {
                drain_epoch_queues(registry, st);
            }
            let _ = reply.send(());
            true
        }
        WorkerCommand::Shutdown => false,
    }
}

fn finish_baseline_in_worker(
    registry: &PublicationRegistry,
    st: &mut WorkerEpochState,
    ack_digest: [u8; 32],
    checked_args: Option<(u32, [u8; 32])>,
) -> Result<ReadyAck, (IpcErrorCode, String)> {
    if st.epoch.is_revoked() {
        let reason = st
            .epoch
            .fatal_reason()
            .unwrap_or(Invalidation::SourceChanged);
        return Err((IpcErrorCode::from(reason), "epoch revoked".to_owned()));
    }
    if ack_digest != st.epoch.coverage.ack_digest {
        st.epoch.invalidate(Invalidation::CoverageChanged);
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

    let now_mono_ns = monotonic_now_ns().map_err(|_| {
        st.epoch.invalidate(Invalidation::SourceUnhealthy);
        (
            IpcErrorCode::SourceUnhealthy,
            "monotonic clock read failed".to_owned(),
        )
    })?;
    let publish_seq = registry.current_ingress_seq();

    // Charge scratch before assembling & encoding full BootstrapRoot page (§2.1.6).
    let scratch_est = st
        .epoch
        .limits
        .publication_file_bytes
        .min(FIXED_ENTRY_OVERHEAD_BYTES * 64);
    let _scratch = st
        .epoch
        .budgets
        .publisher_scratch_bytes
        .reserve(scratch_est)
        .map_err(|_| {
            st.epoch.invalidate(Invalidation::ResourceLimit);
            (
                IpcErrorCode::ResourceLimit,
                "publisher scratch budget exhausted before BootstrapRoot".to_owned(),
            )
        })?;

    let NormalizedBootstrap {
        anchor_key: f_key,
        verified,
        accounts: normalized_accounts,
        baselines: owned_batches,
    } = st.baseline.build_bootstrap_publication(
        &st.epoch,
        *registry.source(),
        &st.bank_mgr,
        batch_count,
        baseline_digest,
        now_mono_ns,
        publish_seq,
    )?;

    let coverage = *verified.validated().coverage();
    let identity = st
        .epoch
        .publish_verified(verified)
        .map_err(map_pub_err_to_ipc)?;

    st.bank_mgr.mark_published_bank(f_key);
    let ready_ack = ReadyAck {
        coverage,
        first_generation: identity.generation,
        publication_id: identity.publication_id,
    };
    st.published = Some(PublishedHeadState {
        bank_key: f_key,
        generation: identity.generation,
        publication_id: identity.publication_id,
        accounts: normalized_accounts,
        baselines: owned_batches,
        anchor_slot: coverage.anchor_slot,
        anchor_bank_id: coverage.anchor_bank_id,
        anchor_last_blockhash: coverage.anchor_last_blockhash,
        ready_ack,
    });

    // Immediately publish any already-completed processed descendant banks extending F.
    try_publish_descendants(registry, st);
    Ok(ready_ack)
}

fn try_publish_descendants(registry: &PublicationRegistry, st: &mut WorkerEpochState) {
    if st.epoch.is_revoked() || !st.epoch.is_ready() {
        return;
    }
    loop {
        let Some(ref head) = st.published else {
            return;
        };
        let children = st.bank_mgr.completed_children_of(head.bank_key);
        if children.is_empty() {
            return;
        }
        if children.len() > 1 {
            // Multiple competing child banks at the next step: never guess (§2.2.5).
            st.epoch.invalidate(Invalidation::ForkUnproven);
            return;
        }
        let child_key = children[0];
        let Some(child_delta) = st.bank_mgr.completed(child_key) else {
            return;
        };

        // Charge scratch before cloning & encoding the Descendant page (§2.1.6).
        let scratch_est = head
            .accounts
            .iter()
            .fold(FIXED_ENTRY_OVERHEAD_BYTES * 8, |acc, a| {
                acc.saturating_add(a.data.len() as u64)
                    .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES)
            });
        let Ok(_scratch) = st
            .epoch
            .budgets
            .publisher_scratch_bytes
            .reserve(scratch_est)
        else {
            st.epoch.invalidate(Invalidation::ResourceLimit);
            return;
        };

        let mut next_accounts = head.accounts.clone();
        for (idx, entry) in st.epoch.manifest.iter().enumerate() {
            let kc = child_delta.key_counts[idx];
            if kc.admitted > 0 {
                let Ok(pos) = child_delta
                    .delta_accounts
                    .binary_search_by_key(&entry.key, |a| a.record.key)
                else {
                    st.epoch.invalidate(Invalidation::SourceGap);
                    return;
                };
                let mut updated = child_delta.delta_accounts[pos].clone();
                updated.record.covered_observed_seq = kc.last_ingress_seq;
                next_accounts[idx] = updated;
            }
        }

        let Some(next_gen) = head.generation.checked_add(1) else {
            st.epoch.invalidate(Invalidation::ResourceLimit);
            return;
        };
        let snap = st.epoch.control_snapshot();
        if st.epoch.is_revoked() {
            return;
        }
        let comp = child_delta.completion;
        let Some(now_mono_ns) = read_monotonic_or_fail(&st.epoch) else {
            return;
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
            parent_publication_id: head.publication_id,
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
                st.epoch.invalidate(invalidation_for_pub_err(&err));
                return;
            }
        };
        let inputs = PublicationInputs {
            generation: next_gen,
            source: *registry.source(),
            coverage_epoch: st.epoch.coverage_epoch,
            activation_slot_exclusive: st.epoch.activation_slot_exclusive,
            activation_seq: st.epoch.activation_seq,
            registration_request_id: st.epoch.coverage.registration_request_id,
            coverage_flags: COVERAGE_FLAG_FULL_MANIFEST_PRE_DROP,
            anchor_slot: head.anchor_slot,
            anchor_bank_id: head.anchor_bank_id,
            anchor_last_blockhash: head.anchor_last_blockhash,
            limits: st.epoch.limits,
            bank: child_delta.bank,
            completion,
            manifest: st.epoch.manifest.clone(),
            accounts: next_accounts.clone(),
            key_counts: child_delta.key_counts.clone(),
            baselines: head.baselines.clone(),
            path_proof: None,
            published_mono_ns: now_mono_ns,
            publish_ingress_high_seq: registry.current_ingress_seq(),
            revocation_epoch: snap.revocation_epoch,
        };

        let verified = match VerifiedPublication::verify(inputs) {
            Ok(v) => v,
            Err(err) => {
                st.epoch.invalidate(invalidation_for_pub_err(&err));
                return;
            }
        };
        let identity = match st.epoch.publish_verified(verified) {
            Ok(id) => id,
            Err(err) => {
                if !st.epoch.is_revoked() {
                    st.epoch.invalidate(invalidation_for_pub_err(&err));
                }
                return;
            }
        };

        st.bank_mgr.mark_published_bank(child_key);
        if let Some(ref mut head_mut) = st.published {
            head_mut.bank_key = child_key;
            head_mut.generation = identity.generation;
            head_mut.publication_id = identity.publication_id;
            head_mut.accounts = next_accounts;
        }
    }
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
