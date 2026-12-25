//! Dedicated local Unix `SOCK_STREAM` IPC server & client for LS-B (`LSBIPC02`, §2.2.2).
//!
//! Enforces peer UID, strict sequential `request_id`, exact frame sizing, pre-read baseline
//! raw budget accounting, and owner vs. reader session isolation.

use std::cell::Cell;
#[cfg(any(test, feature = "lsb-test-hooks"))]
use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "lsb-test-hooks"))]
use std::sync::{LazyLock, Mutex};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Weak,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use solana_shm_accounts::publication::codec::{
    decode_bank, decode_baseline_record, decode_coverage, decode_limits, decode_manifest_entry,
    decode_source, encode_bank, encode_baseline_record, encode_coverage, encode_manifest_entry,
    encode_source,
};
use solana_shm_accounts::publication::control::{
    decode_ipc_error_payload, encode_ipc_error_payload, ensure_private_dir, peer_effective_uid,
    read_ipc_frame, write_ipc_frame, IpcFrameHeader, PinAck,
};
use solana_shm_accounts::publication::identity::{
    encode_limits_bytes, BankRecord, BaselineBatchRecord, CoverageRecord, ManifestEntry,
    SourceRecord,
};
use solana_shm_accounts::publication::layout::{
    IpcOpcode, Limits, BANK_RECORD_LEN, BASELINE_STRIDE, COVERAGE_RECORD_LEN, FORMAT_MAJOR,
    IPC_ERROR_OPCODE, IPC_HEADER_LEN, IPC_MAGIC, LIMITS_RECORD_LEN, MANIFEST_STRIDE,
    SOURCE_RECORD_LEN,
};
use solana_shm_accounts::publication::{Invalidation, IpcErrorCode, PublicationError};

use crate::publication::access::{grant_consumer_access, open_private_dir, AccessTarget};
use crate::publication::budget::{BudgetTicket, FIXED_ENTRY_OVERHEAD_BYTES};
use crate::publication::registry::{
    set_socket_permissions, PublicationRegistry, RegisterManifest, RegistrationAck,
};

/// Submitted baseline batch payload decoded from `SubmitBaselineBatch` IPC frame (§2.2.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineBatch {
    pub ack_digest: [u8; 32],
    pub record: BaselineBatchRecord,
    pub raw_request: Vec<u8>,
    pub raw_response: Vec<u8>,
}

/// Result of `FinishBaseline` or `PollReady` (§2.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadyAck {
    pub coverage: CoverageRecord,
    pub first_generation: u64,
    pub publication_id: [u8; 32],
}

/// Result of `GetBankAnchor` (§2.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BankAnchorAck {
    pub bank: BankRecord,
    pub rooted_ingress_seq: u64,
}

/// Backend dispatch trait implemented by the LS-B producer (and registry-only harness in Commit 1).
pub trait IpcBackend: Send + Sync + 'static {
    fn registry(&self) -> &Arc<PublicationRegistry>;

    fn on_register_manifest(
        &self,
        session_id: u64,
        request: RegisterManifest,
    ) -> Result<RegistrationAck, (IpcErrorCode, String)> {
        let bundle = self
            .registry()
            .register_for_session(Some(session_id), request)
            .map_err(map_pub_err_to_ipc)?;
        Ok(bundle.ack)
    }

    fn on_submit_baseline(
        &self,
        _session_id: u64,
        _epoch: u64,
        _batch: BaselineBatch,
        _raw_ticket: BudgetTicket,
    ) -> Result<(u64, [u8; 32]), (IpcErrorCode, String)> {
        Err((
            IpcErrorCode::NotReady,
            "baseline handler not attached".to_owned(),
        ))
    }

    fn on_finish_baseline(
        &self,
        _session_id: u64,
        _epoch: u64,
        _ack_digest: [u8; 32],
        _batch_count: u32,
        _baseline_digest: [u8; 32],
    ) -> Result<ReadyAck, (IpcErrorCode, String)> {
        Err((
            IpcErrorCode::NotReady,
            "baseline handler not attached".to_owned(),
        ))
    }

    fn on_poll_ready(
        &self,
        _session_id: u64,
        _epoch: u64,
        _ack_digest: [u8; 32],
    ) -> Result<ReadyAck, (IpcErrorCode, String)> {
        Err((
            IpcErrorCode::NotReady,
            "baseline handler not attached".to_owned(),
        ))
    }

    fn on_get_bank_anchor(&self, _slot: u64) -> Result<BankAnchorAck, (IpcErrorCode, String)> {
        Err((
            IpcErrorCode::NotReady,
            "bank anchor not available".to_owned(),
        ))
    }

    fn on_owner_closed(&self, session_id: u64, reason: Invalidation, trigger: &'static str) {
        let _ = self
            .registry()
            .close_owner_session_with_cause(session_id, reason, trigger);
    }

    fn on_reader_disconnected(&self, session_id: u64) {
        self.registry().disconnect_reader_session(session_id);
    }
}

/// Minimal registry-only backend used when testing registration/IPC before producer wiring.
pub struct RegistryOnlyBackend {
    registry: Arc<PublicationRegistry>,
}

impl RegistryOnlyBackend {
    #[must_use]
    pub const fn new(registry: Arc<PublicationRegistry>) -> Self {
        Self { registry }
    }
}

impl IpcBackend for RegistryOnlyBackend {
    fn registry(&self) -> &Arc<PublicationRegistry> {
        &self.registry
    }
}

/// Local Unix `SOCK_STREAM` server serving all 9 LS-B IPC opcodes (§2.2.2).
/// Deterministic post-bind startup faults for N1-09 testing (compiled only under `test` or
/// `lsb-test-hooks`, scoped by exact socket path so parallel tests never interfere).
#[cfg(any(test, feature = "lsb-test-hooks"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcStartupFaultForTest {
    FailSetNonblocking,
    FailAcceptThreadSpawn,
    ReplacePathAndFailSetNonblocking,
}

#[cfg(any(test, feature = "lsb-test-hooks"))]
static IPC_STARTUP_FAULTS: LazyLock<Mutex<HashMap<PathBuf, IpcStartupFaultForTest>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Registers a one-shot post-bind startup fault for `socket_path` (N1-09 test hook).
#[cfg(any(test, feature = "lsb-test-hooks"))]
pub fn inject_ipc_startup_fault_for_test(socket_path: &Path, fault: IpcStartupFaultForTest) {
    if let Ok(mut map) = IPC_STARTUP_FAULTS.lock() {
        map.insert(socket_path.to_path_buf(), fault);
    }
}

#[cfg(any(test, feature = "lsb-test-hooks"))]
fn take_ipc_startup_fault_for_test(socket_path: &Path) -> Option<IpcStartupFaultForTest> {
    IPC_STARTUP_FAULTS
        .lock()
        .ok()
        .and_then(|mut map| map.remove(socket_path))
}

/// Removes `path` only when `lstat` confirms it is still a non-symlink Unix socket whose
/// `(st_dev, st_ino)` matches `expected_identity` captured immediately after `bind` (N1-09).
fn remove_socket_if_matching_identity(path: &Path, expected_identity: Option<(u64, u64)>) {
    let Some((expected_dev, expected_ino)) = expected_identity else {
        return;
    };
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return;
    }
    if meta.dev() == expected_dev && meta.ino() == expected_ino {
        let _ = fs::remove_file(path);
    }
}

/// RAII socket cleanup guard armed immediately after `UnixListener::bind` succeeds and disarmed
/// only once [`PublicationIpcServer`] is fully constructed and owned (N1-09).
struct BoundSocketCleanupGuard {
    socket_path: PathBuf,
    expected_identity: Option<(u64, u64)>,
    armed: bool,
}

impl BoundSocketCleanupGuard {
    const fn unarmed(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            expected_identity: None,
            armed: false,
        }
    }

    fn arm_after_bind(&mut self) {
        self.expected_identity = fs::symlink_metadata(&self.socket_path)
            .ok()
            .filter(|m| !m.file_type().is_symlink() && m.file_type().is_socket())
            .map(|m| (m.dev(), m.ino()));
        self.armed = true;
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BoundSocketCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        remove_socket_if_matching_identity(&self.socket_path, self.expected_identity);
    }
}

pub struct PublicationIpcServer {
    socket_path: PathBuf,
    socket_identity: Option<(u64, u64)>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

thread_local! {
    static IN_IPC_CONNECTION_THREAD: Cell<bool> = const { Cell::new(false) };
}

impl PublicationIpcServer {
    pub fn start(
        socket_path: PathBuf,
        backend: Weak<dyn IpcBackend>,
    ) -> Result<Self, PublicationError> {
        let consumer_uid = {
            let be = backend.upgrade().ok_or(PublicationError::SourceUnhealthy {
                reason: "IPC backend dropped before server start",
            })?;
            be.registry().consumer_uid()
        };
        if let Some(parent) = socket_path.parent() {
            ensure_private_dir(parent)?;
            // Ordering: `ensure_private_dir` unconditionally chmods 0700 (including on reused
            // directories across reloads), which rewrites the POSIX ACL mask. Grant access
            // strictly after `ensure_private_dir` via an `O_DIRECTORY | O_NOFOLLOW` descriptor.
            let parent_dir = open_private_dir(parent)?;
            grant_consumer_access(AccessTarget::Dir(&parent_dir), consumer_uid)?;
        }
        if let Ok(meta) = fs::symlink_metadata(&socket_path) {
            if meta.file_type().is_symlink() {
                return Err(PublicationError::UnsafePath {
                    reason: "control socket path is a symlink",
                });
            }
            return Err(PublicationError::UnsafePath {
                reason: "control socket path already exists",
            });
        }

        // Declare cleanup guard BEFORE `listener` so `listener` drops (closing its fd) before
        // `socket_guard` unlinks the path on any post-bind startup error (N1-09).
        let mut socket_guard = BoundSocketCleanupGuard::unarmed(socket_path.clone());
        let listener = UnixListener::bind(&socket_path)?;
        socket_guard.arm_after_bind();
        let socket_identity = socket_guard.expected_identity;

        set_socket_permissions(&socket_path, consumer_uid)?;

        #[cfg(any(test, feature = "lsb-test-hooks"))]
        let injected_fault = take_ipc_startup_fault_for_test(&socket_path);
        #[cfg(any(test, feature = "lsb-test-hooks"))]
        if matches!(
            injected_fault,
            Some(
                IpcStartupFaultForTest::FailSetNonblocking
                    | IpcStartupFaultForTest::ReplacePathAndFailSetNonblocking
            )
        ) {
            if matches!(
                injected_fault,
                Some(IpcStartupFaultForTest::ReplacePathAndFailSetNonblocking)
            ) {
                let _ = fs::remove_file(&socket_path);
                let _ = fs::write(&socket_path, b"different-inode-sentinel");
            }
            return Err(std::io::Error::other("injected set_nonblocking failure").into());
        }

        listener.set_nonblocking(true)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_clone = Arc::clone(&shutdown);
        let socket_path_for_thread = socket_path.clone();

        #[cfg(any(test, feature = "lsb-test-hooks"))]
        if matches!(
            injected_fault,
            Some(IpcStartupFaultForTest::FailAcceptThreadSpawn)
        ) {
            return Err(std::io::Error::other("injected accept thread spawn failure").into());
        }

        let accept_thread = thread::Builder::new()
            .name("solLsbIpcAccept".to_owned())
            .spawn(move || {
                let mut next_session_id: u64 = 1;
                let mut workers: Vec<JoinHandle<()>> = Vec::new();
                while !shutdown_clone.load(Ordering::Acquire) {
                    if backend.strong_count() == 0 {
                        break;
                    }
                    match listener.accept() {
                        Ok((stream, _addr)) => {
                            if backend.strong_count() == 0 {
                                break;
                            }
                            let session_id = next_session_id;
                            next_session_id = next_session_id.saturating_add(1);
                            let be = Weak::clone(&backend);
                            let sd = Arc::clone(&shutdown_clone);
                            if let Ok(handle) = thread::Builder::new()
                                .name(format!("solLsbIpc{session_id:03}"))
                                .spawn(move || {
                                    IN_IPC_CONNECTION_THREAD.with(|flag| flag.set(true));
                                    handle_connection(stream, session_id, be, sd);
                                    IN_IPC_CONNECTION_THREAD.with(|flag| flag.set(false));
                                })
                            {
                                workers.push(handle);
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(5));
                        }
                    }
                    workers.retain(|w| !w.is_finished());
                }
                for worker in workers {
                    let _ = worker.join();
                }
                remove_socket_if_matching_identity(&socket_path_for_thread, socket_identity);
            })?;

        let server = Self {
            socket_path,
            socket_identity,
            shutdown,
            accept_thread: Some(accept_thread),
        };
        socket_guard.disarm();
        Ok(server)
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let in_ipc_worker = IN_IPC_CONNECTION_THREAD.with(Cell::get);
        if !in_ipc_worker {
            if let Some(handle) = self.accept_thread.take() {
                if handle.thread().id() != thread::current().id() {
                    let _ = handle.join();
                }
            }
            remove_socket_if_matching_identity(&self.socket_path, self.socket_identity);
        }
    }
}

impl Drop for PublicationIpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionRole {
    Unassigned,
    Owner(u64),
    Reader { epoch: u64, ack_digest: [u8; 32] },
}

fn handle_connection(
    mut stream: UnixStream,
    session_id: u64,
    backend_weak: Weak<dyn IpcBackend>,
    shutdown: Arc<AtomicBool>,
) {
    // On macOS/BSD accepted streams inherit O_NONBLOCK from a nonblocking listener.
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let (configured_max_frame_bytes, expected_uid) = {
        let Some(backend) = backend_weak.upgrade() else {
            return;
        };
        let registry = backend.registry();
        (
            registry.configured_limits().control_frame_bytes,
            registry.consumer_uid(),
        )
    };
    let mut effective_max_frame_bytes = configured_max_frame_bytes;

    match peer_effective_uid(&stream) {
        Ok(uid) if uid == expected_uid => {}
        Ok(_) => {
            let payload = encode_ipc_error_payload(IpcErrorCode::PeerRejected, "peer uid mismatch");
            let _ = write_ipc_frame(
                &mut stream,
                IPC_ERROR_OPCODE,
                0,
                0,
                &payload,
                configured_max_frame_bytes,
            );
            return;
        }
        Err(_) => return,
    }

    let mut hello_done = false;
    let mut expected_req_id: u64 = 1;
    let mut role = SessionRole::Unassigned;

    while !shutdown.load(Ordering::Acquire) {
        // P1-10: continuously enforce the negotiated lower frame limit once bound to an epoch.
        let hdr = match read_header_idle_tolerant(&mut stream, effective_max_frame_bytes) {
            Ok(Some(h)) => h,
            Ok(None) => {
                if backend_weak.strong_count() == 0 {
                    break;
                }
                continue;
            }
            Err(PublicationError::UnsupportedFormat { .. }) => {
                if matches!(role, SessionRole::Owner(_)) {
                    if let Some(backend) = backend_weak.upgrade() {
                        backend.on_owner_closed(
                            session_id,
                            Invalidation::SourceGap,
                            "ipc_invalid_header_magic_or_version",
                        );
                    }
                }
                let _ = send_error(
                    &mut stream,
                    0,
                    0,
                    IpcErrorCode::UnsupportedFormat,
                    "invalid ipc header magic or version",
                    effective_max_frame_bytes,
                );
                break;
            }
            Err(PublicationError::InvalidLength { .. }) => {
                if matches!(role, SessionRole::Owner(_)) {
                    if let Some(backend) = backend_weak.upgrade() {
                        backend.on_owner_closed(
                            session_id,
                            Invalidation::SourceGap,
                            "ipc_frame_length_exceeds_limit",
                        );
                    }
                }
                let _ = send_error(
                    &mut stream,
                    0,
                    0,
                    IpcErrorCode::InvalidRequest,
                    "ipc frame length exceeds control_frame_bytes",
                    effective_max_frame_bytes,
                );
                break;
            }
            Err(_) => break,
        };

        let Some(backend) = backend_weak.upgrade() else {
            break;
        };
        let registry = backend.registry();

        if hdr.request_id != expected_req_id {
            if matches!(role, SessionRole::Owner(_)) {
                backend.on_owner_closed(
                    session_id,
                    Invalidation::SourceGap,
                    "ipc_request_id_out_of_order",
                );
            }
            let _ = send_error(
                &mut stream,
                hdr.request_id,
                hdr.coverage_epoch,
                IpcErrorCode::InvalidRequest,
                "request_id must increment strictly by 1 starting at 1",
                effective_max_frame_bytes,
            );
            break;
        }
        expected_req_id = match expected_req_id.checked_add(1) {
            Some(v) => v,
            None => break,
        };

        let Ok(opcode) = IpcOpcode::from_u16(hdr.opcode) else {
            if matches!(role, SessionRole::Owner(_)) {
                backend.on_owner_closed(session_id, Invalidation::SourceGap, "ipc_unknown_opcode");
            }
            let _ = send_error(
                &mut stream,
                hdr.request_id,
                hdr.coverage_epoch,
                IpcErrorCode::InvalidRequest,
                "unknown ipc opcode",
                effective_max_frame_bytes,
            );
            break;
        };

        let Ok(payload_len) = usize::try_from(hdr.payload_len) else {
            if matches!(role, SessionRole::Owner(_)) {
                backend.on_owner_closed(
                    session_id,
                    Invalidation::SourceGap,
                    "ipc_payload_length_overflow",
                );
            }
            let _ = send_error(
                &mut stream,
                hdr.request_id,
                hdr.coverage_epoch,
                IpcErrorCode::InvalidRequest,
                "payload length overflow",
                effective_max_frame_bytes,
            );
            break;
        };

        // Pre-read budget charge (P1-10):
        // - Unassigned connections MUST NOT consume an existing epoch's control budget or revoke
        //   an existing owner; they are bounded independently by `effective_max_frame_bytes` and
        //   the per-connection single in-flight request limit.
        // - SubmitBaselineBatch (owner-only) charges `baseline_raw_bytes` BEFORE reading body.
        // - Other owner requests charge the active epoch's 1 MiB control queue reserve.
        // - Reader requests are isolated from revoking the owner epoch.
        let mut baseline_raw_ticket: Option<BudgetTicket> = None;
        let mut control_tickets: Option<(BudgetTicket, BudgetTicket)> = None;

        if opcode == IpcOpcode::SubmitBaselineBatch {
            let Some(active) = registry.active_epoch() else {
                let _ = send_error(
                    &mut stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::CoverageChanged,
                    "no active epoch for SubmitBaselineBatch",
                    effective_max_frame_bytes,
                );
                break;
            };
            if !matches!(role, SessionRole::Owner(ep) if ep == active.coverage_epoch)
                || hdr.coverage_epoch != active.coverage_epoch
            {
                let _ = send_error(
                    &mut stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "SubmitBaselineBatch requires active owner session and matching epoch",
                    effective_max_frame_bytes,
                );
                break;
            }
            let raw_charge = hdr.payload_len.saturating_add(FIXED_ENTRY_OVERHEAD_BYTES);
            match active.budgets.baseline_raw_bytes.reserve(raw_charge) {
                Ok(t) => baseline_raw_ticket = Some(t),
                Err(_) => {
                    active.invalidate_with_cause(
                        Invalidation::ResourceLimit,
                        "ipc_baseline_raw_bytes_budget_exhausted",
                    );
                    let _ = send_error(
                        &mut stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        IpcErrorCode::ResourceLimit,
                        "baseline_raw_bytes budget exhausted before reading frame",
                        effective_max_frame_bytes,
                    );
                    break;
                }
            }
        } else if let SessionRole::Owner(owner_ep) = role {
            if let Some(active) = registry.active_epoch() {
                if active.coverage_epoch == owner_ep {
                    let ctrl_bytes = hdr
                        .payload_len
                        .saturating_add(IPC_HEADER_LEN as u64)
                        .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES);
                    let job_res = active.budgets.control_queue_jobs.reserve(1);
                    let byte_res = active.budgets.control_queue_bytes.reserve(ctrl_bytes);
                    match (job_res, byte_res) {
                        (Ok(jt), Ok(bt)) => control_tickets = Some((jt, bt)),
                        _ => {
                            active.invalidate_with_cause(
                                Invalidation::ResourceLimit,
                                "ipc_owner_control_queue_budget_exhausted",
                            );
                            let _ = send_error(
                                &mut stream,
                                hdr.request_id,
                                hdr.coverage_epoch,
                                IpcErrorCode::ResourceLimit,
                                "control queue budget exhausted",
                                effective_max_frame_bytes,
                            );
                            break;
                        }
                    }
                }
            }
        } else {
            // Unassigned or Reader connection: enforce an isolated per-connection control cap
            // without touching the owner epoch's budget or revoking the owner (P1-10).
            let ctrl_bytes = hdr
                .payload_len
                .saturating_add(IPC_HEADER_LEN as u64)
                .saturating_add(FIXED_ENTRY_OVERHEAD_BYTES);
            if ctrl_bytes > crate::publication::budget::FIXED_CONTROL_QUEUE_BYTES {
                let _ = send_error(
                    &mut stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::ResourceLimit,
                    "unregistered or reader control request exceeds control queue budget",
                    effective_max_frame_bytes,
                );
                break;
            }
        }

        // Exact-length payload read (fails closed on EOF / short read / timeout).
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 && stream.read_exact(&mut payload).is_err() {
            if matches!(role, SessionRole::Owner(_)) {
                backend.on_owner_closed(
                    session_id,
                    Invalidation::SourceChanged,
                    "ipc_payload_read_failed",
                );
            }
            break;
        }

        let keep_open = dispatch_request(
            &mut stream,
            session_id,
            &backend,
            &mut hello_done,
            &mut role,
            &mut effective_max_frame_bytes,
            hdr,
            payload,
            baseline_raw_ticket,
        );
        drop(control_tickets);
        if !keep_open {
            break;
        }
    }

    if let Some(backend) = backend_weak.upgrade() {
        match role {
            SessionRole::Owner(_) => {
                backend.on_owner_closed(
                    session_id,
                    Invalidation::SourceChanged,
                    "ipc_owner_connection_disconnected",
                );
            }
            SessionRole::Reader { .. } => {
                backend.on_reader_disconnected(session_id);
            }
            SessionRole::Unassigned => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_request(
    stream: &mut UnixStream,
    session_id: u64,
    backend: &Arc<dyn IpcBackend>,
    hello_done: &mut bool,
    role: &mut SessionRole,
    effective_max_frame_bytes: &mut u64,
    hdr: IpcFrameHeader,
    payload: Vec<u8>,
    baseline_raw_ticket: Option<BudgetTicket>,
) -> bool {
    let max_frame_bytes = *effective_max_frame_bytes;
    let registry = backend.registry();
    let Ok(opcode) = IpcOpcode::from_u16(hdr.opcode) else {
        return false;
    };

    match opcode {
        IpcOpcode::Hello => {
            if !payload.is_empty() || hdr.coverage_epoch != 0 {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "Hello requires empty payload and epoch=0",
                    max_frame_bytes,
                );
                return false;
            }
            *hello_done = true;
            let mut out = Vec::with_capacity(SOURCE_RECORD_LEN + LIMITS_RECORD_LEN);
            out.extend_from_slice(&encode_source(registry.source()));
            out.extend_from_slice(&encode_limits_bytes(&registry.configured_limits()));
            write_ipc_frame(
                stream,
                IpcOpcode::Hello.ack_code(),
                hdr.request_id,
                0,
                &out,
                max_frame_bytes,
            )
            .is_ok()
        }

        IpcOpcode::RegisterManifest => {
            if !*hello_done {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "Hello required before RegisterManifest",
                    max_frame_bytes,
                );
                return false;
            }
            if *role != SessionRole::Unassigned {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::SessionBusy,
                    "connection already assigned a session role",
                    max_frame_bytes,
                );
                return true;
            }
            let req = match decode_register_manifest_payload(hdr.request_id, &payload) {
                Ok(r) => r,
                Err((code, msg)) => {
                    let _ = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        code,
                        &msg,
                        max_frame_bytes,
                    );
                    return false;
                }
            };
            match backend.on_register_manifest(session_id, req) {
                Ok(ack) => {
                    let epoch = ack.coverage.coverage_epoch;
                    *role = SessionRole::Owner(epoch);
                    // P1-10: continuously enforce the negotiated lower frame limit for this session.
                    *effective_max_frame_bytes = ack.limits.control_frame_bytes;
                    let resp = encode_register_ack_payload(&ack);
                    write_ipc_frame(
                        stream,
                        IpcOpcode::RegisterManifest.ack_code(),
                        hdr.request_id,
                        epoch,
                        &resp,
                        *effective_max_frame_bytes,
                    )
                    .is_ok()
                }
                Err((code, msg)) => {
                    let _ = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        code,
                        &msg,
                        max_frame_bytes,
                    );
                    code == IpcErrorCode::SessionBusy
                }
            }
        }

        IpcOpcode::SubmitBaselineBatch => {
            let Some(ticket) = baseline_raw_ticket else {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "missing baseline budget ticket",
                    max_frame_bytes,
                );
                return false;
            };
            let Some(active) = registry.active_epoch() else {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::CoverageChanged,
                    "no active epoch for SubmitBaselineBatch",
                    max_frame_bytes,
                );
                return false;
            };
            // Charge peak copy buffer while `payload` and extracted `raw_request`/`raw_response`
            // are simultaneously live, then drop `payload` before refunding scratch (P1-07).
            let batch = match decode_submit_baseline_payload_charged(payload, &active) {
                Ok(b) => b,
                Err((code, msg)) => {
                    let inv = if code == IpcErrorCode::ResourceLimit {
                        Invalidation::ResourceLimit
                    } else {
                        Invalidation::SourceGap
                    };
                    if matches!(*role, SessionRole::Owner(_)) {
                        backend.on_owner_closed(
                            session_id,
                            inv,
                            "ipc_submit_baseline_decode_failed",
                        );
                    }
                    let _ = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        code,
                        &msg,
                        max_frame_bytes,
                    );
                    return false;
                }
            };
            match backend.on_submit_baseline(session_id, hdr.coverage_epoch, batch, ticket) {
                Ok((batch_id, resp_sha)) => {
                    let mut out = [0u8; 40];
                    out[0..8].copy_from_slice(&batch_id.to_le_bytes());
                    out[8..40].copy_from_slice(&resp_sha);
                    write_ipc_frame(
                        stream,
                        IpcOpcode::SubmitBaselineBatch.ack_code(),
                        hdr.request_id,
                        hdr.coverage_epoch,
                        &out,
                        max_frame_bytes,
                    )
                    .is_ok()
                }
                Err((code, msg)) => {
                    let _ = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        code,
                        &msg,
                        max_frame_bytes,
                    );
                    false
                }
            }
        }

        IpcOpcode::FinishBaseline => {
            if !matches!(*role, SessionRole::Owner(ep) if ep == hdr.coverage_epoch) {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "FinishBaseline requires active owner session",
                    max_frame_bytes,
                );
                return false;
            }
            let FinishBaselinePayload {
                ack_digest,
                batch_count,
                baseline_digest,
            } = match decode_finish_baseline_payload(&payload) {
                Ok(v) => v,
                Err((code, msg)) => {
                    backend.on_owner_closed(
                        session_id,
                        Invalidation::SourceGap,
                        "ipc_finish_baseline_decode_failed",
                    );
                    let _ = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        code,
                        &msg,
                        max_frame_bytes,
                    );
                    return false;
                }
            };
            match backend.on_finish_baseline(
                session_id,
                hdr.coverage_epoch,
                ack_digest,
                batch_count,
                baseline_digest,
            ) {
                Ok(ready) => {
                    let out = encode_ready_ack_payload(&ready);
                    write_ipc_frame(
                        stream,
                        IpcOpcode::FinishBaseline.ack_code(),
                        hdr.request_id,
                        hdr.coverage_epoch,
                        &out,
                        max_frame_bytes,
                    )
                    .is_ok()
                }
                Err((code, msg)) => {
                    let ok = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        code,
                        &msg,
                        max_frame_bytes,
                    )
                    .is_ok();
                    ok && code == IpcErrorCode::NotReady
                }
            }
        }

        IpcOpcode::PollReady => {
            if !matches!(*role, SessionRole::Owner(ep) if ep == hdr.coverage_epoch) {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "PollReady requires active owner session",
                    max_frame_bytes,
                );
                return false;
            }
            if payload.len() != 32 {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "PollReady payload must be 32 bytes",
                    max_frame_bytes,
                );
                return false;
            }
            let mut ack_digest = [0u8; 32];
            ack_digest.copy_from_slice(&payload);
            match backend.on_poll_ready(session_id, hdr.coverage_epoch, ack_digest) {
                Ok(ready) => {
                    let out = encode_ready_ack_payload(&ready);
                    write_ipc_frame(
                        stream,
                        IpcOpcode::PollReady.ack_code(),
                        hdr.request_id,
                        hdr.coverage_epoch,
                        &out,
                        max_frame_bytes,
                    )
                    .is_ok()
                }
                Err((code, msg)) => {
                    let ok = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        code,
                        &msg,
                        max_frame_bytes,
                    )
                    .is_ok();
                    ok && code == IpcErrorCode::NotReady
                }
            }
        }

        IpcOpcode::Pin => {
            if !*hello_done {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "Hello required before Pin",
                    max_frame_bytes,
                );
                return false;
            }
            if payload.len() != 72 {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "Pin payload must be 72 bytes",
                    max_frame_bytes,
                );
                return false;
            }
            let mut src_digest = [0u8; 32];
            src_digest.copy_from_slice(&payload[0..32]);
            let gen_num = u64::from_le_bytes([
                payload[32],
                payload[33],
                payload[34],
                payload[35],
                payload[36],
                payload[37],
                payload[38],
                payload[39],
            ]);
            let mut pub_id = [0u8; 32];
            pub_id.copy_from_slice(&payload[40..72]);

            let Some(active) = registry.active_epoch() else {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::NotReady,
                    "no active coverage epoch",
                    max_frame_bytes,
                );
                return true;
            };
            if hdr.coverage_epoch != active.coverage_epoch {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::CoverageChanged,
                    "coverage epoch mismatch",
                    max_frame_bytes,
                );
                return true;
            }
            // P1-10: if this connection is already bound to a specific epoch/ACK, reject cross-epoch reuse.
            match *role {
                SessionRole::Owner(ep) if ep != active.coverage_epoch => {
                    let _ = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        IpcErrorCode::CoverageChanged,
                        "owner session epoch mismatch on Pin",
                        max_frame_bytes,
                    );
                    return true;
                }
                SessionRole::Reader { epoch, ack_digest }
                    if epoch != active.coverage_epoch
                        || ack_digest != active.coverage.ack_digest =>
                {
                    let _ = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        IpcErrorCode::CoverageChanged,
                        "reader session bound to a different owner-approved epoch",
                        max_frame_bytes,
                    );
                    return true;
                }
                _ => {}
            }
            match active.pin_generation(session_id, &src_digest, gen_num, &pub_id) {
                Ok(ack) => {
                    if *role == SessionRole::Unassigned {
                        *role = SessionRole::Reader {
                            epoch: active.coverage_epoch,
                            ack_digest: active.coverage.ack_digest,
                        };
                    }
                    // P1-10: enforce this epoch's negotiated frame limit on reader sessions too.
                    *effective_max_frame_bytes = active.limits.control_frame_bytes;
                    let mut out = [0u8; 56];
                    out[0..8].copy_from_slice(&ack.pin_id.to_le_bytes());
                    out[8..16].copy_from_slice(&ack.generation.to_le_bytes());
                    out[16..24].copy_from_slice(&ack.file_len.to_le_bytes());
                    out[24..56].copy_from_slice(&ack.publication_id);
                    write_ipc_frame(
                        stream,
                        IpcOpcode::Pin.ack_code(),
                        hdr.request_id,
                        hdr.coverage_epoch,
                        &out,
                        *effective_max_frame_bytes,
                    )
                    .is_ok()
                }
                Err(err) => {
                    let (code, msg) = map_pub_err_to_ipc(err);
                    send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        code,
                        &msg,
                        max_frame_bytes,
                    )
                    .is_ok()
                }
            }
        }

        IpcOpcode::ReleasePin => {
            if !*hello_done {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "Hello required before ReleasePin",
                    max_frame_bytes,
                );
                return false;
            }
            if payload.len() != 8 {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "ReleasePin payload must be 8 bytes",
                    max_frame_bytes,
                );
                return false;
            }
            let pin_id = u64::from_le_bytes([
                payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6],
                payload[7],
            ]);
            let Some(active) = registry.active_epoch() else {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::CoverageChanged,
                    "no active coverage epoch",
                    max_frame_bytes,
                );
                return true;
            };
            // P1-10: ReleasePin must validate coverage_epoch matches both active epoch and session role.
            if hdr.coverage_epoch != active.coverage_epoch {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::CoverageChanged,
                    "ReleasePin coverage_epoch mismatch",
                    max_frame_bytes,
                );
                return true;
            }
            let session_epoch_matches = match *role {
                SessionRole::Owner(ep) => ep == hdr.coverage_epoch,
                SessionRole::Reader { epoch, ack_digest } => {
                    epoch == hdr.coverage_epoch && ack_digest == active.coverage.ack_digest
                }
                SessionRole::Unassigned => false,
            };
            if !session_epoch_matches {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::CoverageChanged,
                    "ReleasePin session not bound to requested epoch",
                    max_frame_bytes,
                );
                return true;
            }
            match active.release_pin(session_id, pin_id) {
                Ok(()) => write_ipc_frame(
                    stream,
                    IpcOpcode::ReleasePin.ack_code(),
                    hdr.request_id,
                    hdr.coverage_epoch,
                    &[],
                    max_frame_bytes,
                )
                .is_ok(),
                Err(err) => {
                    let (code, msg) = map_pub_err_to_ipc(err);
                    send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        code,
                        &msg,
                        max_frame_bytes,
                    )
                    .is_ok()
                }
            }
        }

        IpcOpcode::Close => {
            if !payload.is_empty() {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "Close requires empty payload",
                    max_frame_bytes,
                );
                return false;
            }
            match *role {
                SessionRole::Owner(_) => {
                    // Revoke owner epoch BEFORE sending Close ACK (§2.2.2).
                    backend.on_owner_closed(
                        session_id,
                        Invalidation::SourceChanged,
                        "ipc_owner_explicit_close",
                    );
                    *role = SessionRole::Unassigned;
                }
                SessionRole::Reader { .. } => {
                    backend.on_reader_disconnected(session_id);
                    *role = SessionRole::Unassigned;
                }
                SessionRole::Unassigned => {}
            }
            let _ = write_ipc_frame(
                stream,
                IpcOpcode::Close.ack_code(),
                hdr.request_id,
                hdr.coverage_epoch,
                &[],
                max_frame_bytes,
            );
            false
        }

        IpcOpcode::GetBankAnchor => {
            if !*hello_done {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "Hello required before GetBankAnchor",
                    max_frame_bytes,
                );
                return false;
            }
            if payload.len() != 8 {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::InvalidRequest,
                    "GetBankAnchor payload must be 8 bytes",
                    max_frame_bytes,
                );
                return false;
            }
            // P1-10: GetBankAnchor must validate coverage_epoch against active epoch and session role.
            let Some(active) = registry.active_epoch() else {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::CoverageChanged,
                    "no active coverage epoch for GetBankAnchor",
                    max_frame_bytes,
                );
                return true;
            };
            if hdr.coverage_epoch == 0 || hdr.coverage_epoch != active.coverage_epoch {
                let _ = send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    IpcErrorCode::CoverageChanged,
                    "GetBankAnchor coverage_epoch mismatch",
                    max_frame_bytes,
                );
                return true;
            }
            match *role {
                SessionRole::Owner(ep) if ep != hdr.coverage_epoch => {
                    let _ = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        IpcErrorCode::CoverageChanged,
                        "GetBankAnchor owner epoch mismatch",
                        max_frame_bytes,
                    );
                    return true;
                }
                SessionRole::Reader { epoch, .. } if epoch != hdr.coverage_epoch => {
                    let _ = send_error(
                        stream,
                        hdr.request_id,
                        hdr.coverage_epoch,
                        IpcErrorCode::CoverageChanged,
                        "GetBankAnchor reader epoch mismatch",
                        max_frame_bytes,
                    );
                    return true;
                }
                _ => {}
            }
            let slot = u64::from_le_bytes([
                payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6],
                payload[7],
            ]);
            match backend.on_get_bank_anchor(slot) {
                Ok(anchor) => {
                    let mut out = Vec::with_capacity(BANK_RECORD_LEN + 8);
                    out.extend_from_slice(&encode_bank(&anchor.bank));
                    out.extend_from_slice(&anchor.rooted_ingress_seq.to_le_bytes());
                    write_ipc_frame(
                        stream,
                        IpcOpcode::GetBankAnchor.ack_code(),
                        hdr.request_id,
                        hdr.coverage_epoch,
                        &out,
                        max_frame_bytes,
                    )
                    .is_ok()
                }
                Err((code, msg)) => send_error(
                    stream,
                    hdr.request_id,
                    hdr.coverage_epoch,
                    code,
                    &msg,
                    max_frame_bytes,
                )
                .is_ok(),
            }
        }
    }
}

fn read_header_idle_tolerant(
    stream: &mut UnixStream,
    max_frame_bytes: u64,
) -> Result<Option<IpcFrameHeader>, PublicationError> {
    let mut hdr_buf = [0u8; IPC_HEADER_LEN];
    let first_read = match stream.read(&mut hdr_buf[..1]) {
        Ok(0) => {
            return Err(PublicationError::Io(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "peer closed ipc stream",
            )));
        }
        Ok(n) => n,
        Err(err) if err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::TimedOut => {
            return Ok(None);
        }
        Err(err) => return Err(PublicationError::Io(err)),
    };
    if first_read < IPC_HEADER_LEN {
        stream.read_exact(&mut hdr_buf[first_read..])?;
    }
    let header = IpcFrameHeader::decode(&hdr_buf, max_frame_bytes)?;
    Ok(Some(header))
}

fn send_error(
    stream: &mut UnixStream,
    request_id: u64,
    coverage_epoch: u64,
    code: IpcErrorCode,
    detail: &str,
    max_frame_bytes: u64,
) -> Result<(), PublicationError> {
    let payload = encode_ipc_error_payload(code, detail);
    write_ipc_frame(
        stream,
        IPC_ERROR_OPCODE,
        request_id,
        coverage_epoch,
        &payload,
        max_frame_bytes,
    )
}

pub(crate) const fn invalidation_for_pub_err(err: &PublicationError) -> Invalidation {
    match err {
        PublicationError::ResourceLimit { .. } | PublicationError::ArithmeticOverflow { .. } => {
            Invalidation::ResourceLimit
        }
        PublicationError::Io(_) | PublicationError::UnsafePath { .. } => Invalidation::IoFailure,
        PublicationError::Revoked { reason, .. } => *reason,
        PublicationError::SourceMismatch => Invalidation::SourceChanged,
        PublicationError::EpochMismatch { .. } | PublicationError::ManifestMismatch => {
            Invalidation::CoverageChanged
        }
        PublicationError::SourceUnhealthy { .. } => Invalidation::SourceUnhealthy,
        _ => Invalidation::SourceConflict,
    }
}

pub(crate) fn map_pub_err_to_ipc(err: PublicationError) -> (IpcErrorCode, String) {
    let code = match &err {
        PublicationError::UnsupportedFormat { .. } | PublicationError::UnsupportedSchema { .. } => {
            IpcErrorCode::UnsupportedFormat
        }
        PublicationError::PeerRejected { .. } => IpcErrorCode::PeerRejected,
        PublicationError::SessionBusy => IpcErrorCode::SessionBusy,
        PublicationError::NotReady { .. } => IpcErrorCode::NotReady,
        PublicationError::PublicationGone { .. } => IpcErrorCode::PublicationGone,
        PublicationError::UnknownPin { .. } => IpcErrorCode::UnknownPin,
        PublicationError::SourceMismatch => IpcErrorCode::SourceChanged,
        PublicationError::EpochMismatch { .. } | PublicationError::ManifestMismatch => {
            IpcErrorCode::CoverageChanged
        }
        PublicationError::ResourceLimit { .. } => IpcErrorCode::ResourceLimit,
        PublicationError::Revoked { reason, .. } => IpcErrorCode::from(*reason),
        PublicationError::Io(_) | PublicationError::UnsafePath { .. } => IpcErrorCode::IoFailure,
        PublicationError::SourceUnhealthy { .. } => IpcErrorCode::SourceUnhealthy,
        PublicationError::SnapshotStale { .. } => IpcErrorCode::SnapshotStale,
        PublicationError::PublicationIdMismatch | PublicationError::GenerationMismatch { .. } => {
            IpcErrorCode::InvalidPublication
        }
        _ => IpcErrorCode::InvalidRequest,
    };
    (code, err.to_string())
}

fn decode_register_manifest_payload(
    request_id: u64,
    payload: &[u8],
) -> Result<RegisterManifest, (IpcErrorCode, String)> {
    // 32 (expected_source_digest) + 8 (previous_epoch) + 128 (Limits) + 4 (N) + 4 (reserved) = 176
    const PREFIX_LEN: usize = 32 + 8 + LIMITS_RECORD_LEN + 4 + 4;
    if payload.len() < PREFIX_LEN {
        return Err((
            IpcErrorCode::InvalidRequest,
            "RegisterManifest payload truncated".to_owned(),
        ));
    }
    let mut expected_source_digest = [0u8; 32];
    expected_source_digest.copy_from_slice(&payload[0..32]);
    let previous_epoch = u64::from_le_bytes([
        payload[32],
        payload[33],
        payload[34],
        payload[35],
        payload[36],
        payload[37],
        payload[38],
        payload[39],
    ]);
    let requested_limits =
        decode_limits(&payload[40..40 + LIMITS_RECORD_LEN]).map_err(map_pub_err_to_ipc)?;
    let n = u32::from_le_bytes([payload[168], payload[169], payload[170], payload[171]]);
    let reserved = u32::from_le_bytes([payload[172], payload[173], payload[174], payload[175]]);
    if reserved != 0 {
        return Err((
            IpcErrorCode::InvalidRequest,
            "RegisterManifest reserved field must be zero".to_owned(),
        ));
    }
    let expected_len = PREFIX_LEN
        .checked_add((n as usize).saturating_mul(MANIFEST_STRIDE))
        .ok_or_else(|| {
            (
                IpcErrorCode::InvalidRequest,
                "RegisterManifest length overflow".to_owned(),
            )
        })?;
    if payload.len() != expected_len {
        return Err((
            IpcErrorCode::InvalidRequest,
            "RegisterManifest payload has unexpected trailing or missing bytes".to_owned(),
        ));
    }
    let mut manifest = Vec::with_capacity(n as usize);
    for i in 0..(n as usize) {
        let start = PREFIX_LEN + i * MANIFEST_STRIDE;
        let entry = decode_manifest_entry(&payload[start..start + MANIFEST_STRIDE])
            .map_err(map_pub_err_to_ipc)?;
        manifest.push(entry);
    }
    Ok(RegisterManifest {
        request_id,
        expected_source_digest,
        previous_epoch,
        requested_limits,
        manifest,
    })
}

fn encode_register_ack_payload(ack: &RegistrationAck) -> Vec<u8> {
    let total = SOURCE_RECORD_LEN
        + LIMITS_RECORD_LEN
        + COVERAGE_RECORD_LEN
        + ack.manifest.len() * MANIFEST_STRIDE;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&encode_source(&ack.source));
    out.extend_from_slice(&encode_limits_bytes(&ack.limits));
    out.extend_from_slice(&encode_coverage(&ack.coverage));
    for entry in &ack.manifest {
        out.extend_from_slice(&encode_manifest_entry(entry));
    }
    out
}

fn decode_submit_baseline_payload_charged(
    payload: Vec<u8>,
    active: &crate::publication::registry::ActiveEpoch,
) -> Result<BaselineBatch, (IpcErrorCode, String)> {
    const FIXED_PREFIX: usize = 32 + BASELINE_STRIDE;
    if payload.len() < FIXED_PREFIX + 16 {
        return Err((
            IpcErrorCode::InvalidRequest,
            "SubmitBaselineBatch payload truncated".to_owned(),
        ));
    }
    let mut ack_digest = [0u8; 32];
    ack_digest.copy_from_slice(&payload[0..32]);
    let record =
        decode_baseline_record(&payload[32..32 + BASELINE_STRIDE]).map_err(map_pub_err_to_ipc)?;
    if record.request_offset != 0 || record.response_offset != 0 {
        return Err((
            IpcErrorCode::InvalidRequest,
            "SubmitBaselineBatch Baseline128 offsets must be zero".to_owned(),
        ));
    }
    let (req_range, cursor) = parse_framed_range(&payload, FIXED_PREFIX)?;
    let (resp_range, next) = parse_framed_range(&payload, cursor)?;
    if next != payload.len() {
        return Err((
            IpcErrorCode::InvalidRequest,
            "SubmitBaselineBatch trailing bytes rejected".to_owned(),
        ));
    }

    // Reserve scratch for the extracted copy while the outer `payload` buffer is still live (P1-07).
    let copy_bytes = ((req_range.end - req_range.start) as u64)
        .checked_add((resp_range.end - resp_range.start) as u64)
        .and_then(|v| v.checked_add(FIXED_ENTRY_OVERHEAD_BYTES * 2))
        .ok_or_else(|| {
            (
                IpcErrorCode::ResourceLimit,
                "baseline copy scratch overflow".to_owned(),
            )
        })?;
    let copy_scratch = active
        .budgets
        .publisher_scratch_bytes
        .reserve(copy_bytes)
        .map_err(|_| {
            active.invalidate_with_cause(
                Invalidation::ResourceLimit,
                "ipc_baseline_copy_scratch_exhausted",
            );
            (
                IpcErrorCode::ResourceLimit,
                "publisher_scratch_bytes exhausted while extracting SubmitBaselineBatch".to_owned(),
            )
        })?;

    let raw_request = payload[req_range].to_vec();
    let raw_response = payload[resp_range].to_vec();
    // Free outer `payload` BEFORE dropping `copy_scratch` so peak memory is never undercounted.
    drop(payload);
    drop(copy_scratch);

    Ok(BaselineBatch {
        ack_digest,
        record,
        raw_request,
        raw_response,
    })
}

fn parse_framed_range(
    buf: &[u8],
    offset: usize,
) -> Result<(std::ops::Range<usize>, usize), (IpcErrorCode, String)> {
    let end_len = offset.checked_add(8).ok_or_else(|| {
        (
            IpcErrorCode::InvalidRequest,
            "framed length offset overflow".to_owned(),
        )
    })?;
    if end_len > buf.len() {
        return Err((
            IpcErrorCode::InvalidRequest,
            "framed bytes truncated".to_owned(),
        ));
    }
    let len = u64::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
        buf[offset + 4],
        buf[offset + 5],
        buf[offset + 6],
        buf[offset + 7],
    ]);
    let len_usize = usize::try_from(len).map_err(|_| {
        (
            IpcErrorCode::InvalidRequest,
            "framed byte length overflow".to_owned(),
        )
    })?;
    let end_data = end_len.checked_add(len_usize).ok_or_else(|| {
        (
            IpcErrorCode::InvalidRequest,
            "framed data end overflow".to_owned(),
        )
    })?;
    if end_data > buf.len() {
        return Err((
            IpcErrorCode::InvalidRequest,
            "framed bytes exceed payload".to_owned(),
        ));
    }
    Ok((end_len..end_data, end_data))
}

/// Decoded `FinishBaseline` request payload.
struct FinishBaselinePayload {
    ack_digest: [u8; 32],
    batch_count: u32,
    baseline_digest: [u8; 32],
}

fn decode_finish_baseline_payload(
    payload: &[u8],
) -> Result<FinishBaselinePayload, (IpcErrorCode, String)> {
    // ack_digest[32] || B(u32) || reserved(u32=0) || baseline_digest[32] = 72 bytes
    if payload.len() != 72 {
        return Err((
            IpcErrorCode::InvalidRequest,
            "FinishBaseline payload must be 72 bytes".to_owned(),
        ));
    }
    let mut ack_digest = [0u8; 32];
    ack_digest.copy_from_slice(&payload[0..32]);
    let batch_count = u32::from_le_bytes([payload[32], payload[33], payload[34], payload[35]]);
    let reserved = u32::from_le_bytes([payload[36], payload[37], payload[38], payload[39]]);
    if reserved != 0 {
        return Err((
            IpcErrorCode::InvalidRequest,
            "FinishBaseline reserved field must be zero".to_owned(),
        ));
    }
    let mut baseline_digest = [0u8; 32];
    baseline_digest.copy_from_slice(&payload[40..72]);
    Ok(FinishBaselinePayload {
        ack_digest,
        batch_count,
        baseline_digest,
    })
}

fn encode_ready_ack_payload(ack: &ReadyAck) -> Vec<u8> {
    let mut out = Vec::with_capacity(COVERAGE_RECORD_LEN + 8 + 32);
    out.extend_from_slice(&encode_coverage(&ack.coverage));
    out.extend_from_slice(&ack.first_generation.to_le_bytes());
    out.extend_from_slice(&ack.publication_id);
    out
}

/// Client helper for all 9 local LS-B IPC opcodes (§2.2.2).
pub struct IpcControlClient {
    stream: UnixStream,
    max_frame_bytes: u64,
    next_request_id: u64,
}

impl IpcControlClient {
    pub fn connect(socket_path: &Path, timeout: Duration) -> Result<Self, PublicationError> {
        let meta = fs::symlink_metadata(socket_path)?;
        if meta.file_type().is_symlink() {
            return Err(PublicationError::UnsafePath {
                reason: "control socket path is a symlink",
            });
        }
        let stream = UnixStream::connect(socket_path)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(Self {
            stream,
            max_frame_bytes: Limits::hard_limits().control_frame_bytes,
            next_request_id: 1,
        })
    }

    pub fn hello(&mut self) -> Result<(SourceRecord, Limits), (IpcErrorCode, String)> {
        let (hdr, resp) = self.exchange(IpcOpcode::Hello, 0, &[])?;
        if hdr.opcode != IpcOpcode::Hello.ack_code()
            || resp.len() != SOURCE_RECORD_LEN + LIMITS_RECORD_LEN
        {
            return Err((IpcErrorCode::InvalidRequest, "invalid Hello ACK".to_owned()));
        }
        let source = decode_source(&resp[..SOURCE_RECORD_LEN]).map_err(map_pub_err_to_ipc)?;
        let limits = decode_limits(&resp[SOURCE_RECORD_LEN..]).map_err(map_pub_err_to_ipc)?;
        self.max_frame_bytes = limits.control_frame_bytes;
        Ok((source, limits))
    }

    pub fn register_manifest(
        &mut self,
        expected_source_digest: [u8; 32],
        previous_epoch: u64,
        requested_limits: Limits,
        manifest: &[ManifestEntry],
    ) -> Result<RegistrationAck, (IpcErrorCode, String)> {
        let n = u32::try_from(manifest.len()).map_err(|_| {
            (
                IpcErrorCode::InvalidRequest,
                "manifest length overflow".to_owned(),
            )
        })?;
        let mut payload = Vec::with_capacity(176 + manifest.len() * MANIFEST_STRIDE);
        payload.extend_from_slice(&expected_source_digest);
        payload.extend_from_slice(&previous_epoch.to_le_bytes());
        payload.extend_from_slice(&encode_limits_bytes(&requested_limits));
        payload.extend_from_slice(&n.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        for entry in manifest {
            payload.extend_from_slice(&encode_manifest_entry(entry));
        }
        let (hdr, resp) = self.exchange(IpcOpcode::RegisterManifest, 0, &payload)?;
        if hdr.opcode != IpcOpcode::RegisterManifest.ack_code() {
            return Err((
                IpcErrorCode::InvalidRequest,
                "unexpected RegisterManifest ACK opcode".to_owned(),
            ));
        }
        let fixed = SOURCE_RECORD_LEN + LIMITS_RECORD_LEN + COVERAGE_RECORD_LEN;
        if resp.len() < fixed {
            return Err((
                IpcErrorCode::InvalidRequest,
                "RegisterManifest ACK truncated".to_owned(),
            ));
        }
        let source = decode_source(&resp[0..SOURCE_RECORD_LEN]).map_err(map_pub_err_to_ipc)?;
        let limits = decode_limits(&resp[SOURCE_RECORD_LEN..SOURCE_RECORD_LEN + LIMITS_RECORD_LEN])
            .map_err(map_pub_err_to_ipc)?;
        let coverage = decode_coverage(&resp[SOURCE_RECORD_LEN + LIMITS_RECORD_LEN..fixed])
            .map_err(map_pub_err_to_ipc)?;
        let rem = &resp[fixed..];
        if rem.len() != (coverage.key_count as usize) * MANIFEST_STRIDE {
            return Err((
                IpcErrorCode::InvalidRequest,
                "RegisterManifest ACK manifest size mismatch".to_owned(),
            ));
        }
        let mut out_manifest = Vec::with_capacity(coverage.key_count as usize);
        for i in 0..(coverage.key_count as usize) {
            let start = i * MANIFEST_STRIDE;
            out_manifest.push(
                decode_manifest_entry(&rem[start..start + MANIFEST_STRIDE])
                    .map_err(map_pub_err_to_ipc)?,
            );
        }
        self.max_frame_bytes = limits.control_frame_bytes;
        Ok(RegistrationAck {
            source,
            limits,
            coverage,
            manifest: out_manifest,
        })
    }

    pub fn submit_baseline_batch(
        &mut self,
        coverage_epoch: u64,
        batch: &BaselineBatch,
    ) -> Result<(u64, [u8; 32]), (IpcErrorCode, String)> {
        let mut payload = Vec::with_capacity(
            32 + BASELINE_STRIDE + 16 + batch.raw_request.len() + batch.raw_response.len(),
        );
        payload.extend_from_slice(&batch.ack_digest);
        payload.extend_from_slice(&encode_baseline_record(&batch.record));
        payload.extend_from_slice(&(batch.raw_request.len() as u64).to_le_bytes());
        payload.extend_from_slice(&batch.raw_request);
        payload.extend_from_slice(&(batch.raw_response.len() as u64).to_le_bytes());
        payload.extend_from_slice(&batch.raw_response);
        let (hdr, resp) =
            self.exchange(IpcOpcode::SubmitBaselineBatch, coverage_epoch, &payload)?;
        if hdr.opcode != IpcOpcode::SubmitBaselineBatch.ack_code() || resp.len() != 40 {
            return Err((
                IpcErrorCode::InvalidRequest,
                "invalid SubmitBaselineBatch ACK".to_owned(),
            ));
        }
        let batch_id = u64::from_le_bytes([
            resp[0], resp[1], resp[2], resp[3], resp[4], resp[5], resp[6], resp[7],
        ]);
        let mut sha = [0u8; 32];
        sha.copy_from_slice(&resp[8..40]);
        Ok((batch_id, sha))
    }

    pub fn finish_baseline(
        &mut self,
        coverage_epoch: u64,
        ack_digest: [u8; 32],
        batch_count: u32,
        baseline_digest: [u8; 32],
    ) -> Result<ReadyAck, (IpcErrorCode, String)> {
        let mut payload = [0u8; 72];
        payload[0..32].copy_from_slice(&ack_digest);
        payload[32..36].copy_from_slice(&batch_count.to_le_bytes());
        payload[40..72].copy_from_slice(&baseline_digest);
        let (hdr, resp) = self.exchange(IpcOpcode::FinishBaseline, coverage_epoch, &payload)?;
        if hdr.opcode != IpcOpcode::FinishBaseline.ack_code() {
            return Err((
                IpcErrorCode::InvalidRequest,
                "invalid FinishBaseline ACK opcode".to_owned(),
            ));
        }
        decode_ready_ack_payload(&resp)
    }

    pub fn poll_ready(
        &mut self,
        coverage_epoch: u64,
        ack_digest: [u8; 32],
    ) -> Result<ReadyAck, (IpcErrorCode, String)> {
        let (hdr, resp) = self.exchange(IpcOpcode::PollReady, coverage_epoch, &ack_digest)?;
        if hdr.opcode != IpcOpcode::PollReady.ack_code() {
            return Err((
                IpcErrorCode::InvalidRequest,
                "invalid PollReady ACK opcode".to_owned(),
            ));
        }
        decode_ready_ack_payload(&resp)
    }

    pub fn get_bank_anchor(
        &mut self,
        coverage_epoch: u64,
        slot: u64,
    ) -> Result<BankAnchorAck, (IpcErrorCode, String)> {
        let (hdr, resp) = self.exchange(
            IpcOpcode::GetBankAnchor,
            coverage_epoch,
            &slot.to_le_bytes(),
        )?;
        if hdr.opcode != IpcOpcode::GetBankAnchor.ack_code() || resp.len() != BANK_RECORD_LEN + 8 {
            return Err((
                IpcErrorCode::InvalidRequest,
                "invalid GetBankAnchor ACK".to_owned(),
            ));
        }
        let bank = decode_bank(&resp[..BANK_RECORD_LEN], false).map_err(map_pub_err_to_ipc)?;
        let rooted_ingress_seq = u64::from_le_bytes([
            resp[BANK_RECORD_LEN],
            resp[BANK_RECORD_LEN + 1],
            resp[BANK_RECORD_LEN + 2],
            resp[BANK_RECORD_LEN + 3],
            resp[BANK_RECORD_LEN + 4],
            resp[BANK_RECORD_LEN + 5],
            resp[BANK_RECORD_LEN + 6],
            resp[BANK_RECORD_LEN + 7],
        ]);
        Ok(BankAnchorAck {
            bank,
            rooted_ingress_seq,
        })
    }

    pub fn pin(
        &mut self,
        coverage_epoch: u64,
        source_digest: [u8; 32],
        generation: u64,
        expected_publication_id: [u8; 32],
    ) -> Result<PinAck, (IpcErrorCode, String)> {
        let mut payload = [0u8; 72];
        payload[0..32].copy_from_slice(&source_digest);
        payload[32..40].copy_from_slice(&generation.to_le_bytes());
        payload[40..72].copy_from_slice(&expected_publication_id);
        let (hdr, resp) = self.exchange(IpcOpcode::Pin, coverage_epoch, &payload)?;
        if hdr.opcode != IpcOpcode::Pin.ack_code() || resp.len() != 56 {
            return Err((IpcErrorCode::InvalidRequest, "invalid Pin ACK".to_owned()));
        }
        let pin_id = u64::from_le_bytes([
            resp[0], resp[1], resp[2], resp[3], resp[4], resp[5], resp[6], resp[7],
        ]);
        let ack_gen = u64::from_le_bytes([
            resp[8], resp[9], resp[10], resp[11], resp[12], resp[13], resp[14], resp[15],
        ]);
        let file_len = u64::from_le_bytes([
            resp[16], resp[17], resp[18], resp[19], resp[20], resp[21], resp[22], resp[23],
        ]);
        let mut publication_id = [0u8; 32];
        publication_id.copy_from_slice(&resp[24..56]);
        Ok(PinAck {
            pin_id,
            generation: ack_gen,
            file_len,
            publication_id,
        })
    }

    pub fn release_pin(
        &mut self,
        coverage_epoch: u64,
        pin_id: u64,
    ) -> Result<(), (IpcErrorCode, String)> {
        let (hdr, resp) =
            self.exchange(IpcOpcode::ReleasePin, coverage_epoch, &pin_id.to_le_bytes())?;
        if hdr.opcode != IpcOpcode::ReleasePin.ack_code() || !resp.is_empty() {
            return Err((
                IpcErrorCode::InvalidRequest,
                "invalid ReleasePin ACK".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn close(&mut self, coverage_epoch: u64) -> Result<(), (IpcErrorCode, String)> {
        let (hdr, resp) = self.exchange(IpcOpcode::Close, coverage_epoch, &[])?;
        if hdr.opcode != IpcOpcode::Close.ack_code() || !resp.is_empty() {
            return Err((IpcErrorCode::InvalidRequest, "invalid Close ACK".to_owned()));
        }
        Ok(())
    }

    /// Sends a raw custom frame header + payload (useful for negative protocol tests).
    pub fn send_raw_frame(
        &mut self,
        header: &IpcFrameHeader,
        payload: &[u8],
    ) -> Result<(IpcFrameHeader, Vec<u8>), PublicationError> {
        use std::io::Write as _;
        self.stream.write_all(&header.encode())?;
        if !payload.is_empty() {
            self.stream.write_all(payload)?;
        }
        self.stream.flush()?;
        read_ipc_frame(&mut self.stream, self.max_frame_bytes)
    }

    fn exchange(
        &mut self,
        opcode: IpcOpcode,
        coverage_epoch: u64,
        payload: &[u8],
    ) -> Result<(IpcFrameHeader, Vec<u8>), (IpcErrorCode, String)> {
        let req_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        write_ipc_frame(
            &mut self.stream,
            opcode.as_u16(),
            req_id,
            coverage_epoch,
            payload,
            self.max_frame_bytes,
        )
        .map_err(map_pub_err_to_ipc)?;
        let (hdr, resp) =
            read_ipc_frame(&mut self.stream, self.max_frame_bytes).map_err(map_pub_err_to_ipc)?;
        if hdr.opcode == IPC_ERROR_OPCODE {
            return Err(decode_ipc_error_payload(&resp).map_err(map_pub_err_to_ipc)?);
        }
        if hdr.request_id != req_id {
            return Err((
                IpcErrorCode::InvalidRequest,
                "mismatched response request_id".to_owned(),
            ));
        }
        Ok((hdr, resp))
    }
}

fn decode_ready_ack_payload(resp: &[u8]) -> Result<ReadyAck, (IpcErrorCode, String)> {
    if resp.len() != COVERAGE_RECORD_LEN + 40 {
        return Err((
            IpcErrorCode::InvalidRequest,
            "invalid Ready ACK payload length".to_owned(),
        ));
    }
    let coverage = decode_coverage(&resp[..COVERAGE_RECORD_LEN]).map_err(map_pub_err_to_ipc)?;
    let first_generation = u64::from_le_bytes([
        resp[COVERAGE_RECORD_LEN],
        resp[COVERAGE_RECORD_LEN + 1],
        resp[COVERAGE_RECORD_LEN + 2],
        resp[COVERAGE_RECORD_LEN + 3],
        resp[COVERAGE_RECORD_LEN + 4],
        resp[COVERAGE_RECORD_LEN + 5],
        resp[COVERAGE_RECORD_LEN + 6],
        resp[COVERAGE_RECORD_LEN + 7],
    ]);
    let mut publication_id = [0u8; 32];
    publication_id.copy_from_slice(&resp[COVERAGE_RECORD_LEN + 8..COVERAGE_RECORD_LEN + 40]);
    Ok(ReadyAck {
        coverage,
        first_generation,
        publication_id,
    })
}

/// Builds a valid IPC header helper for protocol testing.
#[must_use]
pub const fn make_ipc_header(
    opcode: u16,
    request_id: u64,
    payload_len: u64,
    coverage_epoch: u64,
) -> IpcFrameHeader {
    IpcFrameHeader {
        magic: IPC_MAGIC,
        major: FORMAT_MAJOR,
        opcode,
        flags: 0,
        request_id,
        payload_len,
        coverage_epoch,
    }
}
