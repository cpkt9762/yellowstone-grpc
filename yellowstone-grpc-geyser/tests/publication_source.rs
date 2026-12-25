//! LS-B U2 V2 integration test suite (§4.3).
//!
//! Covers all 25 frozen V2 test cases against the real Yellowstone plugin producer, U1 codec/reader,
//! local Unix IPC, block reconstruction, legacy SHM v1, and CONFIRMED B projections.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Barrier,
};
use std::time::Duration;

use agave_geyser_plugin_interface::geyser_plugin_interface::{
    GeyserPlugin, ReplicaAccountInfoV3, ReplicaAccountInfoVersions,
};
use arc_swap::ArcSwap;
use base64::Engine as _;
use prost_types::Timestamp;
use solana_pubkey::Pubkey;
use solana_shm_accounts::layout::ShmConfig;
use solana_shm_accounts::publication::codec::{
    compute_baselines_digest, compute_manifest_digest, encode_source, PublicationCodec,
};
use solana_shm_accounts::publication::control::{
    current_euid, format_coverage_dir_name, format_generation_file_name, format_source_dir_name,
    monotonic_now_ns, ControlRegionReader,
};
use solana_shm_accounts::publication::identity::{
    domain_hash, raw_sha256, BaselineBatchRecord, ManifestEntry, OwnedBaselineBatch, SourceRecord,
};
use solana_shm_accounts::publication::layout::{
    AccountSourceKind, AccountState, CompletionKind, ControlState, IpcOpcode, Limits,
    PresencePolicy, SourceClass, ACCOUNT_FLAG_RAW_TOMBSTONE, BANK_FLAG_FOOTER_PRESENT,
    BANK_FLAG_FOOTER_REQUIRED, BANK_FLAG_PARENT_ID_PRESENT, CLOCK_SYSVAR_KEY, FORMAT_MAJOR,
    FORMAT_MINOR, SYSVAR_OWNER,
};
use solana_shm_accounts::publication::{
    FrozenAccountRef, Invalidation, IpcErrorCode, LsManifest, PublicationClient,
    PublicationClientConfig, PublicationError, SnapshotError,
};
use solana_shm_accounts::writer::ShmWriter;
use yellowstone_grpc_geyser::block_reconstruction::block_machine::{
    BlockMachineStorage, MUST_HAVE_SYSVAR_ACCOUNTS,
};
use yellowstone_grpc_geyser::grpc::GrpcService;
use yellowstone_grpc_geyser::history_session::HistorySession;
use yellowstone_grpc_geyser::order_stream::{BankGroup, OrderSession};
use yellowstone_grpc_geyser::plugin::entry::Plugin;
use yellowstone_grpc_geyser::plugin::message::{
    Message, MessageAccount, MessageAccountInfo, MessageBlockMeta, MessageSlot, SlotStatus,
};
use yellowstone_grpc_geyser::plugin::shm::ShmSubscriptionState;
use yellowstone_grpc_geyser::publication::budget::ExtraBudgetCaps;
use yellowstone_grpc_geyser::publication::protocol::make_ipc_header;
use yellowstone_grpc_geyser::publication::{
    hash_block_footer_proto, hash_block_meta_fields, BankMeta, BaselineBatch, BorrowedAccount,
    IpcControlClient, OwnedAccount, ProducerTimingConfig, PublicationProducer,
    PublicationRegistryConfig, PublicationTimingRecord, ReconstructionReceipt, RegisterManifest,
    RegistrationAck,
};
use yellowstone_grpc_geyser::tracked_history::HistoryRegistry;
use yellowstone_grpc_proto::prelude::*;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestDir {
    root: PathBuf,
    sock_path: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        // Relative base under <Y-LS>/target/test-data/publication-v2 keeps Unix socket paths
        // strictly under macOS's 104-byte sun_path limit while never using /tmp.
        let rel_base = PathBuf::from("../target/test-data/publication-v2");
        fs::create_dir_all(&rel_base).expect("create test-data base dir");
        let dir_name = format!("u2-{tag}-{pid}-{id}");
        let root = rel_base.join(&dir_name);
        if root.exists() {
            let _ = fs::remove_dir_all(&root);
        }
        fs::create_dir_all(&root).expect("create per-test dir");
        let sock_path = rel_base.join(format!("s-{pid}-{id}.sock"));
        let _ = fs::remove_file(&sock_path);
        Self { root, sock_path }
    }

    fn data_root(&self) -> PathBuf {
        self.root.join("shm")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.sock_path);
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn alpenglow_clock_key() -> [u8; 32] {
    Pubkey::find_program_address(&[b"alpenclock"], &agave_feature_set::alpenglow::id())
        .0
        .to_bytes()
}

const fn make_source(seed: u8) -> SourceRecord {
    SourceRecord {
        major: FORMAT_MAJOR,
        minor: FORMAT_MINOR,
        flags: 0,
        source_uuid: [seed; 16],
        os_boot_id: [0x08; 16],
        genesis_hash: [0x09; 32],
        validator_identity: [0x0a; 32],
        validator_git: [0x0b; 20],
        plugin_git: [0x0c; 20],
        build_manifest_hash: [0x0d; 32],
        runtime_profile_hash: [0u8; 32],
        deployment_binding_hash: [0x0f; 32],
        source_start_mono_ns: 1,
    }
}

fn clock_data(slot: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(40);
    out.extend_from_slice(&slot.to_le_bytes());
    out.extend_from_slice(&0i64.to_le_bytes());
    out.extend_from_slice(&1u64.to_le_bytes());
    out.extend_from_slice(&1u64.to_le_bytes());
    out.extend_from_slice(&(slot as i64).to_le_bytes());
    out
}

fn sorted_manifest(entries: &mut [ManifestEntry]) {
    entries.sort_by_key(|e| e.key);
}

fn standard_manifest() -> Vec<ManifestEntry> {
    let mut entries = vec![
        ManifestEntry {
            key: [0x01; 32],
            roles: 1,
            max_data_len: 1024,
            presence_policy: PresencePolicy::MustPresent,
            source_class: SourceClass::AmmState,
        },
        ManifestEntry {
            key: [0x04; 32],
            roles: 32,
            max_data_len: 1024,
            presence_policy: PresencePolicy::AllowProvenAbsent,
            source_class: SourceClass::ExternalDependency,
        },
        ManifestEntry {
            key: CLOCK_SYSVAR_KEY,
            roles: 1 << 13,
            max_data_len: 40,
            presence_policy: PresencePolicy::MustPresent,
            source_class: SourceClass::ProgramAndRuntime,
        },
    ];
    sorted_manifest(&mut entries);
    entries
}

fn start_producer(
    td: &TestDir,
    seed: u8,
    limits: Limits,
    extra_caps: ExtraBudgetCaps,
    timing: ProducerTimingConfig,
    with_socket: bool,
) -> Arc<PublicationProducer> {
    let cfg = PublicationRegistryConfig {
        data_root: td.data_root(),
        consumer_uid: current_euid(),
        source: make_source(seed),
        configured_limits: limits,
        extra_caps,
    };
    PublicationProducer::start(cfg, with_socket.then(|| td.sock_path.clone()), timing)
        .expect("start publication producer")
}

fn register_epoch(
    producer: &PublicationProducer,
    manifest: Vec<ManifestEntry>,
    previous_epoch: u64,
    limits: Limits,
) -> RegistrationAck {
    producer
        .register(RegisterManifest {
            request_id: previous_epoch + 1,
            expected_source_digest: producer.registry().source_digest(),
            previous_epoch,
            requested_limits: limits,
            manifest,
        })
        .expect("register manifest")
}

#[allow(clippy::too_many_arguments)]
fn commit_account(
    producer: &PublicationProducer,
    slot: u64,
    bank_id: u64,
    key: [u8; 32],
    owner: [u8; 32],
    lamports: u64,
    executable: bool,
    rent_epoch: u64,
    data: &[u8],
    write_version: u64,
    signature: Option<[u8; 64]>,
    mono_ns: u64,
) -> Result<(), PublicationError> {
    let borrowed = BorrowedAccount {
        slot,
        bank_id,
        key,
        owner,
        lamports,
        executable,
        rent_epoch,
        data,
        write_version,
        signature,
        callback_mono_ns: mono_ns,
    };
    let ingress = producer.admit_account(borrowed)?;
    if let Some(seq) = ingress.ingress_seq() {
        let owned = OwnedAccount::from_borrowed(borrowed, seq)?;
        ingress.commit(owned)?;
    }
    Ok(())
}

fn feed_four_sysvars(producer: &PublicationProducer, slot: u64, bank_id: u64, mono_ns: u64) {
    let clk = clock_data(slot);
    for (i, pk) in MUST_HAVE_SYSVAR_ACCOUNTS.iter().enumerate() {
        let key = pk.to_bytes();
        let data: &[u8] = if key == CLOCK_SYSVAR_KEY {
            &clk
        } else {
            &[1u8; 8]
        };
        commit_account(
            producer,
            slot,
            bank_id,
            key,
            SYSVAR_OWNER,
            1,
            false,
            0,
            data,
            slot * 10 + i as u64,
            None,
            mono_ns + i as u64,
        )
        .expect("commit sysvar");
    }
}

type ExtraAccountSpec<'a> = (
    [u8; 32],
    [u8; 32],
    u64,
    bool,
    u64,
    &'a [u8],
    u64,
    Option<[u8; 64]>,
);

#[allow(clippy::too_many_arguments)]
fn feed_bank_events_without_receipt(
    producer: &PublicationProducer,
    slot: u64,
    bank_id: u64,
    parent_slot: u64,
    last_bh: [u8; 32],
    parent_bh: [u8; 32],
    extra_accounts: &[ExtraAccountSpec<'_>],
    tx_count: u64,
    entries_count: u64,
    mono_ns: u64,
) -> ReconstructionReceipt {
    producer
        .on_created_bank(slot, bank_id, Some(parent_slot), mono_ns)
        .expect("created bank");
    feed_four_sysvars(producer, slot, bank_id, mono_ns + 10);
    for (idx, &(k, owner, lamports, exec, rent, data, wv, sig)) in extra_accounts.iter().enumerate()
    {
        commit_account(
            producer,
            slot,
            bank_id,
            k,
            owner,
            lamports,
            exec,
            rent,
            data,
            wv,
            sig,
            mono_ns + 20 + idx as u64,
        )
        .expect("commit extra account");
    }
    for t in 0..tx_count {
        let mut sig = [0u8; 64];
        sig[0..8].copy_from_slice(&slot.to_le_bytes());
        sig[8..16].copy_from_slice(&t.to_le_bytes());
        producer
            .on_transaction(slot, bank_id, t, sig, false, false, mono_ns + 100 + t)
            .expect("tx");
    }
    if entries_count > 0 {
        for e in 0..entries_count {
            let (start_tx, exec_tx) = if e == 0 { (0, tx_count) } else { (tx_count, 0) };
            producer
                .on_entry(
                    slot,
                    bank_id,
                    e,
                    start_tx,
                    exec_tx,
                    1,
                    [e as u8; 32],
                    mono_ns + 200 + e,
                )
                .expect("entry");
        }
    }
    let meta = BankMeta {
        slot,
        bank_id,
        parent_slot,
        last_blockhash: last_bh,
        parent_last_blockhash: parent_bh,
        executed_transaction_count: tx_count,
        entries_count,
        callback_mono_ns: mono_ns + 300,
    };
    producer.close_accounts(meta).expect("close_accounts");
    producer
        .on_processed(slot, bank_id, Some(parent_slot), mono_ns + 310)
        .expect("processed");
    ReconstructionReceipt {
        slot,
        bank_id,
        parent_slot,
        sysvar_mask: 0x0f,
        footer_required: false,
        footer_present: false,
        tx_count,
        entry_count: entries_count,
        blockmeta_digest: hash_block_meta_fields(
            slot,
            bank_id,
            parent_slot,
            last_bh,
            parent_bh,
            tx_count,
            entries_count,
        ),
        footer_digest: [0u8; 32],
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_bank_events(
    producer: &PublicationProducer,
    slot: u64,
    bank_id: u64,
    parent_slot: u64,
    last_bh: [u8; 32],
    parent_bh: [u8; 32],
    extra_accounts: &[ExtraAccountSpec<'_>],
    tx_count: u64,
    entries_count: u64,
    rooted: bool,
    mono_ns: u64,
) {
    let receipt = feed_bank_events_without_receipt(
        producer,
        slot,
        bank_id,
        parent_slot,
        last_bh,
        parent_bh,
        extra_accounts,
        tx_count,
        entries_count,
        mono_ns,
    );
    producer.on_reconstructed(receipt).expect("reconstructed");
    if rooted {
        producer
            .on_rooted(slot, bank_id, Some(parent_slot), mono_ns + 320)
            .expect("rooted");
    }
    producer.flush().expect("flush");
}

type RpcAccountSpec = ([u8; 32], u64, bool, u64, Vec<u8>);

#[allow(clippy::too_many_arguments)]
fn make_rpc_baseline_batch(
    ack_digest: [u8; 32],
    batch_id: u64,
    context_slot: u64,
    resolved_bank_id: u64,
    min_context_slot: u64,
    first_key_index: u32,
    entries: &[ManifestEntry],
    values: &[Option<RpcAccountSpec>],
) -> BaselineBatch {
    let key_strs: Vec<String> = entries
        .iter()
        .map(|e| bs58::encode(e.key).into_string())
        .collect();
    let req_json = serde_json::json!({
        "id": batch_id + 1,
        "jsonrpc": "2.0",
        "method": "getMultipleAccounts",
        "params": [
            key_strs,
            {
                "commitment": "finalized",
                "encoding": "base64",
                "minContextSlot": min_context_slot
            }
        ]
    });
    let val_json: Vec<serde_json::Value> = values
        .iter()
        .map(|v| match v {
            None => serde_json::Value::Null,
            Some((owner, lamports, executable, rent_epoch, data)) => {
                let b64 = base64::engine::general_purpose::STANDARD.encode(data);
                serde_json::json!({
                    "data": [b64, "base64"],
                    "executable": executable,
                    "lamports": lamports,
                    "owner": bs58::encode(owner).into_string(),
                    "rentEpoch": rent_epoch,
                    "space": data.len()
                })
            }
        })
        .collect();
    let resp_json = serde_json::json!({
        "id": batch_id + 1,
        "jsonrpc": "2.0",
        "result": {
            "context": { "slot": context_slot },
            "value": val_json
        }
    });
    let raw_request = serde_json::to_vec(&req_json).expect("serialize req");
    let raw_response = serde_json::to_vec(&resp_json).expect("serialize resp");
    let record = BaselineBatchRecord {
        batch_id,
        context_slot,
        resolved_bank_id,
        first_key_index,
        key_count: entries.len() as u32,
        request_offset: 0,
        request_len: raw_request.len() as u64,
        response_offset: 0,
        response_len: raw_response.len() as u64,
        request_sha256: raw_sha256(&raw_request),
        response_sha256: raw_sha256(&raw_response),
    };
    BaselineBatch {
        ack_digest,
        record,
        raw_request,
        raw_response,
    }
}

fn now_ns() -> u64 {
    // Anchor synthetic callback timestamps 1ms in the past so small positive test offsets
    // (+10_000..+60_000ns) never outpace the worker's real CLOCK_MONOTONIC seal timestamp.
    monotonic_now_ns()
        .expect("read monotonic clock")
        .saturating_sub(1_000_000)
}

/// Helper: registers `standard_manifest`, completes rooted banks 98 -> 99 -> 100, submits
/// baseline batches at 98/99, and finishes baseline to produce Ready generation 1 at slot 100.
fn bootstrap_ready_at_slot_100(
    producer: &PublicationProducer,
    limits: Limits,
) -> (RegistrationAck, Vec<ManifestEntry>) {
    producer.observe_callback(97);
    let manifest = standard_manifest();
    let ack = register_epoch(producer, manifest.clone(), 0, limits);
    assert_eq!(ack.coverage.activation_slot_exclusive, 97);
    let t0 = now_ns();

    // Bank 98 (parent 97 <= S)
    complete_bank_events(
        producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    // Bank 99 updates [0x01; 32]
    complete_bank_events(
        producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            42,
            true,
            9,
            &[0x00, 0x01, 0xfe],
            11,
            None,
        )],
        0,
        0,
        true,
        t0 + 10_000,
    );
    // Bank 100 updates only Clock (via feed_four_sysvars)
    complete_bank_events(
        producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 20_000,
    );

    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        98,
        98,
        98,
        0,
        &manifest[0..1],
        &[Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd]))],
    );
    let b1 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        1,
        99,
        99,
        98,
        1,
        &manifest[1..2],
        &[None],
    );
    let b2 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        2,
        99,
        99,
        98,
        2,
        &manifest[2..3],
        &[Some((SYSVAR_OWNER, 1, false, 0, clock_data(99)))],
    );

    let owned_batches = vec![
        OwnedBaselineBatch {
            record: b0.record,
            raw_request: b0.raw_request.clone(),
            raw_response: b0.raw_response.clone(),
        },
        OwnedBaselineBatch {
            record: b1.record,
            raw_request: b1.raw_request.clone(),
            raw_response: b1.raw_response.clone(),
        },
        OwnedBaselineBatch {
            record: b2.record,
            raw_request: b2.raw_request.clone(),
            raw_response: b2.raw_response.clone(),
        },
    ];
    let baseline_digest = compute_baselines_digest(&owned_batches).expect("baseline digest");

    producer.submit_baseline(b0).expect("submit b0");
    producer.submit_baseline(b1).expect("submit b1");
    producer.submit_baseline(b2).expect("submit b2");

    let ready = producer
        .finish_baseline_checked(ack.coverage.ack_digest, 3, baseline_digest)
        .expect("finish baseline");
    assert_eq!(ready.first_generation, 1);
    assert_eq!(ready.coverage.anchor_slot, 100);
    (ack, manifest)
}

fn read_generation_page(
    producer: &PublicationProducer,
    epoch: u64,
    generation: u64,
) -> solana_shm_accounts::publication::ValidatedPage {
    let dir = producer
        .registry()
        .data_root()
        .join(format_source_dir_name(
            &producer.registry().source().source_uuid,
        ))
        .join(format_coverage_dir_name(epoch));
    let raw =
        fs::read(dir.join(format_generation_file_name(generation))).expect("read generation file");
    PublicationCodec::decode(&raw).expect("decode valid generation page")
}

// ===========================================================================
// 25 Frozen V2 Tests (§4.3)
// ===========================================================================

#[test]
fn manifest_registration_linearizes_with_inflight_callbacks() {
    let td = TestDir::new("lin");
    let producer = start_producer(
        &td,
        1,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    producer.observe_callback(99);

    let entered = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let prod_cb = Arc::clone(&producer);
    let e_cb = Arc::clone(&entered);
    let r_cb = Arc::clone(&resume);

    let handle = std::thread::spawn(move || {
        // Callback enters slot 100 before registration, pauses before returning.
        prod_cb.observe_callback(100);
        e_cb.wait();
        r_cb.wait();
        commit_account(
            &prod_cb,
            100,
            100,
            [0x01; 32],
            [0x02; 32],
            50,
            false,
            0,
            &[9, 9],
            1,
            None,
            1000,
        )
        .expect("pre-activation callback must be ignored cleanly");
    });

    entered.wait();
    let ack = register_epoch(&producer, standard_manifest(), 0, Limits::hard_limits());
    assert!(
        ack.coverage.activation_slot_exclusive >= 100,
        "in-flight callback at slot 100 must be excluded by activation watermark S"
    );
    resume.wait();
    handle.join().expect("callback thread");
    producer.flush().expect("flush");

    // Slot 100 must NOT be tracked as pending/completed; slot 101 must be captured cleanly.
    let st100 = producer
        .query_bank_status((100, 100))
        .expect("query 100")
        .expect("active epoch");
    assert!(!st100.target_completed);
    assert_eq!(st100.pending_count, 0);

    complete_bank_events(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[],
        0,
        0,
        true,
        now_ns(),
    );
    let st101 = producer
        .query_bank_status((101, 101))
        .expect("query 101")
        .expect("active epoch");
    assert!(st101.target_completed);
}

#[test]
fn ordinary_grpc_subscription_cannot_replace_ls_manifest() {
    let td = TestDir::new("grpc-iso");
    let producer = start_producer(
        &td,
        2,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let manifest = standard_manifest();
    let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
    let expected_digest = compute_manifest_digest(&manifest).expect("manifest digest");

    // Trigger real legacy gRPC SHM subscription replacement with completely different accounts.
    let other_key = [0xee; 32];
    let other_pk = Pubkey::new_from_array(other_key);
    let shm_v1_path = td.root.join("legacy-iso-v1.shm");
    let writer = ShmWriter::create(&ShmConfig {
        shm_path: shm_v1_path.to_string_lossy().into_owned(),
        accounts: vec![other_key],
        capacities: vec![64],
    })
    .expect("create v1 shm");
    writer.set_ready();
    drop(writer);

    let legacy_shm = ArcSwap::from_pointee(ShmSubscriptionState::empty());
    let req = SubscribeRequest {
        accounts: HashMap::from([(
            "other".to_owned(),
            SubscribeRequestFilterAccounts {
                account: vec![other_pk.to_string()],
                ..Default::default()
            },
        )]),
        ..Default::default()
    };
    GrpcService::maybe_update_shm_subscription(
        &req,
        &legacy_shm,
        Some(shm_v1_path.to_str().expect("utf8 shm path")),
    );
    assert!(legacy_shm.load().accounts.contains(&other_key));

    // LS manifest, epoch, and digest must remain completely untouched.
    let active = producer.active_epoch().expect("active epoch");
    assert_eq!(active.coverage_epoch, ack.coverage.coverage_epoch);
    assert_eq!(active.coverage.manifest_digest, expected_digest);
    assert_eq!(active.manifest, manifest);
    assert!(active.lookup_key(&[0xee; 32]).is_none());
}

#[test]
fn owner_rejected_ls_account_is_captured_without_changing_legacy() {
    let td = TestDir::new("owner-rej");
    let rejected_owner = Pubkey::new_from_array([0xaa; 32]);
    let target_key = [0x01; 32];
    let shm_v1_path = td.root.join("legacy-v1.shm");

    // Create a legacy SHM v1 file containing target_key so we can prove owner-rejected
    // accounts are STILL dropped by legacy SHM while captured by LS.
    let writer = ShmWriter::create(&ShmConfig {
        shm_path: shm_v1_path.to_string_lossy().into_owned(),
        accounts: vec![target_key],
        capacities: vec![64],
    })
    .expect("create legacy shm v1");
    writer.set_ready();
    drop(writer);

    let grpc_sock = td.root.join("grpc-or.sock");
    let cfg_path = td.root.join("plugin.json");
    let cfg_json = serde_json::json!({
        "libpath": "/unused.so",
        "grpc": {
            "address": format!("unix://{}", grpc_sock.display()),
            "channel_capacity": "128",
            "filters": {
                "accounts": {
                    "owner_reject": [rejected_owner.to_string()]
                }
            }
        },
        "shm": {
            "shm_path": shm_v1_path.to_string_lossy()
        },
        "publication": {
            "enabled": true,
            "control_socket": td.sock_path.to_string_lossy(),
            "data_root": td.data_root().to_string_lossy(),
            "consumer_uid": current_euid(),
            "node_binding": {
                "genesis_hash": bs58::encode([0x09; 32]).into_string(),
                "validator_identity": bs58::encode([0x0a; 32]).into_string(),
                "validator_git": "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
                "build_manifest_hash": "0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d",
                "deployment_binding_hash": "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f"
            }
        }
    });
    fs::write(
        &cfg_path,
        serde_json::to_vec(&cfg_json).expect("serialize plugin config"),
    )
    .expect("write plugin config");

    let mut plugin = Plugin::default();
    plugin
        .on_load(cfg_path.to_str().expect("utf8 cfg path"), false)
        .expect("load plugin");

    // Subscribe legacy SHM to target_key.
    let legacy_shm_state = plugin.shm_state().expect("shm_state");
    let shm_writer = ShmWriter::open(shm_v1_path.to_str().expect("shm path")).expect("open v1");
    legacy_shm_state.store(Arc::new(ShmSubscriptionState {
        accounts: HashSet::from([target_key]),
        writer: Some(shm_writer),
    }));

    let producer = plugin.publication().expect("publication enabled");
    let manifest = standard_manifest();
    let _ack = register_epoch(&producer, manifest, 0, Limits::hard_limits());

    // Deliver account owned by `rejected_owner` via real GeyserPlugin callback.
    let payload = [0xde, 0xad, 0xbe, 0xef];
    let info = ReplicaAccountInfoV3 {
        pubkey: &target_key,
        lamports: 777,
        owner: rejected_owner.as_ref(),
        executable: false,
        rent_epoch: 5,
        data: &payload,
        write_version: 42,
        txn: None,
    };
    plugin
        .update_account_for_bank(ReplicaAccountInfoVersions::V0_0_3(&info), 10, 10)
        .expect("update_account_for_bank");
    producer.flush().expect("flush");

    // Legacy SHM v1 MUST NOT have received the owner-rejected account.
    let v1_reader =
        solana_shm_accounts::reader::ShmReader::open(shm_v1_path.to_str().expect("shm path"))
            .expect("open v1 reader");
    let v1_snap = v1_reader.read_account(&target_key).expect("read v1 slot");
    assert_eq!(
        v1_snap.lamports, 0,
        "legacy SHM v1 must still drop owner_reject account"
    );

    // LS MUST have captured the owner-rejected account in full.
    let active = producer.active_epoch().expect("active epoch");
    let ctrl_reader = ControlRegionReader::open(active.control.path()).expect("open control.shm");
    assert!(
        ctrl_reader
            .read_key_observed_seq(&target_key)
            .expect("key watermark")
            > 0,
        "LS must capture owner-rejected account before legacy drop"
    );

    plugin.on_unload();
}

#[test]
fn account_before_created_bank_is_retained() {
    let td = TestDir::new("pre-cb");
    let producer = start_producer(
        &td,
        3,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    // Slot 101: deliver account write & Clock BEFORE CreatedBank!
    commit_account(
        &producer,
        101,
        101,
        [0x01; 32],
        [0x02; 32],
        999,
        false,
        12,
        &[1, 2, 3, 4],
        200,
        None,
        now_ns() + 40_000,
    )
    .expect("pre-CreatedBank account");
    feed_four_sysvars(&producer, 101, 101, now_ns() + 40_010);

    // Now CreatedBank arrives and must NOT clear earlier account writes.
    producer
        .on_created_bank(101, 101, Some(100), now_ns() + 40_020)
        .expect("created bank after account");
    let meta = BankMeta {
        slot: 101,
        bank_id: 101,
        parent_slot: 100,
        last_blockhash: [101u8; 32],
        parent_last_blockhash: [100u8; 32],
        executed_transaction_count: 0,
        entries_count: 0,
        callback_mono_ns: now_ns() + 40_030,
    };
    producer.close_accounts(meta).expect("close_accounts");
    producer
        .on_processed(101, 101, Some(100), now_ns() + 40_040)
        .expect("processed");
    producer
        .on_reconstructed(ReconstructionReceipt {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            sysvar_mask: 0x0f,
            footer_required: false,
            footer_present: false,
            tx_count: 0,
            entry_count: 0,
            blockmeta_digest: hash_block_meta_fields(101, 101, 100, [101u8; 32], [100u8; 32], 0, 0),
            footer_digest: [0u8; 32],
        })
        .expect("receipt");
    producer.flush().expect("flush");

    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(snap.latest_generation, 2);
    let page = read_generation_page(&producer, ack.coverage.coverage_epoch, 2);
    let acc = page
        .accounts()
        .iter()
        .find(|a| a.record.key == [0x01; 32])
        .expect("account present");
    assert_eq!(acc.record.lamports, 999);
    assert_eq!(acc.data, vec![1, 2, 3, 4]);
}

#[test]
fn blockmeta_waits_for_admitted_account_guard_drain() {
    let td = TestDir::new("guard-drain");
    let producer = start_producer(
        &td,
        4,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    producer
        .on_created_bank(101, 101, Some(100), now_ns() + 40_000)
        .expect("cb");
    feed_four_sysvars(&producer, 101, 101, now_ns() + 40_010);

    // Admit account guard and HOLD it before BlockMeta closes the gate.
    let borrowed = BorrowedAccount {
        slot: 101,
        bank_id: 101,
        key: [0x01; 32],
        owner: [0x02; 32],
        lamports: 1234,
        executable: false,
        rent_epoch: 1,
        data: &[7, 8, 9],
        write_version: 500,
        signature: None,
        callback_mono_ns: now_ns() + 40_020,
    };
    let held_guard = producer.admit_account(borrowed).expect("admit held guard");
    let seq = held_guard.ingress_seq().expect("tracked seq");

    let meta = BankMeta {
        slot: 101,
        bank_id: 101,
        parent_slot: 100,
        last_blockhash: [101u8; 32],
        parent_last_blockhash: [100u8; 32],
        executed_transaction_count: 0,
        entries_count: 0,
        callback_mono_ns: now_ns() + 40_030,
    };
    producer.close_accounts(meta).expect("close_accounts");
    producer
        .on_processed(101, 101, Some(100), now_ns() + 40_040)
        .expect("processed");
    producer
        .on_reconstructed(ReconstructionReceipt {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            sysvar_mask: 0x0f,
            footer_required: false,
            footer_present: false,
            tx_count: 0,
            entry_count: 0,
            blockmeta_digest: hash_block_meta_fields(101, 101, 100, [101u8; 32], [100u8; 32], 0, 0),
            footer_digest: [0u8; 32],
        })
        .expect("receipt");
    producer.flush().expect("flush");

    // Must NOT seal while admitted guard has not drained!
    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        1
    );

    // Now finish copy & commit the held guard -> bank seals immediately.
    let owned = OwnedAccount::from_borrowed(borrowed, seq).expect("owned");
    held_guard.commit(owned).expect("commit held guard");
    producer.flush().expect("flush after commit");

    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        2
    );
    let page = read_generation_page(&producer, ack.coverage.coverage_epoch, 2);
    let acc = page
        .accounts()
        .iter()
        .find(|a| a.record.key == [0x01; 32])
        .expect("account");
    assert_eq!(acc.record.lamports, 1234);
    assert_eq!(acc.data, vec![7, 8, 9]);
}

#[test]
fn per_key_count_mismatch_invalidates_publication() {
    let td = TestDir::new("per-key-mm");
    let producer = start_producer(
        &td,
        5,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    // Case 0 (review §3): exercise the aggregator's per-key count mismatch branch in
    // `BankManager::try_complete_bank` directly (total admitted == total retained, but per-key
    // counts disagree between gate and retained map -> SourceGap, no publication).
    {
        let td0 = TestDir::new("per-key-agg");
        let prod0 = start_producer(
            &td0,
            4,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack0, manifest0) = bootstrap_ready_at_slot_100(&prod0, Limits::hard_limits());
        let idx_k1 = manifest0
            .iter()
            .position(|e| e.key == [0x01; 32])
            .expect("k1 idx");
        let idx_k4 = manifest0
            .iter()
            .position(|e| e.key == [0x04; 32])
            .expect("k4 idx");

        let t0 = now_ns() + 30_000;
        prod0
            .on_created_bank(101, 101, Some(100), t0)
            .expect("cb 101");
        feed_four_sysvars(&prod0, 101, 101, t0 + 10);
        // Commit 1 update for k1 and 1 update for k4 (both pass AccountIngress::commit cleanly!).
        commit_account(
            &prod0,
            101,
            101,
            [0x01; 32],
            [0x02; 32],
            50,
            false,
            0,
            &[1],
            10,
            None,
            t0 + 20,
        )
        .expect("commit k1");
        commit_account(
            &prod0,
            101,
            101,
            [0x04; 32],
            [0x02; 32],
            60,
            false,
            0,
            &[2],
            11,
            None,
            t0 + 21,
        )
        .expect("commit k4");

        // Shift one admitted count from k1 to k4 on the gate BEFORE BlockMeta/Processed/Receipt
        // so `admitted_total == retained_total` still holds, forcing `try_complete_bank` into its
        // per-key `adm != ret` mismatch branch!
        let intake0 = prod0.registry().active_intake().expect("intake0");
        let gate101 = intake0.get_gate(101, 101).expect("gate 101");
        gate101.swap_per_key_admitted_for_test(idx_k1, idx_k4);

        prod0
            .close_accounts(BankMeta {
                slot: 101,
                bank_id: 101,
                parent_slot: 100,
                last_blockhash: [101u8; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 30,
            })
            .expect("close 101");
        prod0
            .on_processed(101, 101, Some(100), t0 + 40)
            .expect("proc 101");
        prod0
            .on_reconstructed(ReconstructionReceipt {
                slot: 101,
                bank_id: 101,
                parent_slot: 100,
                sysvar_mask: 0x0f,
                footer_required: false,
                footer_present: false,
                tx_count: 0,
                entry_count: 0,
                blockmeta_digest: hash_block_meta_fields(
                    101,
                    101,
                    100,
                    [101u8; 32],
                    [100u8; 32],
                    0,
                    0,
                ),
                footer_digest: [0u8; 32],
            })
            .expect("receipt 101");
        prod0.flush().expect("flush per-key mismatch");

        let snap0 = prod0.control_snapshot().expect("ctrl0");
        assert_eq!(snap0.state, Some(ControlState::Invalid));
        assert_eq!(
            snap0.fatal_code,
            Invalidation::SourceGap.code(),
            "aggregator per-key count mismatch must invalidate with SourceGap"
        );
        assert_eq!(snap0.latest_generation, 1);
    }

    // Case 1: attempting to commit a mismatched key against an admitted guard (same total, wrong key).
    let borrowed = BorrowedAccount {
        slot: 101,
        bank_id: 101,
        key: [0x01; 32],
        owner: [0x02; 32],
        lamports: 10,
        executable: false,
        rent_epoch: 0,
        data: &[1],
        write_version: 1,
        signature: None,
        callback_mono_ns: now_ns() + 40_000,
    };
    let guard = producer.admit_account(borrowed).expect("admit");
    let seq = guard.ingress_seq().expect("seq");
    let mut wrong_owned = OwnedAccount::from_borrowed(borrowed, seq).expect("owned");
    wrong_owned.key = [0x04; 32]; // swaps key while keeping total count = 1
    let err = guard
        .commit(wrong_owned)
        .expect_err("key mismatch must fail");
    assert!(matches!(err, PublicationError::InvalidAccountRecord { .. }));
    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(snap.state, Some(ControlState::Invalid));
    assert_eq!(snap.fatal_code, Invalidation::SourceConflict.code());
    assert_eq!(snap.latest_generation, 1);

    // Case 2: dropping an admitted guard without committing invalidates with SourceGap.
    let _ack2 = register_epoch(&producer, standard_manifest(), 1, Limits::hard_limits());
    let guard2 = producer
        .admit_account(BorrowedAccount {
            slot: 110,
            bank_id: 110,
            key: [0x01; 32],
            owner: [0x02; 32],
            lamports: 10,
            executable: false,
            rent_epoch: 0,
            data: &[1],
            write_version: 1,
            signature: None,
            callback_mono_ns: now_ns() + 50_000,
        })
        .expect("admit epoch 2");
    drop(guard2);
    let snap2 = producer.control_snapshot().expect("ctrl2");
    assert_eq!(snap2.state, Some(ControlState::Invalid));
    assert_eq!(snap2.fatal_code, Invalidation::SourceGap.code());
    assert_eq!(snap2.latest_generation, 0);
}

#[test]
fn write_version_order_is_independent_of_transaction_index() {
    let td = TestDir::new("wv-order");
    let producer = start_producer(
        &td,
        6,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    // Deliver write_versions out of order and with gaps (50, then 20, then 100) while tx indices are 0, 1.
    let sig0 = [0x11; 64];
    let sig1 = [0x22; 64];
    complete_bank_events(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[
            ([0x01; 32], [0x02; 32], 500, false, 1, &[5], 50, Some(sig1)),
            ([0x01; 32], [0x02; 32], 200, false, 1, &[2], 20, Some(sig0)),
            (
                [0x01; 32],
                [0x02; 32],
                1000,
                false,
                1,
                &[9],
                100,
                Some(sig1),
            ),
        ],
        2,
        1,
        false,
        now_ns() + 40_000,
    );

    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(snap.latest_generation, 2);
    let page = read_generation_page(&producer, ack.coverage.coverage_epoch, 2);
    let acc = page
        .accounts()
        .iter()
        .find(|a| a.record.key == [0x01; 32])
        .expect("key");
    assert_eq!(acc.record.write_version, 100);
    assert_eq!(acc.record.lamports, 1000);
    assert_eq!(acc.data, vec![9]);
    let kc = page
        .key_counts()
        .iter()
        .find(|k| k.key == [0x01; 32])
        .expect("kc");
    assert_eq!(kc.admitted, 3);
    assert_eq!(kc.retained, 3);
    assert_eq!(kc.selected_write_version, 100);
}

#[test]
fn identical_account_duplicate_is_counted_and_conflict_rejected() {
    let td = TestDir::new("dup-conflict");
    let producer = start_producer(
        &td,
        7,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    // Part A: identical duplicate (same bank, key, write_version, all fields equal) -> counted & valid.
    complete_bank_events(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[
            (
                [0x01; 32],
                [0x02; 32],
                300,
                false,
                7,
                &[3, 3],
                77,
                Some([0xaa; 64]),
            ),
            (
                [0x01; 32],
                [0x02; 32],
                300,
                false,
                7,
                &[3, 3],
                77,
                Some([0xaa; 64]),
            ),
        ],
        0,
        0,
        false,
        now_ns() + 40_000,
    );
    let page2 = read_generation_page(&producer, ack.coverage.coverage_epoch, 2);
    assert_eq!(page2.completion().duplicate_account_callbacks, 1);
    let kc = page2
        .key_counts()
        .iter()
        .find(|k| k.key == [0x01; 32])
        .expect("kc");
    assert_eq!(kc.admitted, 2);
    assert_eq!(kc.retained, 2);

    // Part B: same (bank, key, write_version) with DIFFERING content -> immediate SourceConflict!
    producer
        .on_created_bank(102, 102, Some(101), now_ns() + 50_000)
        .expect("cb 102");
    commit_account(
        &producer,
        102,
        102,
        [0x01; 32],
        [0x02; 32],
        400,
        false,
        7,
        &[4, 4],
        88,
        Some([0xbb; 64]),
        now_ns() + 50_010,
    )
    .expect("first write");
    commit_account(
        &producer,
        102,
        102,
        [0x01; 32],
        [0x02; 32],
        401, // differs!
        false,
        7,
        &[4, 4],
        88,
        Some([0xbb; 64]),
        now_ns() + 50_020,
    )
    .expect("conflicting write enqueued");
    producer.flush().expect("flush conflict");

    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(snap.state, Some(ControlState::Invalid));
    assert_eq!(snap.fatal_code, Invalidation::SourceConflict.code());
    assert_eq!(snap.latest_generation, 2);
}

#[test]
fn signed_rollback_and_null_store_are_preserved() {
    let td = TestDir::new("rollback-null");
    let producer = start_producer(
        &td,
        8,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    // Signed failed-tx rollback on [0x01; 32], plus null-writer raw tombstone (lamports=0) on [0x04; 32].
    let fail_sig = [0xfe; 64];
    producer
        .on_created_bank(101, 101, Some(100), now_ns() + 40_000)
        .expect("cb");
    feed_four_sysvars(&producer, 101, 101, now_ns() + 40_010);
    commit_account(
        &producer,
        101,
        101,
        [0x01; 32],
        [0x02; 32],
        555,
        false,
        3,
        &[1, 2],
        10,
        Some(fail_sig),
        now_ns() + 40_020,
    )
    .expect("signed rollback");
    commit_account(
        &producer,
        101,
        101,
        [0x04; 32],
        [0x05; 32],
        0, // tombstone!
        true,
        9,
        &[0xaa, 0xbb],
        11,
        None, // null writer!
        now_ns() + 40_030,
    )
    .expect("null tombstone");
    producer
        .on_transaction(101, 101, 0, fail_sig, false, true, now_ns() + 40_040)
        .expect("failed tx");
    producer
        .on_entry(101, 101, 0, 0, 1, 1, [1u8; 32], now_ns() + 40_050)
        .expect("entry");
    producer
        .close_accounts(BankMeta {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            last_blockhash: [101u8; 32],
            parent_last_blockhash: [100u8; 32],
            executed_transaction_count: 1,
            entries_count: 1,
            callback_mono_ns: now_ns() + 40_060,
        })
        .expect("close");
    producer
        .on_processed(101, 101, Some(100), now_ns() + 40_070)
        .expect("processed");
    producer
        .on_reconstructed(ReconstructionReceipt {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            sysvar_mask: 0x0f,
            footer_required: false,
            footer_present: false,
            tx_count: 1,
            entry_count: 1,
            blockmeta_digest: hash_block_meta_fields(101, 101, 100, [101u8; 32], [100u8; 32], 1, 1),
            footer_digest: [0u8; 32],
        })
        .expect("receipt");
    producer.flush().expect("flush");

    let page = read_generation_page(&producer, ack.coverage.coverage_epoch, 2);
    assert_eq!(page.completion().signed_callbacks, 1);
    assert_eq!(page.completion().null_callbacks, 2); // Clock + [0x04; 32] tombstone
    let k1 = page
        .accounts()
        .iter()
        .find(|a| a.record.key == [0x01; 32])
        .expect("k1");
    assert_eq!(k1.record.signature, fail_sig);
    assert_eq!(k1.record.lamports, 555);
    let k4 = page
        .accounts()
        .iter()
        .find(|a| a.record.key == [0x04; 32])
        .expect("k4");
    assert_eq!(k4.record.state, AccountState::Absent);
    assert_eq!(k4.record.source_kind, AccountSourceKind::CommittedStore);
    assert_ne!(k4.record.flags & ACCOUNT_FLAG_RAW_TOMBSTONE, 0);
    assert_eq!(k4.record.owner, [0x05; 32]);
    assert!(k4.record.executable);
    assert_eq!(k4.data, vec![0xaa, 0xbb]);
}

#[test]
fn processed_requires_exact_transaction_indices_and_signatures() {
    for case in 0..4u8 {
        let td = TestDir::new(&format!("tx-exact-{case}"));
        let producer = start_producer(
            &td,
            10 + case,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

        producer
            .on_created_bank(101, 101, Some(100), now_ns() + 40_000)
            .expect("cb");
        feed_four_sysvars(&producer, 101, 101, now_ns() + 40_010);

        match case {
            0 => {
                // Duplicate tx index 0
                let _ = producer.on_transaction(
                    101,
                    101,
                    0,
                    [1u8; 64],
                    false,
                    false,
                    now_ns() + 40_020,
                );
                let _ = producer.on_transaction(
                    101,
                    101,
                    0,
                    [2u8; 64],
                    false,
                    false,
                    now_ns() + 40_021,
                );
            }
            1 => {
                // Duplicate signature across distinct indices 0 and 1
                let _ = producer.on_transaction(
                    101,
                    101,
                    0,
                    [9u8; 64],
                    false,
                    false,
                    now_ns() + 40_020,
                );
                let _ = producer.on_transaction(
                    101,
                    101,
                    1,
                    [9u8; 64],
                    false,
                    false,
                    now_ns() + 40_021,
                );
            }
            2 => {
                // Missing index 1 (hole: 0 and 2 when expected_transactions = 2)
                let _ = producer.on_transaction(
                    101,
                    101,
                    0,
                    [1u8; 64],
                    false,
                    false,
                    now_ns() + 40_020,
                );
                let _ = producer.on_transaction(
                    101,
                    101,
                    2,
                    [2u8; 64],
                    false,
                    false,
                    now_ns() + 40_021,
                );
                let _ = producer.on_entry(101, 101, 0, 0, 2, 1, [1u8; 32], now_ns() + 40_025);
                let _ = producer.close_accounts(BankMeta {
                    slot: 101,
                    bank_id: 101,
                    parent_slot: 100,
                    last_blockhash: [101u8; 32],
                    parent_last_blockhash: [100u8; 32],
                    executed_transaction_count: 2,
                    entries_count: 1,
                    callback_mono_ns: now_ns() + 40_030,
                });
                let _ = producer.on_processed(101, 101, Some(100), now_ns() + 40_040);
                let _ = producer.on_reconstructed(ReconstructionReceipt {
                    slot: 101,
                    bank_id: 101,
                    parent_slot: 100,
                    sysvar_mask: 0x0f,
                    footer_required: false,
                    footer_present: false,
                    tx_count: 2,
                    entry_count: 1,
                    blockmeta_digest: hash_block_meta_fields(
                        101,
                        101,
                        100,
                        [101u8; 32],
                        [100u8; 32],
                        2,
                        1,
                    ),
                    footer_digest: [0u8; 32],
                });
            }
            _ => {
                // Excess transaction count (2 txs when BlockMeta says 1)
                let _ = producer.on_transaction(
                    101,
                    101,
                    0,
                    [1u8; 64],
                    false,
                    false,
                    now_ns() + 40_020,
                );
                let _ = producer.on_transaction(
                    101,
                    101,
                    1,
                    [2u8; 64],
                    false,
                    false,
                    now_ns() + 40_021,
                );
                let _ = producer.close_accounts(BankMeta {
                    slot: 101,
                    bank_id: 101,
                    parent_slot: 100,
                    last_blockhash: [101u8; 32],
                    parent_last_blockhash: [100u8; 32],
                    executed_transaction_count: 1,
                    entries_count: 1,
                    callback_mono_ns: now_ns() + 40_030,
                });
            }
        }
        producer.flush().expect("flush");
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(
            snap.state,
            Some(ControlState::Invalid),
            "tx case {case} must invalidate"
        );
        assert_eq!(snap.fatal_code, Invalidation::SourceConflict.code());
        assert_eq!(snap.latest_generation, 1);
    }
}

#[test]
fn processed_requires_exact_entry_intervals() {
    // Positive case: empty middle entry between two non-empty entries covering 0..2 succeeds.
    {
        let td = TestDir::new("ent-ok");
        let producer = start_producer(
            &td,
            20,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        producer
            .on_created_bank(101, 101, Some(100), now_ns() + 40_000)
            .expect("cb");
        feed_four_sysvars(&producer, 101, 101, now_ns() + 40_010);
        producer
            .on_transaction(101, 101, 0, [1u8; 64], false, false, now_ns() + 40_020)
            .expect("tx0");
        producer
            .on_transaction(101, 101, 1, [2u8; 64], false, false, now_ns() + 40_021)
            .expect("tx1");
        producer
            .on_entry(101, 101, 0, 0, 1, 1, [1u8; 32], now_ns() + 40_022)
            .expect("e0");
        producer
            .on_entry(101, 101, 1, 1, 0, 1, [2u8; 32], now_ns() + 40_023)
            .expect("e1 empty");
        producer
            .on_entry(101, 101, 2, 1, 1, 1, [3u8; 32], now_ns() + 40_024)
            .expect("e2");
        producer
            .close_accounts(BankMeta {
                slot: 101,
                bank_id: 101,
                parent_slot: 100,
                last_blockhash: [101u8; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 2,
                entries_count: 3,
                callback_mono_ns: now_ns() + 40_030,
            })
            .expect("close");
        producer
            .on_processed(101, 101, Some(100), now_ns() + 40_040)
            .expect("processed");
        producer
            .on_reconstructed(ReconstructionReceipt {
                slot: 101,
                bank_id: 101,
                parent_slot: 100,
                sysvar_mask: 0x0f,
                footer_required: false,
                footer_present: false,
                tx_count: 2,
                entry_count: 3,
                blockmeta_digest: hash_block_meta_fields(
                    101,
                    101,
                    100,
                    [101u8; 32],
                    [100u8; 32],
                    2,
                    3,
                ),
                footer_digest: [0u8; 32],
            })
            .expect("receipt");
        producer.flush().expect("flush");
        assert_eq!(
            producer.control_snapshot().expect("ctrl").latest_generation,
            2
        );
    }

    // Negative cases: 0 = duplicate entry index, 1 = interval gap, 2 = interval overrun.
    for case in 0..3u8 {
        let td = TestDir::new(&format!("ent-bad-{case}"));
        let producer = start_producer(
            &td,
            21 + case,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        producer
            .on_created_bank(101, 101, Some(100), now_ns() + 40_000)
            .expect("cb");
        feed_four_sysvars(&producer, 101, 101, now_ns() + 40_010);
        let _ = producer.on_transaction(101, 101, 0, [1u8; 64], false, false, now_ns() + 40_020);
        let _ = producer.on_transaction(101, 101, 1, [2u8; 64], false, false, now_ns() + 40_021);
        match case {
            0 => {
                // Duplicate index 0
                let _ = producer.on_entry(101, 101, 0, 0, 1, 1, [1u8; 32], now_ns() + 40_022);
                let _ = producer.on_entry(101, 101, 0, 1, 1, 1, [2u8; 32], now_ns() + 40_023);
            }
            1 => {
                // Hole: entry 0 covers [0..1), entry 1 starts at 2 instead of 1
                let _ = producer.on_entry(101, 101, 0, 0, 1, 1, [1u8; 32], now_ns() + 40_022);
                let _ = producer.on_entry(101, 101, 1, 2, 1, 1, [2u8; 32], now_ns() + 40_023);
            }
            _ => {
                // Overrun: entry 0 covers [0..3) when executed_transaction_count == 2
                let _ = producer.on_entry(101, 101, 0, 0, 3, 1, [1u8; 32], now_ns() + 40_022);
                let _ = producer.on_entry(101, 101, 1, 3, 0, 1, [2u8; 32], now_ns() + 40_023);
            }
        }
        let _ = producer.close_accounts(BankMeta {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            last_blockhash: [101u8; 32],
            parent_last_blockhash: [100u8; 32],
            executed_transaction_count: 2,
            entries_count: 2,
            callback_mono_ns: now_ns() + 40_030,
        });
        let _ = producer.on_processed(101, 101, Some(100), now_ns() + 40_040);
        let _ = producer.on_reconstructed(ReconstructionReceipt {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            sysvar_mask: 0x0f,
            footer_required: false,
            footer_present: false,
            tx_count: 2,
            entry_count: 2,
            blockmeta_digest: hash_block_meta_fields(101, 101, 100, [101u8; 32], [100u8; 32], 2, 2),
            footer_digest: [0u8; 32],
        });
        producer.flush().expect("flush");
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(
            snap.state,
            Some(ControlState::Invalid),
            "entry bad case {case} must invalidate"
        );
        assert_eq!(snap.fatal_code, Invalidation::SourceConflict.code());
        assert_eq!(snap.latest_generation, 1);
    }
}

#[test]
fn synthesized_processed_cannot_replace_own_callback() {
    let td = TestDir::new("own-proc");
    let producer = start_producer(
        &td,
        30,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    // Deliver everything for bank 101 EXCEPT its own Processed callback.
    producer
        .on_created_bank(101, 101, Some(100), now_ns() + 40_000)
        .expect("cb");
    feed_four_sysvars(&producer, 101, 101, now_ns() + 40_010);
    producer
        .close_accounts(BankMeta {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            last_blockhash: [101u8; 32],
            parent_last_blockhash: [100u8; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: now_ns() + 40_030,
        })
        .expect("close");
    producer
        .on_reconstructed(ReconstructionReceipt {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            sysvar_mask: 0x0f,
            footer_required: false,
            footer_present: false,
            tx_count: 0,
            entry_count: 0,
            blockmeta_digest: hash_block_meta_fields(101, 101, 100, [101u8; 32], [100u8; 32], 0, 0),
            footer_digest: [0u8; 32],
        })
        .expect("receipt");
    // Even Confirmed & Rooted for 101 cannot substitute for bank 101's own Processed callback.
    producer
        .on_confirmed(101, 101, Some(100), now_ns() + 40_040)
        .expect("confirmed");
    producer
        .on_rooted(101, 101, Some(100), now_ns() + 40_050)
        .expect("rooted");
    producer.flush().expect("flush");

    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        1,
        "must not publish without bank's own Processed callback"
    );

    // Once own Processed arrives, generation 2 publishes immediately.
    producer
        .on_processed(101, 101, Some(100), now_ns() + 40_060)
        .expect("own processed");
    producer.flush().expect("flush after own processed");
    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        2
    );
}

#[test]
fn footer_and_freeze_tail_clock_are_required() {
    let td = TestDir::new("footer-clk");
    let producer = start_producer(
        &td,
        31,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    producer
        .on_created_bank(101, 101, Some(100), now_ns() + 40_000)
        .expect("cb");
    // Write Alpenglow marker (triggers footer_required even though not in manifest!)
    commit_account(
        &producer,
        101,
        101,
        alpenglow_clock_key(),
        SYSVAR_OWNER,
        1,
        false,
        0,
        &[1; 8],
        999,
        None,
        now_ns() + 40_005,
    )
    .expect("alpenclock marker");
    feed_four_sysvars(&producer, 101, 101, now_ns() + 40_010);
    producer
        .close_accounts(BankMeta {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            last_blockhash: [101u8; 32],
            parent_last_blockhash: [100u8; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: now_ns() + 40_030,
        })
        .expect("close");
    producer
        .on_processed(101, 101, Some(100), now_ns() + 40_040)
        .expect("processed");
    producer.flush().expect("flush before footer");

    // Must NOT seal without footer & reconstruction receipt.
    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        1
    );

    let footer_proto = SubscribeUpdateBlockFooter {
        slot: 101,
        bank_id: 101,
        bank_hash: vec![0x77; 32],
        block_producer_time_nanos: 123_456,
        block_user_agent: b"agave".to_vec(),
        block_final_cert: None,
        skip_reward_cert: None,
        notar_reward_cert: None,
    };
    let footer_digest = hash_block_footer_proto(&footer_proto);
    producer
        .on_block_footer(101, 101, footer_digest, now_ns() + 40_050)
        .expect("footer");
    producer
        .on_reconstructed(ReconstructionReceipt {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            sysvar_mask: 0x0f,
            footer_required: true,
            footer_present: true,
            tx_count: 0,
            entry_count: 0,
            blockmeta_digest: hash_block_meta_fields(101, 101, 100, [101u8; 32], [100u8; 32], 0, 0),
            footer_digest,
        })
        .expect("receipt with footer");
    producer.flush().expect("flush after footer");

    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        2
    );
    let page = read_generation_page(&producer, ack.coverage.coverage_epoch, 2);
    assert_ne!(
        page.bank().flags & (BANK_FLAG_FOOTER_REQUIRED | BANK_FLAG_FOOTER_PRESENT),
        0
    );
    assert_eq!(page.bank().footer_digest, footer_digest);
    assert_eq!(page.completion().footer_digest, footer_digest);
}

#[test]
fn zero_write_bank_has_complete_zero_key_counts() {
    // Part A: Descendant publication with zero writes to non-Clock keys inherits parent records.
    let td = TestDir::new("zero-write-pub");
    let producer = start_producer(
        &td,
        32,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
    complete_bank_events(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[],
        0,
        0,
        false,
        now_ns() + 40_000,
    );
    let page1 = read_generation_page(&producer, ack.coverage.coverage_epoch, 1);
    let page2 = read_generation_page(&producer, ack.coverage.coverage_epoch, 2);
    for key in [[0x01; 32], [0x04; 32]] {
        let kc = page2
            .key_counts()
            .iter()
            .find(|k| k.key == key)
            .expect("zero key count row");
        assert_eq!(kc.admitted, 0);
        assert_eq!(kc.retained, 0);
        assert_eq!(kc.last_ingress_seq, 0);
        assert_eq!(kc.selected_write_version, 0);
        let a1 = page1
            .accounts()
            .iter()
            .find(|a| a.record.key == key)
            .expect("p1");
        let a2 = page2
            .accounts()
            .iter()
            .find(|a| a.record.key == key)
            .expect("p2");
        assert_eq!(a1.record.lamports, a2.record.lamports);
        assert_eq!(a1.record.last_write_slot, a2.record.last_write_slot);
        assert_eq!(a1.record.source_kind, a2.record.source_kind);
        assert_eq!(a1.data, a2.data);
    }

    // Part B: Full zero-write bank on a synthetic small manifest (0 total manifest callbacks).
    let td2 = TestDir::new("zero-write-full");
    let producer2 = start_producer(
        &td2,
        33,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let mut small_manifest = vec![
        ManifestEntry {
            key: [0x01; 32],
            roles: 1,
            max_data_len: 64,
            presence_policy: PresencePolicy::AllowProvenAbsent,
            source_class: SourceClass::AmmState,
        },
        ManifestEntry {
            key: [0x04; 32],
            roles: 32,
            max_data_len: 64,
            presence_policy: PresencePolicy::AllowProvenAbsent,
            source_class: SourceClass::ExternalDependency,
        },
    ];
    sorted_manifest(&mut small_manifest);
    producer2.observe_callback(9);
    let _ack2 = register_epoch(&producer2, small_manifest, 0, Limits::hard_limits());
    complete_bank_events(
        &producer2,
        10,
        10,
        9,
        [10u8; 32],
        [9u8; 32],
        &[],
        0,
        0,
        true,
        now_ns() + 10_000,
    );
    let status = producer2
        .query_bank_status((10, 10))
        .expect("query")
        .expect("epoch");
    assert!(status.target_completed);
    let summary = status.summary.expect("completed delta");
    assert_eq!(summary.completion.admitted_account_callbacks, 0);
    assert_eq!(summary.completion.retained_account_callbacks, 0);
    assert_eq!(summary.completion.distinct_changed_keys, 0);
    assert_eq!(
        summary.completion.account_events_digest,
        domain_hash("account-events", &0u64.to_le_bytes())
    );
    assert_eq!(summary.key_counts.len(), 2);
    for kc in &summary.key_counts {
        assert_eq!(kc.admitted, 0);
        assert_eq!(kc.retained, 0);
        assert_eq!(kc.last_ingress_seq, 0);
        assert_eq!(kc.selected_write_version, 0);
    }
}

#[test]
fn account_after_fence_and_data_after_seal_invalidate() {
    // Case 1: identical account callback arriving after BlockMeta account fence -> LateData.
    {
        let td = TestDir::new("late-fence");
        let producer = start_producer(
            &td,
            34,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        producer
            .on_created_bank(101, 101, Some(100), now_ns() + 40_000)
            .expect("cb");
        commit_account(
            &producer,
            101,
            101,
            [0x01; 32],
            [0x02; 32],
            42,
            true,
            9,
            &[0x00, 0x01, 0xfe],
            11,
            None,
            now_ns() + 40_010,
        )
        .expect("before fence");
        producer
            .close_accounts(BankMeta {
                slot: 101,
                bank_id: 101,
                parent_slot: 100,
                last_blockhash: [101u8; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: now_ns() + 40_020,
            })
            .expect("close fence");
        let err = commit_account(
            &producer,
            101,
            101,
            [0x01; 32],
            [0x02; 32],
            42,
            true,
            9,
            &[0x00, 0x01, 0xfe], // identical value still LateData!
            11,
            None,
            now_ns() + 40_030,
        )
        .expect_err("account after fence must fail");
        assert!(matches!(
            err,
            PublicationError::Revoked {
                reason: Invalidation::LateData,
                ..
            }
        ));
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::LateData.code());
        assert_eq!(snap.latest_generation, 1);
    }

    // Case 2: transaction arriving after bank already sealed -> LateData.
    {
        let td = TestDir::new("late-seal");
        let producer = start_producer(
            &td,
            35,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let _ = producer.on_transaction(100, 100, 0, [5u8; 64], false, false, now_ns() + 50_000);
        producer.flush().expect("flush");
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::LateData.code());
        assert_eq!(snap.latest_generation, 1);
    }

    // Case 3: data below reconstruction GC floor -> LateData.
    {
        let td = TestDir::new("late-gc");
        let producer = start_producer(
            &td,
            36,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        producer.on_reconstruction_gc(150).expect("gc");
        producer.flush().expect("flush gc");
        let _ = producer.on_created_bank(120, 120, Some(119), now_ns() + 60_000);
        producer.flush().expect("flush below gc");
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::LateData.code());
        assert_eq!(snap.latest_generation, 1);
    }
}

#[test]
fn dead_slot_revokes_all_affected_banks_and_descendants() {
    let td = TestDir::new("dead-slot");
    let producer = start_producer(
        &td,
        37,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
    complete_bank_events(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[],
        0,
        0,
        false,
        now_ns() + 40_000,
    );
    let before = producer.control_snapshot().expect("ctrl");
    assert_eq!(before.latest_generation, 2);

    // Dead(101) has no bank_id and touches published slot 101 -> immediate DeadFork revocation.
    producer.on_dead_slot(101).expect("dead");
    producer.flush().expect("flush dead");

    let after = producer.control_snapshot().expect("ctrl");
    assert_eq!(after.state, Some(ControlState::Invalid));
    assert_eq!(after.fatal_code, Invalidation::DeadFork.code());
    assert!(after.revocation_epoch > before.revocation_epoch);

    // Child 102 cannot publish after Dead(101).
    let _ = producer.on_created_bank(102, 102, Some(101), now_ns() + 50_000);
    producer.flush().expect("flush");
    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        2
    );
}

#[test]
fn entry_update_parent_revokes_cleared_bank() {
    let td = TestDir::new("cleared-bank");
    let producer = start_producer(
        &td,
        38,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    // Unpublished bank (101, 1010) gets a write, then is cleared by EntryUpdateParent.
    producer
        .on_created_bank(101, 1010, Some(100), now_ns() + 40_000)
        .expect("cb 1010");
    commit_account(
        &producer,
        101,
        1010,
        [0x01; 32],
        [0x02; 32],
        9999,
        false,
        0,
        &[0xff],
        50,
        None,
        now_ns() + 40_010,
    )
    .expect("write on cleared bank");
    producer.on_cleared_bank(101, 1010).expect("clear 1010");
    producer.flush().expect("flush clear");

    // Replacement bank (101, 1011) succeeds cleanly WITHOUT inheriting cleared bank's delta!
    complete_bank_events(
        &producer,
        101,
        1011,
        100,
        [101u8; 32],
        [100u8; 32],
        &[],
        0,
        0,
        false,
        now_ns() + 41_000,
    );
    let page2 = read_generation_page(&producer, ack.coverage.coverage_epoch, 2);
    let k1 = page2
        .accounts()
        .iter()
        .find(|a| a.record.key == [0x01; 32])
        .expect("k1");
    assert_eq!(
        k1.record.lamports, 42,
        "cleared bank delta must never reparent onto replacement bank"
    );

    // Clearing the already-published bank (101, 1011) revokes the epoch with ClearedBank!
    producer
        .on_cleared_bank(101, 1011)
        .expect("clear published");
    producer.flush().expect("flush");
    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(snap.state, Some(ControlState::Invalid));
    assert_eq!(snap.fatal_code, Invalidation::ClearedBank.code());
}

#[test]
fn competing_bank_requires_unique_parent_and_winner() {
    let td = TestDir::new("competing");
    let producer = start_producer(
        &td,
        39,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    // Complete TWO competing banks at slot 101 (both extending published slot 100) before flush.
    for (bid, bh) in [(1010u64, [0xa1u8; 32]), (1011u64, [0xa2u8; 32])] {
        producer
            .on_created_bank(101, bid, Some(100), now_ns() + 40_000)
            .expect("cb");
        feed_four_sysvars(&producer, 101, bid, now_ns() + 40_010);
        producer
            .close_accounts(BankMeta {
                slot: 101,
                bank_id: bid,
                parent_slot: 100,
                last_blockhash: bh,
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: now_ns() + 40_020,
            })
            .expect("close");
        producer
            .on_processed(101, bid, Some(100), now_ns() + 40_030)
            .expect("processed");
        producer
            .on_reconstructed(ReconstructionReceipt {
                slot: 101,
                bank_id: bid,
                parent_slot: 100,
                sysvar_mask: 0x0f,
                footer_required: false,
                footer_present: false,
                tx_count: 0,
                entry_count: 0,
                blockmeta_digest: hash_block_meta_fields(101, bid, 100, bh, [100u8; 32], 0, 0),
                footer_digest: [0u8; 32],
            })
            .expect("receipt");
    }
    producer.flush().expect("flush");

    // P1-04: competing bank at the same slot MUST revoke immediately with ForkUnproven
    // BEFORE any Confirmed event arrives!
    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(
        snap.state,
        Some(ControlState::Invalid),
        "competing bank must revoke immediately without waiting for Confirmed"
    );
    assert_eq!(snap.fatal_code, Invalidation::ForkUnproven.code());

    // Ambiguous parent hash: two completed banks at slot 200 with IDENTICAL blockhash -> child 201 fails ForkUnproven.
    let td2 = TestDir::new("ambig-parent");
    let prod2 = start_producer(
        &td2,
        40,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    prod2.observe_callback(199);
    let _ack2 = register_epoch(&prod2, standard_manifest(), 0, Limits::hard_limits());
    complete_bank_events(
        &prod2,
        200,
        2001,
        199,
        [0x55u8; 32],
        [199u8; 32],
        &[],
        0,
        0,
        false,
        now_ns() + 10_000,
    );
    complete_bank_events(
        &prod2,
        200,
        2002,
        199,
        [0x55u8; 32], // identical last_blockhash!
        [199u8; 32],
        &[],
        0,
        0,
        false,
        now_ns() + 11_000,
    );
    complete_bank_events(
        &prod2,
        201,
        2010,
        200,
        [0x66u8; 32],
        [0x55u8; 32],
        &[],
        0,
        0,
        false,
        now_ns() + 12_000,
    );
    let snap3 = prod2.control_snapshot().expect("ctrl3");
    assert_eq!(snap3.state, Some(ControlState::Invalid));
    assert_eq!(snap3.fatal_code, Invalidation::ForkUnproven.code());
    assert_eq!(snap3.latest_generation, 0);
}

#[test]
fn rooted_skip_retires_only_proven_abandoned_pending() {
    let td = TestDir::new("rooted-skip");
    let producer = start_producer(
        &td,
        41,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    // Abandoned pending bank at slot 101 that never freezes/seals (12-10 failure scenario).
    producer
        .on_created_bank(101, 1010, Some(100), now_ns() + 40_000)
        .expect("cb 1010");
    // Unrelated future pending bank at slot 103 (must NOT be retired or marked complete!).
    producer
        .on_created_bank(103, 1030, Some(102), now_ns() + 40_050)
        .expect("cb 1030");
    producer.flush().expect("flush");

    // Bank 102 skips slot 101 (parent_slot = 100) and becomes Rooted.
    complete_bank_events(
        &producer,
        102,
        1020,
        100,
        [102u8; 32],
        [100u8; 32],
        &[],
        0,
        0,
        true,
        now_ns() + 41_000,
    );

    let st101 = producer
        .query_bank_status((101, 1010))
        .expect("query 101")
        .expect("epoch");
    assert!(st101.target_retired, "skipped slot 101 must be retired");
    assert!(
        !st101.target_completed,
        "retired bank must never be complete"
    );

    let st103 = producer
        .query_bank_status((103, 1030))
        .expect("query 103")
        .expect("epoch");
    assert!(
        !st103.target_retired && !st103.target_completed,
        "future bank 103 must remain pending and not prematurely retired or completed"
    );
    assert_eq!(st103.pending_count, 1);

    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(snap.state, Some(ControlState::Ready));
    assert_eq!(snap.latest_generation, 2);
}

#[test]
fn reconnect_reload_schema_and_manifest_require_new_baseline() {
    let td = TestDir::new("reconnect");
    let producer = start_producer(
        &td,
        42,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        true,
    );

    // Connect owner via IPC, register epoch 1, verify CatchingUp, then disconnect -> Invalid!
    {
        let mut owner =
            IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("connect");
        let (src, lims) = owner.hello().expect("hello");
        let src_digest = domain_hash("source", &encode_source(&src));
        let ack1 = owner
            .register_manifest(src_digest, 0, lims, &standard_manifest())
            .expect("register epoch 1");
        assert_eq!(ack1.coverage.coverage_epoch, 1);
        assert_eq!(
            producer.control_snapshot().expect("ctrl").state,
            Some(ControlState::CatchingUp)
        );
        // Dropping `owner` simulates socket disconnect -> revokes epoch 1!
    }
    // Give IPC handler thread a brief moment to detect EOF and invalidate epoch 1.
    for _ in 0..50 {
        if producer
            .control_snapshot()
            .is_some_and(|s| s.state == Some(ControlState::Invalid))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let snap1 = producer.control_snapshot().expect("ctrl1");
    assert_eq!(snap1.state, Some(ControlState::Invalid));
    assert_eq!(snap1.fatal_code, Invalidation::SourceChanged.code());

    // Reconnect and re-register with previous_epoch=1 -> new epoch 2 starts CatchingUp (NOT Ready).
    let mut owner2 =
        IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("connect2");
    let (src2, lims2) = owner2.hello().expect("hello2");
    let src2_digest = domain_hash("source", &encode_source(&src2));
    // Wrong source_digest (simulating schema/source mismatch) is rejected.
    let err = owner2
        .register_manifest([0xff; 32], 1, lims2, &standard_manifest())
        .expect_err("wrong source_digest rejected");
    assert_eq!(err.0, IpcErrorCode::SourceChanged);

    let mut owner3 =
        IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("connect3");
    let _ = owner3.hello().expect("hello3");
    let ack2 = owner3
        .register_manifest(src2_digest, 1, lims2, &standard_manifest())
        .expect("register epoch 2");
    assert_eq!(ack2.coverage.coverage_epoch, 2);
    let snap2 = producer.control_snapshot().expect("ctrl2");
    assert_eq!(snap2.state, Some(ControlState::CatchingUp));
    assert_eq!(snap2.latest_generation, 0);

    // Reload: a new PublicationProducer has a distinct source_uuid and requires fresh registration.
    let td_reload = TestDir::new("reload");
    let producer_reloaded = start_producer(
        &td_reload,
        43,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    assert_ne!(
        producer.registry().source().source_uuid,
        producer_reloaded.registry().source().source_uuid
    );
    assert!(producer_reloaded.active_epoch().is_none());
}

#[test]
fn intake_retention_scratch_and_control_limits_fail_closed() {
    // 1. intake_bytes overflow
    {
        let td = TestDir::new("lim-intake");
        let mut lim = Limits::hard_limits();
        lim.intake_bytes = 300;
        let producer = start_producer(
            &td,
            50,
            lim,
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let _ack = register_epoch(&producer, standard_manifest(), 0, lim);
        let err = commit_account(
            &producer,
            10,
            10,
            [0x01; 32],
            [0x02; 32],
            10,
            false,
            0,
            &[0xab; 512],
            1,
            None,
            1000,
        )
        .expect_err("intake_bytes overflow");
        assert!(matches!(
            err,
            PublicationError::ResourceLimit {
                resource: "intake_bytes",
                ..
            }
        ));
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ResourceLimit.code());
        assert_eq!(snap.latest_generation, 0);
    }

    // 2. retained_delta_bytes overflow
    {
        let td = TestDir::new("lim-delta");
        let mut lim = Limits::hard_limits();
        lim.retained_delta_bytes = 512;
        let producer = start_producer(
            &td,
            51,
            lim,
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let _ack = register_epoch(&producer, standard_manifest(), 0, lim);
        let _ = commit_account(
            &producer,
            10,
            10,
            [0x01; 32],
            [0x02; 32],
            10,
            false,
            0,
            &[0xcd; 400],
            1,
            None,
            1000,
        );
        producer.flush().expect("flush");
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ResourceLimit.code());
        assert_eq!(snap.latest_generation, 0);
    }

    // 3. publisher_scratch_bytes overflow
    {
        let td = TestDir::new("lim-scratch");
        let mut extra = ExtraBudgetCaps::hard_caps();
        extra.publisher_scratch_bytes = 64;
        let producer = start_producer(
            &td,
            52,
            Limits::hard_limits(),
            extra,
            ProducerTimingConfig::default(),
            false,
        );
        producer.observe_callback(9);
        let _ack = register_epoch(&producer, standard_manifest(), 0, Limits::hard_limits());
        complete_bank_events(
            &producer,
            10,
            10,
            9,
            [10u8; 32],
            [9u8; 32],
            &[],
            0,
            0,
            true,
            now_ns() + 10_000,
        );
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ResourceLimit.code());
        assert_eq!(snap.latest_generation, 0);
    }

    // 4. control_queue_bytes overflow (independent 1 MiB control reserve)
    {
        let td = TestDir::new("lim-ctrl");
        let mut extra = ExtraBudgetCaps::hard_caps();
        extra.control_queue_bytes = 64; // smaller than a single ReconstructionReceipt + overhead
        let producer = start_producer(
            &td,
            53,
            Limits::hard_limits(),
            extra,
            ProducerTimingConfig::default(),
            false,
        );
        let _ack = register_epoch(&producer, standard_manifest(), 0, Limits::hard_limits());
        let err = producer
            .on_reconstructed(ReconstructionReceipt {
                slot: 10,
                bank_id: 10,
                parent_slot: 9,
                sysvar_mask: 0x0f,
                footer_required: false,
                footer_present: false,
                tx_count: 0,
                entry_count: 0,
                blockmeta_digest: [0u8; 32],
                footer_digest: [0u8; 32],
            })
            .expect_err("control_queue_bytes overflow");
        assert!(matches!(
            err,
            PublicationError::ResourceLimit {
                resource: "control_queue_bytes",
                ..
            }
        ));
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ResourceLimit.code());
        assert_eq!(snap.latest_generation, 0);
    }

    // 5. retained_publications overflow when pinned old generation prevents eviction
    {
        let td = TestDir::new("lim-retpub");
        let mut lim = Limits::hard_limits();
        lim.retained_publications = 1;
        let producer = start_producer(
            &td,
            54,
            lim,
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, lim);
        let active = producer.active_epoch().expect("active");
        let gen1_bytes_before = fs::read(active.generation_path(1)).expect("read gen 1");
        let _pin = active
            .pin_generation(77, &producer.registry().source_digest(), 1, &[0u8; 32])
            .expect("pin gen 1");

        // Completing bank 101 tries to publish gen 2 while gen 1 is pinned and cap=1 -> ResourceLimit!
        complete_bank_events(
            &producer,
            101,
            101,
            100,
            [101u8; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 40_000,
        );
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ResourceLimit.code());
        assert_eq!(snap.latest_generation, 1);
        assert_eq!(
            fs::read(active.generation_path(1)).expect("gen 1 untouched"),
            gen1_bytes_before,
            "pinned generation file must never be overwritten"
        );
        assert_eq!(ack.coverage.coverage_epoch, 1);
    }
}

#[test]
fn completion_deadline_does_not_extend_on_progress() {
    let td = TestDir::new("deadline");
    let timing = ProducerTimingConfig {
        completion_deadline_ns: 50_000_000, // 50ms
        fence_drain_deadline_ns: 1_000_000_000,
        heartbeat_interval_ns: 50_000_000,
        ..ProducerTimingConfig::default()
    };
    let producer = start_producer(
        &td,
        55,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        timing,
        false,
    );
    let _ack = register_epoch(&producer, standard_manifest(), 0, Limits::hard_limits());

    let t0 = monotonic_now_ns().expect("mono");
    producer
        .on_created_bank(10, 10, Some(9), t0)
        .expect("cb at t0");
    // Partial progress at t0 + 20ms and t0 + 40ms must NOT reset the deadline.
    commit_account(
        &producer,
        10,
        10,
        [0x01; 32],
        [0x02; 32],
        10,
        false,
        0,
        &[1],
        1,
        None,
        t0 + 20_000_000,
    )
    .expect("progress 1");
    producer
        .on_transaction(10, 10, 0, [1u8; 64], false, false, t0 + 40_000_000)
        .expect("progress 2");
    producer.flush().expect("flush");
    assert_eq!(
        producer.control_snapshot().expect("ctrl").state,
        Some(ControlState::CatchingUp)
    );

    // Advance clock past t0 + 50ms -> immediate CompletionTimeout!
    producer
        .tick_deadlines_at(t0 + 55_000_000)
        .expect("tick deadline");
    let snap = producer.control_snapshot().expect("ctrl after deadline");
    assert_eq!(snap.state, Some(ControlState::Invalid));
    assert_eq!(snap.fatal_code, Invalidation::CompletionTimeout.code());
    assert_eq!(snap.latest_generation, 0);
}

#[test]
fn late_key_callback_revokes_before_next_seal() {
    let td = TestDir::new("freshness");
    let producer = start_producer(
        &td,
        56,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        true,
    );
    let (ack, manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    let active = producer.active_epoch().expect("active");
    let client_cfg = PublicationClientConfig::with_defaults(
        active.coverage_dir.clone(),
        td.sock_path.clone(),
        producer.registry().source().source_uuid,
        producer.registry().source().os_boot_id,
        ack.coverage.coverage_epoch,
    );
    let client = PublicationClient::connect(client_cfg).expect("connect U1 PublicationClient");
    let ls_manifest = LsManifest::new(manifest, &Limits::hard_limits()).expect("ls manifest");
    let snapshot = client.acquire_latest(&ls_manifest).expect("acquire gen 1");

    // Verify account contents & initial freshness before any new callback on [0x01; 32].
    match snapshot.account(&[0x01; 32]).expect("lookup k1") {
        FrozenAccountRef::Present(a) => assert_eq!(a.lamports, 42),
        FrozenAccountRef::Absent(_) => panic!("expected k1 Present"),
    }
    snapshot
        .check_freshness(&[[0x01; 32]])
        .expect("fresh before next callback");

    // Deliver a single callback for [0x01; 32] on unsealed bank 101 (no BlockMeta/Processed yet).
    commit_account(
        &producer,
        101,
        101,
        [0x01; 32],
        [0x02; 32],
        43,
        true,
        9,
        &[0x00, 0x01, 0xff],
        12,
        None,
        now_ns() + 50_000,
    )
    .expect("new callback on unsealed bank 101");

    // Freshness check MUST fail immediately BEFORE bank 101 seals!
    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        1
    );
    let err = snapshot
        .check_freshness(&[[0x01; 32]])
        .expect_err("must be stale immediately upon callback");
    assert!(matches!(err, SnapshotError::SnapshotStale { .. }));
    assert_eq!(
        producer.control_snapshot().expect("ctrl").state,
        Some(ControlState::Ready),
        "normal freshness staleness does not destroy Ready epoch"
    );
}

#[test]
fn ls_off_on_and_failed_preserve_shm_grpc_and_b_projection() {
    #[derive(Debug, PartialEq)]
    enum BProjectionFrame {
        OrderCoverageAck {
            protocol_version: Option<u32>,
            request_version: Option<u64>,
            request_sha256: Vec<u8>,
            tracked_keys_sha256: Vec<u8>,
            keys: Vec<OrderKeyCoverage>,
            active_from_slot: Option<u64>,
            previous_epoch: Option<Vec<u8>>,
            previous_epoch_seal_sha256: Option<Vec<u8>>,
            observed_callback_slot_high_watermark: Option<u64>,
            owner_exemption_update_sha256: Vec<u8>,
            capabilities: Option<OrderCapabilities>,
            canonical_wire_bytes: Vec<u8>,
        },
        TrackedHistoryAck {
            protocol_version: Option<u32>,
            request_version: Option<u64>,
            request_sha256: Vec<u8>,
            tracked_keys_sha256: Vec<u8>,
            keys: Vec<OrderKeyCoverage>,
            observed_callback_slot_high_watermark: Option<u64>,
            registration_generation: Option<u64>,
            previous_epoch: Option<Vec<u8>>,
            previous_history_epoch_seal_sha256: Option<Vec<u8>>,
            capabilities: Option<HistoryCapabilities>,
            switch_slot: Option<u64>,
            source_limits: Option<TrackedHistoryLimits>,
            canonical_wire_bytes: Vec<u8>,
        },
        OrderSlotSeal {
            protocol_version: Option<u32>,
            request_version: Option<u64>,
            slot: Option<u64>,
            bank_id: Option<u64>,
            event_count: Option<u64>,
            first_source_seq: Option<u64>,
            last_source_seq: Option<u64>,
            ordered_events_sha256: Vec<u8>,
            confirmed_update_sha256: Vec<u8>,
            block_meta_update_sha256: Vec<u8>,
            observed_transaction_count: Option<u64>,
            executed_transaction_count: Option<u64>,
            complete_bank: Option<bool>,
            canonical_wire_bytes: Vec<u8>,
        },
    }

    #[derive(Debug, PartialEq)]
    struct GrpcReadyBlockFull {
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
        commitment: String,
        meta_blockhash: String,
        meta_parent_blockhash: String,
        meta_executed_txs: u64,
        meta_entries: u64,
        messages_full: Vec<String>,
    }

    #[derive(Debug, PartialEq)]
    struct ProjectionSnapshot {
        /// Every single byte of the SHM v1 file EXCEPT the 8-byte monotonic/wall
        /// `ShmHeader.writer_heartbeat` field (offset 32..40), which is checked separately
        /// for non-zero monotonic progression. All other header bytes (magic, format_version,
        /// num_slots, _pad0, global_solana_slot, writer_pid, ready, _reserved), offset table,
        /// and account slot bytes are compared byte-for-byte.
        shm_v1_bytes_except_heartbeat: Vec<u8>,
        shm_v1_global_slot: u64,
        grpc_ready_blocks: Vec<GrpcReadyBlockFull>,
        b_frames: Vec<BProjectionFrame>,
        b_budget_after_register: usize,
        b_budget_after_bank_attach: usize,
        b_budget_after_complete: usize,
        b_budget_after_drop: usize,
        b_history_enabled_after_close: bool,
    }

    /// Probes the exact remaining byte capacity of `HistoryRegistry` via binary search
    /// (zero production changes, 1-byte precision; review §3).
    fn probe_history_remaining_budget(history: &HistoryRegistry) -> usize {
        let mut lo: usize = 0;
        let mut hi: usize = history.limits.retained_bytes;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if let Ok(lease) = history.reserve(mid) {
                drop(lease);
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }

    fn run_projection_scenario(mode: &str) -> (ProjectionSnapshot, u64) {
        let td = TestDir::new(&format!("proj-{mode}"));
        let shm_path = td.root.join("v1.shm");
        let k1 = [0x01; 32];
        let k1_pk = Pubkey::new_from_array(k1);
        let owner_pk = Pubkey::new_from_array([0x02; 32]);
        let fixed_ts = Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        };

        // 1. Legacy SHM v1 writer
        let shm_writer = ShmWriter::create(&ShmConfig {
            shm_path: shm_path.to_string_lossy().into_owned(),
            accounts: vec![k1],
            capacities: vec![64],
        })
        .expect("create v1 shm");
        shm_writer.set_ready();

        // 2. Optional LS-B producer (off / healthy / failed-overflow)
        let producer = match mode {
            "off" => None,
            "on" => {
                let p = start_producer(
                    &td,
                    60,
                    Limits::hard_limits(),
                    ExtraBudgetCaps::hard_caps(),
                    ProducerTimingConfig::default(),
                    false,
                );
                let (_ack, _m) = bootstrap_ready_at_slot_100(&p, Limits::hard_limits());
                Some(p)
            }
            "failed" => {
                let mut lim = Limits::hard_limits();
                lim.intake_bytes = 300;
                let p = start_producer(
                    &td,
                    61,
                    lim,
                    ExtraBudgetCaps::hard_caps(),
                    ProducerTimingConfig::default(),
                    false,
                );
                let _ack = register_epoch(&p, standard_manifest(), 0, lim);
                let _ = p.invalidate(Invalidation::ResourceLimit);
                Some(p)
            }
            other => panic!("unexpected mode {other}"),
        };

        // 3. Real BlockMachineStorage + HistoryRegistry + OrderSession + HistorySession
        let history = Arc::new(HistoryRegistry::default());
        let mut block_machine = BlockMachineStorage::new(64);
        block_machine.set_history(Some(Arc::clone(&history)));
        block_machine.set_publication(producer.as_ref().map(Arc::clone));

        // Register paired CONFIRMED B session (order + tracked history).
        let mut order_req = SubscribeRequestOrderWrites {
            protocol_version: Some(1),
            request_version: Some(1),
            tracked_keys: vec![k1.to_vec()],
            ..Default::default()
        };
        order_req.request_sha256 =
            yellowstone_grpc_geyser::order_protocol::request_digest(&order_req);
        let mut hist_req = SubscribeRequestTrackedHistory {
            protocol_version: Some(1),
            request_version: Some(1),
            tracked_keys: vec![k1.to_vec()],
            order_request_sha256: order_req.request_sha256.clone(),
            ..Default::default()
        };
        hist_req.request_sha256 =
            yellowstone_grpc_geyser::history_protocol::request_digest(&hist_req);
        let sub_req = SubscribeRequest {
            commitment: Some(1),
            order_writes: Some(order_req),
            tracked_account_history: Some(hist_req),
            accounts: HashMap::from([(
                "a".to_owned(),
                SubscribeRequestFilterAccounts {
                    account: vec![k1_pk.to_string()],
                    include_owner_rejected: Some(true),
                    ..Default::default()
                },
            )]),
            slots: HashMap::from([(
                "s".to_owned(),
                SubscribeRequestFilterSlots {
                    interslot_updates: Some(true),
                    ..Default::default()
                },
            )]),
            blocks_meta: HashMap::from([("m".to_owned(), SubscribeRequestFilterBlocksMeta {})]),
            ..Default::default()
        };
        let owner_ack = yellowstone_grpc_geyser::order_protocol::wrap(
            subscribe_update::UpdateOneof::OwnerRejectExemption(
                SubscribeUpdateOwnerRejectExemption {
                    accounts: vec![OwnerRejectExemptAccount {
                        pubkey: k1_pk.to_string(),
                        active_from_slot: 100,
                    }],
                    owner_reject: vec![],
                },
            ),
            fixed_ts,
        );

        let mut b_frames: Vec<BProjectionFrame> = Vec::new();
        let mut order_stream_id: Option<Vec<u8>> = None;
        let mut order_epoch_id: Option<Vec<u8>> = None;
        let mut last_raw_order_ack_sha256: Option<Vec<u8>> = None;
        let mut order_session = OrderSession::default();
        let mut history_session = HistorySession::default();
        let mut push_b = |u: yellowstone_grpc_geyser::plugin::filter::message::FilteredUpdate| {
            use prost::Message as _;
            use sha2::Digest as _;
            let raw_bytes = u.encode_to_vec();
            let upd = u.as_subscribe_update();
            assert!(
                upd.created_at.is_some(),
                "B control frame must carry wall-clock created_at"
            );
            // Build canonical wire bytes by zeroing ONLY the non-deterministic per-session
            // wall-clock timestamp (`created_at`) and random 16-byte session UUIDs (which are
            // explicitly validated above/below), preserving every other wire byte and tag.
            let mut canonical_upd = upd.clone();
            canonical_upd.created_at = None;
            match upd.update_oneof.as_ref().expect("update_oneof") {
                subscribe_update::UpdateOneof::OrderCoverageAck(a) => {
                    let ctx = a.context.as_ref().expect("order ctx");
                    assert_eq!(ctx.source_stream_id.len(), 16);
                    assert_eq!(ctx.source_epoch.len(), 16);
                    assert_ne!(ctx.source_stream_id, vec![0u8; 16]);
                    assert_ne!(ctx.source_epoch, vec![0u8; 16]);
                    if order_stream_id.is_none() {
                        order_stream_id = Some(ctx.source_stream_id.clone());
                        order_epoch_id = Some(ctx.source_epoch.clone());
                    }
                    last_raw_order_ack_sha256 = Some(sha2::Sha256::digest(&raw_bytes).to_vec());
                    if let Some(subscribe_update::UpdateOneof::OrderCoverageAck(ca)) =
                        canonical_upd.update_oneof.as_mut()
                    {
                        if let Some(c) = ca.context.as_mut() {
                            c.source_stream_id.fill(0);
                            c.source_epoch.fill(0);
                        }
                    }
                    b_frames.push(BProjectionFrame::OrderCoverageAck {
                        protocol_version: ctx.protocol_version,
                        request_version: ctx.request_version,
                        request_sha256: a.request_sha256.clone(),
                        tracked_keys_sha256: a.tracked_keys_sha256.clone(),
                        keys: a.keys.clone(),
                        active_from_slot: a.active_from_slot,
                        previous_epoch: a.previous_epoch.clone(),
                        previous_epoch_seal_sha256: a.previous_epoch_seal_sha256.clone(),
                        observed_callback_slot_high_watermark: a
                            .observed_callback_slot_high_watermark,
                        owner_exemption_update_sha256: a.owner_exemption_update_sha256.clone(),
                        capabilities: a.capabilities.clone(),
                        canonical_wire_bytes: canonical_upd.encode_to_vec(),
                    });
                }
                subscribe_update::UpdateOneof::TrackedHistoryAck(a) => {
                    let ctx = a.context.as_ref().expect("history ctx");
                    assert_eq!(ctx.source_stream_id.len(), 16);
                    assert_eq!(ctx.source_epoch.len(), 16);
                    assert_ne!(ctx.source_stream_id, vec![0u8; 16]);
                    assert_ne!(ctx.source_epoch, vec![0u8; 16]);
                    assert_eq!(
                        Some(a.order_coverage_ack_sha256.clone()),
                        last_raw_order_ack_sha256,
                        "TrackedHistoryAck must bind to exact unmodified OrderCoverageAck wire digest"
                    );
                    if let Some(subscribe_update::UpdateOneof::TrackedHistoryAck(ca)) =
                        canonical_upd.update_oneof.as_mut()
                    {
                        if let Some(c) = ca.context.as_mut() {
                            c.source_stream_id.fill(0);
                            c.source_epoch.fill(0);
                        }
                        ca.order_coverage_ack_sha256.fill(0);
                    }
                    b_frames.push(BProjectionFrame::TrackedHistoryAck {
                        protocol_version: ctx.protocol_version,
                        request_version: ctx.request_version,
                        request_sha256: a.request_sha256.clone(),
                        tracked_keys_sha256: a.tracked_keys_sha256.clone(),
                        keys: a.keys.clone(),
                        observed_callback_slot_high_watermark: a
                            .observed_callback_slot_high_watermark,
                        registration_generation: a.registration_generation,
                        previous_epoch: a.previous_epoch.clone(),
                        previous_history_epoch_seal_sha256: a
                            .previous_history_epoch_seal_sha256
                            .clone(),
                        capabilities: a.capabilities.clone(),
                        switch_slot: a.switch_slot,
                        source_limits: a.source_limits,
                        canonical_wire_bytes: canonical_upd.encode_to_vec(),
                    });
                }
                subscribe_update::UpdateOneof::OrderSlotSeal(s) => {
                    let ctx = s.context.as_ref().expect("seal ctx");
                    assert_eq!(Some(ctx.source_stream_id.clone()), order_stream_id);
                    assert_eq!(Some(ctx.source_epoch.clone()), order_epoch_id);
                    if let Some(subscribe_update::UpdateOneof::OrderSlotSeal(cs)) =
                        canonical_upd.update_oneof.as_mut()
                    {
                        if let Some(c) = cs.context.as_mut() {
                            c.source_stream_id.fill(0);
                            c.source_epoch.fill(0);
                        }
                    }
                    b_frames.push(BProjectionFrame::OrderSlotSeal {
                        protocol_version: ctx.protocol_version,
                        request_version: ctx.request_version,
                        slot: s.slot,
                        bank_id: s.bank_id,
                        event_count: s.event_count,
                        first_source_seq: s.first_source_seq,
                        last_source_seq: s.last_source_seq,
                        ordered_events_sha256: s.ordered_events_sha256.clone(),
                        confirmed_update_sha256: s.confirmed_update_sha256.clone(),
                        block_meta_update_sha256: s.block_meta_update_sha256.clone(),
                        observed_transaction_count: s.observed_transaction_count,
                        executed_transaction_count: s.executed_transaction_count,
                        complete_bank: s.complete_bank,
                        canonical_wire_bytes: canonical_upd.encode_to_vec(),
                    });
                }
                other => {
                    panic!("unexpected B frame variant in projection scenario: {other:?}");
                }
            }
            Ok(())
        };

        let wm_atomic = AtomicU64::new(100);
        let order_limits =
            yellowstone_grpc_geyser::plugin::filter::limits::FilterLimitsOrder::default();
        order_session
            .request(&sub_req, &owner_ack, 100, &mut push_b)
            .expect("order request");
        history_session
            .request(
                &sub_req,
                &owner_ack,
                &history,
                &wm_atomic,
                &order_limits,
                &mut push_b,
            )
            .expect("history request");
        let (hist_watch, hist_plan) = history
            .register(
                vec![OrderKeyCoverage {
                    pubkey: k1.to_vec(),
                    active_from_slot: None,
                    owner_exempt_active_from_slot: Some(100),
                }],
                100,
            )
            .expect("register history watch");
        let b_budget_after_register = probe_history_remaining_budget(&history);

        // Feed deterministic bank 101 through legacy SHM v1, B history ingress, BlockMachineStorage,
        // and (if enabled) LS-B producer.
        let slot = 101u64;
        let bank_id = 101u64;
        let bh_101 = bs58::encode([101u8; 32]).into_string();
        let bh_100 = bs58::encode([100u8; 32]).into_string();

        if let Some(ref p) = producer {
            let _ = p.on_created_bank(slot, bank_id, Some(100), now_ns() + 40_000);
        }
        block_machine.add(Message::Slot(Arc::new(MessageSlot {
            slot,
            parent: Some(100),
            status: SlotStatus::CreatedBank,
            dead_error: None,
            created_at: fixed_ts,
            bank_id: Some(bank_id),
        })));

        let clk = clock_data(slot);
        for (i, &sysvar_pk) in MUST_HAVE_SYSVAR_ACCOUNTS.iter().enumerate() {
            let data = if sysvar_pk.to_bytes() == CLOCK_SYSVAR_KEY {
                clk.clone()
            } else {
                vec![1u8; 8]
            };
            if let Some(ref p) = producer {
                let _ = commit_account(
                    p,
                    slot,
                    bank_id,
                    sysvar_pk.to_bytes(),
                    SYSVAR_OWNER,
                    1,
                    false,
                    0,
                    &data,
                    slot * 10 + i as u64,
                    None,
                    now_ns() + 40_010 + i as u64,
                );
            }
            block_machine.add(Message::Account(Arc::new(MessageAccount {
                account: MessageAccountInfo {
                    pubkey: sysvar_pk,
                    lamports: 1,
                    owner: Pubkey::new_from_array(SYSVAR_OWNER),
                    executable: false,
                    rent_epoch: 0,
                    data: bytes::Bytes::from(data),
                    write_version: slot * 10 + i as u64,
                    txn_signature: None,
                    pre_encoded: std::sync::OnceLock::new(),
                },
                slot,
                is_startup: false,
                owner_reject_exempt: false,
                bank_id: Some(bank_id),
                created_at: fixed_ts,
            })));
        }

        let k1_data = vec![0x11, 0x22, 0x33, 0x44];
        let mut hist_ing = history.enter(slot, Some(bank_id), Some(k1), false, false, true);
        if let Some(ref p) = producer {
            let _ = commit_account(
                p,
                slot,
                bank_id,
                k1,
                owner_pk.to_bytes(),
                888,
                false,
                5,
                &k1_data,
                501,
                None,
                now_ns() + 40_020,
            );
        }
        let owner_bytes = owner_pk.to_bytes();
        shm_writer
            .write_account(&k1, &owner_bytes, 888, false, 5, &k1_data, slot)
            .expect("v1 shm write");
        let msg_acc = Arc::new(MessageAccount {
            account: MessageAccountInfo {
                pubkey: k1_pk,
                lamports: 888,
                owner: owner_pk,
                executable: false,
                rent_epoch: 5,
                data: bytes::Bytes::from(k1_data),
                write_version: 501,
                txn_signature: None,
                pre_encoded: std::sync::OnceLock::new(),
            },
            slot,
            is_startup: false,
            owner_reject_exempt: false,
            bank_id: Some(bank_id),
            created_at: fixed_ts,
        });
        hist_ing.attach(&msg_acc);
        drop(hist_ing);
        let b_budget_after_bank_attach = probe_history_remaining_budget(&history);
        block_machine.add(Message::Account(msg_acc));

        if let Some(ref p) = producer {
            let _ = p.close_accounts(BankMeta {
                slot,
                bank_id,
                parent_slot: 100,
                last_blockhash: [101u8; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: now_ns() + 40_030,
            });
        }
        block_machine.add(Message::BlockMeta(Arc::new(
            MessageBlockMeta::from_update_oneof(
                SubscribeUpdateBlockMeta {
                    slot,
                    blockhash: bh_101,
                    rewards: None,
                    block_time: None,
                    block_height: None,
                    parent_slot: 100,
                    parent_blockhash: bh_100,
                    executed_transaction_count: 0,
                    entries_count: 0,
                    bank_id,
                },
                fixed_ts,
            ),
        )));

        shm_writer.update_global_slot(slot);
        if let Some(ref p) = producer {
            let _ = p.on_processed(slot, bank_id, Some(100), now_ns() + 40_040);
            let _ = p.on_confirmed(slot, bank_id, Some(100), now_ns() + 40_050);
        }
        block_machine.add(Message::Slot(Arc::new(MessageSlot {
            slot,
            parent: Some(100),
            status: SlotStatus::Processed,
            dead_error: None,
            created_at: fixed_ts,
            bank_id: Some(bank_id),
        })));
        block_machine.add(Message::Slot(Arc::new(MessageSlot {
            slot,
            parent: Some(100),
            status: SlotStatus::Confirmed,
            dead_error: None,
            created_at: fixed_ts,
            bank_id: Some(bank_id),
        })));

        let mut grpc_ready_blocks = Vec::new();
        while let Some((upd, frozen)) = block_machine.pop_ready_block() {
            let meta = frozen.get_block_meta();
            // Serialize the FULL gRPC message sequence in exact emission order (no lossy summary).
            let messages_full: Vec<String> = frozen
                .messages()
                .iter()
                .map(|m| match m {
                    Message::Account(a) => format!(
                        "Account(slot={},bank={:?},pk={},owner={},lamports={},exec={},rent={},wv={},sig={:?},data={:02x?},exempt={},ts={}:{})",
                        a.slot,
                        a.bank_id,
                        a.account.pubkey,
                        a.account.owner,
                        a.account.lamports,
                        a.account.executable,
                        a.account.rent_epoch,
                        a.account.write_version,
                        a.account.txn_signature,
                        &a.account.data[..],
                        a.owner_reject_exempt,
                        a.created_at.seconds,
                        a.created_at.nanos
                    ),
                    Message::BlockMeta(bm) => format!(
                        "BlockMeta(slot={},bank={},parent={},bh={},pbh={},tx={},ent={},ts={}:{})",
                        bm.slot,
                        bm.bank_id,
                        bm.parent_slot,
                        bm.blockhash,
                        bm.parent_blockhash,
                        bm.executed_transaction_count,
                        bm.entries_count,
                        bm.created_at.seconds,
                        bm.created_at.nanos
                    ),
                    Message::Slot(s) => format!(
                        "Slot(slot={},parent={:?},bank={:?},status={:?},ts={}:{})",
                        s.slot,
                        s.parent,
                        s.bank_id,
                        s.status,
                        s.created_at.seconds,
                        s.created_at.nanos
                    ),
                    other => format!("Other({other:?})"),
                })
                .collect();
            grpc_ready_blocks.push(GrpcReadyBlockFull {
                slot: upd.slot,
                bank_id: upd.bank_id,
                parent_slot: upd.parent_slot,
                commitment: format!("{:?}", upd.commitment),
                meta_blockhash: meta.blockhash.clone(),
                meta_parent_blockhash: meta.parent_blockhash.clone(),
                meta_executed_txs: meta.executed_transaction_count,
                meta_entries: meta.entries_count,
                messages_full,
            });
            if upd.commitment == solana_commitment_config::CommitmentLevel::Confirmed {
                history.authoritative((upd.slot, upd.bank_id));
                let group = BankGroup::from_block(&frozen.get_message_block());
                let block_meta = frozen.get_block_meta();
                let confirmed_slot = Arc::new(MessageSlot {
                    slot: upd.slot,
                    parent: upd.parent_slot,
                    status: SlotStatus::Confirmed,
                    dead_error: None,
                    created_at: fixed_ts,
                    bank_id: Some(upd.bank_id),
                });
                let meta_upd = yellowstone_grpc_geyser::plugin::filter::message::FilteredUpdate::new(
                    yellowstone_grpc_geyser::plugin::filter::message::FilteredUpdateFilters::new(),
                    yellowstone_grpc_geyser::plugin::filter::message::FilteredUpdateOneof::BlockMeta(
                        Arc::clone(&block_meta),
                    ),
                    fixed_ts,
                );
                let slot_upd = yellowstone_grpc_geyser::plugin::filter::message::FilteredUpdate::new(
                    yellowstone_grpc_geyser::plugin::filter::message::FilteredUpdateFilters::new(),
                    yellowstone_grpc_geyser::plugin::filter::message::FilteredUpdateOneof::slot(
                        (*confirmed_slot).clone(),
                    ),
                    fixed_ts,
                );
                order_session
                    .begin(group, &mut push_b)
                    .expect("order begin");
                order_session
                    .observe_sent(&Message::BlockMeta(block_meta), &[meta_upd], &mut push_b)
                    .expect("order meta");
                order_session
                    .observe_sent(&Message::Slot(confirmed_slot), &[slot_upd], &mut push_b)
                    .expect("order slot");
                order_session
                    .end(upd.slot, upd.bank_id, upd.slot, &mut push_b)
                    .expect("order end");
                let (versions, cb_count) = hist_watch
                    .versions((upd.slot, upd.bank_id), &hist_plan)
                    .expect("history watch versions");
                assert_eq!(cb_count, 1);
                assert_eq!(versions.len(), 1);
                assert_eq!(versions[0].account.account.lamports, 888);
                assert_eq!(versions[0].account.account.write_version, 501);
                hist_watch
                    .complete((upd.slot, upd.bank_id))
                    .expect("complete history bank");
                history_session.tick(&mut push_b).expect("history tick");
            }
        }
        let b_budget_after_complete = probe_history_remaining_budget(&history);

        if let Some(ref p) = producer {
            p.flush().expect("flush ls");
            if mode == "on" {
                assert_eq!(p.control_snapshot().expect("ctrl").latest_generation, 2);
            } else if mode == "failed" {
                assert_eq!(
                    p.control_snapshot().expect("ctrl").state,
                    Some(ControlState::Invalid)
                );
            }
        }

        // Compare ALL SHM v1 bytes INCLUDING the first 64 header bytes (magic, format_version,
        // num_slots, _pad0, global_solana_slot, writer_pid, ready, _reserved), excluding ONLY
        // the exact 8-byte `ShmHeader.writer_heartbeat` wall-clock nanosecond field (which is
        // validated separately for non-zero monotonic progression).
        let mut v1_raw = fs::read(&shm_path).expect("read v1 shm bytes");
        assert!(v1_raw.len() >= std::mem::size_of::<solana_shm_accounts::layout::ShmHeader>());
        let hb_off = std::mem::offset_of!(solana_shm_accounts::layout::ShmHeader, writer_heartbeat);
        assert_eq!(hb_off, 32);
        let writer_hb_ns = u64::from_le_bytes(
            v1_raw[hb_off..hb_off + 8]
                .try_into()
                .expect("8-byte writer_heartbeat"),
        );
        v1_raw[hb_off..hb_off + 8].fill(0);
        let v1_reader =
            solana_shm_accounts::reader::ShmReader::open(shm_path.to_str().expect("path"))
                .expect("open v1 reader");
        let global_slot = v1_reader.global_solana_slot();
        drop(order_session);
        drop(history_session);
        drop(hist_watch);
        let b_budget_after_drop = probe_history_remaining_budget(&history);

        (
            ProjectionSnapshot {
                shm_v1_bytes_except_heartbeat: v1_raw,
                shm_v1_global_slot: global_slot,
                grpc_ready_blocks,
                b_frames,
                b_budget_after_register,
                b_budget_after_bank_attach,
                b_budget_after_complete,
                b_budget_after_drop,
                b_history_enabled_after_close: history.enabled(),
            },
            writer_hb_ns,
        )
    }

    let (off, off_hb) = run_projection_scenario("off");
    let (on, on_hb) = run_projection_scenario("on");
    let (failed, failed_hb) = run_projection_scenario("failed");

    assert!(off_hb > 0, "SHM v1 writer_heartbeat must be non-zero");
    assert!(
        on_hb >= off_hb && failed_hb >= on_hb,
        "SHM v1 writer_heartbeat must progress monotonically: off={off_hb} on={on_hb} failed={failed_hb}"
    );
    assert!(!off.grpc_ready_blocks.is_empty());
    assert!(!off.b_frames.is_empty());
    assert_eq!(off.shm_v1_global_slot, 101);
    assert_eq!(
        off, on,
        "LS ON must preserve ALL SHM v1 bytes (incl. header fields/padding), FULL gRPC message sequence, and FULL B ACK/wire/budgets"
    );
    assert_eq!(
        off, failed,
        "LS FAILED must preserve ALL SHM v1 bytes (incl. header fields/padding), FULL gRPC message sequence, and FULL B ACK/wire/budgets"
    );
}

#[test]
fn ipc_rejects_bad_peer_frame_path_and_request_order() {
    let td = TestDir::new("ipc-neg");

    // 1. Bad consumer_uid when unprivileged is rejected at startup.
    let wrong_uid = current_euid().wrapping_add(1);
    if current_euid() != 0 {
        let bad_cfg = PublicationRegistryConfig {
            data_root: td.root.join("bad-uid-shm"),
            consumer_uid: wrong_uid,
            source: make_source(70),
            configured_limits: Limits::hard_limits(),
            extra_caps: ExtraBudgetCaps::hard_caps(),
        };
        let err = PublicationProducer::start(bad_cfg, None, ProducerTimingConfig::default())
            .expect_err("non-root mismatching consumer_uid must fail startup");
        assert!(matches!(err, PublicationError::PeerRejected { .. }));
    }

    // 2. Symlink control socket path is rejected.
    let sym_sock = td.root.join("sym.sock");
    std::os::unix::fs::symlink(td.root.join("nonexistent"), &sym_sock).expect("create symlink");
    let sym_cfg = PublicationRegistryConfig {
        data_root: td.root.join("sym-shm"),
        consumer_uid: current_euid(),
        source: make_source(71),
        configured_limits: Limits::hard_limits(),
        extra_caps: ExtraBudgetCaps::hard_caps(),
    };
    let err = PublicationProducer::start(
        sym_cfg,
        Some(sym_sock.clone()),
        ProducerTimingConfig::default(),
    )
    .expect_err("symlink socket must be rejected");
    assert!(matches!(err, PublicationError::UnsafePath { .. }));
    let _ = fs::remove_file(&sym_sock);

    // Start valid IPC server with small control_frame_bytes for frame-limit testing.
    let mut lim = Limits::hard_limits();
    lim.control_frame_bytes = 2048;
    let producer = start_producer(
        &td,
        72,
        lim,
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        true,
    );

    // 3. Oversized frame (> control_frame_bytes - 48) is rejected.
    {
        let mut c = IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("conn");
        let bad_hdr = make_ipc_header(IpcOpcode::Hello.as_u16(), 1, 5000, 0);
        let (resp_hdr, resp_payload) = c.send_raw_frame(&bad_hdr, &[]).expect("error frame");
        assert_eq!(resp_hdr.opcode, 0xffff);
        let (code, _) =
            solana_shm_accounts::publication::control::decode_ipc_error_payload(&resp_payload)
                .expect("decode error");
        assert_eq!(code, IpcErrorCode::InvalidRequest);
    }

    // 4. Half-frame / truncated header EOF does not advance state or crash server.
    {
        let mut raw = UnixStream::connect(&td.sock_path).expect("raw connect");
        raw.write_all(&[b'L', b'S', b'B', b'I', b'P', b'C', b'0', b'2', 2, 0])
            .expect("partial write");
        raw.shutdown(std::net::Shutdown::Write).expect("half close");
    }

    // 5. Trailing path bytes smuggled into Hello / GetBankAnchor rejected with InvalidRequest.
    {
        let mut c = IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("conn");
        let smuggled = b"/etc/passwd";
        let hdr = make_ipc_header(IpcOpcode::Hello.as_u16(), 1, smuggled.len() as u64, 0);
        let (resp_hdr, resp_payload) = c.send_raw_frame(&hdr, smuggled).expect("error frame");
        assert_eq!(resp_hdr.opcode, 0xffff);
        let (code, _) =
            solana_shm_accounts::publication::control::decode_ipc_error_payload(&resp_payload)
                .expect("decode error");
        assert_eq!(code, IpcErrorCode::InvalidRequest);
    }

    // 6. Out-of-order / replayed request_id (sending request_id = 1 twice) rejected with InvalidRequest.
    {
        let mut c = IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("conn");
        let _ = c.hello().expect("first Hello req_id=1");
        let replay_hdr = make_ipc_header(IpcOpcode::Hello.as_u16(), 1, 0, 0);
        let (resp_hdr, resp_payload) = c.send_raw_frame(&replay_hdr, &[]).expect("error frame");
        assert_eq!(resp_hdr.opcode, 0xffff);
        let (code, _) =
            solana_shm_accounts::publication::control::decode_ipc_error_payload(&resp_payload)
                .expect("decode error");
        assert_eq!(code, IpcErrorCode::InvalidRequest);
    }

    // Verify server is still healthy after all negative attacks and serves a clean Hello.
    let mut clean =
        IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("clean conn");
    let (src, _lims) = clean.hello().expect("clean hello");
    assert_eq!(src.source_uuid, producer.registry().source().source_uuid);
    assert!(producer.active_epoch().is_none());
}

#[test]
fn heartbeat_default_is_100ms_and_encoding_preserves_resource_limit_classification() {
    // Review §4 / §2.1.6: default heartbeat interval must be exactly 100ms.
    assert_eq!(
        ProducerTimingConfig::default().heartbeat_interval_ns,
        100_000_000
    );

    // Review §4 / P1-14: encoding / verification failure caused by publication_file_bytes limit
    // must keep ResourceLimit classification instead of collapsing into SourceConflict.
    let td = TestDir::new("enc-reslim");
    let mut lim = Limits::hard_limits();
    lim.publication_file_bytes = 4096; // too small for full BootstrapRoot (8192 bytes)
    let producer = start_producer(
        &td,
        73,
        lim,
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    producer.observe_callback(97);
    let ack = register_epoch(&producer, standard_manifest(), 0, lim);
    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        now_ns() + 10_000,
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            42,
            true,
            9,
            &[0x00, 0x01, 0xfe],
            11,
            None,
        )],
        0,
        0,
        true,
        now_ns() + 20_000,
    );
    complete_bank_events(
        &producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        now_ns() + 30_000,
    );
    let manifest = standard_manifest();
    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        98,
        98,
        98,
        0,
        &manifest[0..1],
        &[Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd]))],
    );
    let b1 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        1,
        99,
        99,
        98,
        1,
        &manifest[1..2],
        &[None],
    );
    let b2 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        2,
        99,
        99,
        98,
        2,
        &manifest[2..3],
        &[Some((SYSVAR_OWNER, 1, false, 0, clock_data(99)))],
    );
    for batch in [b0, b1, b2] {
        producer.submit_baseline(batch).expect("submit baseline");
    }
    let err = producer
        .finish_baseline()
        .expect_err("oversized page must fail with ResourceLimit, not SourceConflict");
    assert!(
        matches!(
            err,
            PublicationError::ResourceLimit { .. }
                | PublicationError::Revoked {
                    reason: Invalidation::ResourceLimit,
                    ..
                }
        ),
        "expected ResourceLimit classification, got: {err:?}"
    );
    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(snap.state, Some(ControlState::Invalid));
    assert_eq!(snap.fatal_code, Invalidation::ResourceLimit.code());
    assert_eq!(snap.latest_generation, 0);
}

#[test]
fn p1_02_registration_after_sample_s_pause_never_misses_slot_gt_s_callback() {
    let td = TestDir::new("p102-reg-window");
    let producer = start_producer(
        &td,
        74,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    producer.observe_callback(99);

    // Pause registration AFTER sampling S=99 and BEFORE installing epoch + intake.
    let sampled_s = Arc::new(Barrier::new(2));
    let release_reg = Arc::new(Barrier::new(2));
    {
        let s_bar = Arc::clone(&sampled_s);
        let r_bar = Arc::clone(&release_reg);
        producer
            .registry()
            .set_after_sample_s_hook_for_test(Some(Arc::new(move || {
                s_bar.wait();
                r_bar.wait();
            })));
    }

    let prod_reg = Arc::clone(&producer);
    let reg_handle = std::thread::spawn(move || {
        register_epoch(&prod_reg, standard_manifest(), 0, Limits::hard_limits())
    });

    // Wait until registration has sampled S=99 inside the linearization lock.
    sampled_s.wait();

    // Launch a concurrent slot=100 (> S) account callback while intake is not yet installed.
    let prod_cb = Arc::clone(&producer);
    let cb_handle = std::thread::spawn(move || {
        let borrowed = BorrowedAccount {
            slot: 100,
            bank_id: 100,
            key: [0x01; 32],
            owner: [0x02; 32],
            lamports: 777,
            executable: false,
            rent_epoch: 1,
            data: &[0xde, 0xad, 0xbe, 0xef],
            write_version: 9,
            signature: None,
            callback_mono_ns: now_ns() + 10_000,
        };
        let ingress = prod_cb.admit_account(borrowed).expect("admit slot 100");
        assert!(
            ingress.is_tracked(),
            "slot > S callback must NEVER observe empty intake during registration"
        );
        let seq = ingress.ingress_seq().expect("assigned seq");
        let owned = OwnedAccount::from_borrowed(borrowed, seq).expect("owned");
        ingress.commit(owned).expect("commit slot 100");
        seq
    });

    // Give the callback thread time to hit the Dekker/lock barrier before releasing registration.
    std::thread::sleep(Duration::from_millis(15));
    release_reg.wait();

    let ack1 = reg_handle.join().expect("reg1 join");
    let cb_seq = cb_handle.join().expect("cb1 join");
    producer.registry().set_after_sample_s_hook_for_test(None);

    assert_eq!(ack1.coverage.coverage_epoch, 1);
    assert_eq!(ack1.coverage.activation_slot_exclusive, 99);
    assert!(cb_seq > ack1.coverage.activation_seq);

    // Complete bank 100 and confirm the concurrently admitted account was retained.
    producer
        .on_created_bank(100, 100, Some(99), now_ns() + 10_010)
        .expect("cb 100");
    feed_four_sysvars(&producer, 100, 100, now_ns() + 10_020);
    producer
        .close_accounts(BankMeta {
            slot: 100,
            bank_id: 100,
            parent_slot: 99,
            last_blockhash: [100u8; 32],
            parent_last_blockhash: [99u8; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: now_ns() + 10_030,
        })
        .expect("close 100");
    producer
        .on_processed(100, 100, Some(99), now_ns() + 10_040)
        .expect("proc 100");
    producer
        .on_reconstructed(ReconstructionReceipt {
            slot: 100,
            bank_id: 100,
            parent_slot: 99,
            sysvar_mask: 0x0f,
            footer_required: false,
            footer_present: false,
            tx_count: 0,
            entry_count: 0,
            blockmeta_digest: hash_block_meta_fields(100, 100, 99, [100u8; 32], [99u8; 32], 0, 0),
            footer_digest: [0u8; 32],
        })
        .expect("receipt 100");
    let st = producer
        .query_bank_status((100, 100))
        .expect("query 100")
        .expect("epoch");
    assert!(st.target_completed);
    let summary = st.summary.expect("summary 100");
    let acc = summary
        .delta_accounts
        .iter()
        .find(|a| a.record.key == [0x01; 32])
        .expect("concurrently admitted account must be retained in epoch 1");
    assert_eq!(acc.record.lamports, 777);

    // Re-registration across epochs: invalidate epoch 1, observe slot 110, pause after sampling S2=110.
    producer
        .invalidate(Invalidation::CoverageChanged)
        .expect("invalidate epoch 1");
    producer.observe_callback(110);

    let sampled_s2 = Arc::new(Barrier::new(2));
    let release_reg2 = Arc::new(Barrier::new(2));
    {
        let s_bar = Arc::clone(&sampled_s2);
        let r_bar = Arc::clone(&release_reg2);
        producer
            .registry()
            .set_after_sample_s_hook_for_test(Some(Arc::new(move || {
                s_bar.wait();
                r_bar.wait();
            })));
    }
    let prod_reg2 = Arc::clone(&producer);
    let reg2_handle = std::thread::spawn(move || {
        register_epoch(&prod_reg2, standard_manifest(), 1, Limits::hard_limits())
    });
    sampled_s2.wait();

    let prod_cb2 = Arc::clone(&producer);
    let cb2_handle = std::thread::spawn(move || {
        let borrowed = BorrowedAccount {
            slot: 111,
            bank_id: 111,
            key: [0x01; 32],
            owner: [0x02; 32],
            lamports: 888,
            executable: false,
            rent_epoch: 1,
            data: &[0xca, 0xfe],
            write_version: 1,
            signature: None,
            callback_mono_ns: now_ns() + 20_000,
        };
        let ingress = prod_cb2
            .admit_account(borrowed)
            .expect("slot 111 must see fresh epoch 2, never stale revoked epoch 1");
        assert!(ingress.is_tracked());
        let seq = ingress.ingress_seq().expect("seq 2");
        let owned = OwnedAccount::from_borrowed(borrowed, seq).expect("owned 2");
        ingress.commit(owned).expect("commit 111");
    });

    std::thread::sleep(Duration::from_millis(15));
    release_reg2.wait();
    let ack2 = reg2_handle.join().expect("reg2 join");
    cb2_handle.join().expect("cb2 join");
    producer.registry().set_after_sample_s_hook_for_test(None);
    assert_eq!(ack2.coverage.coverage_epoch, 2);
    assert_eq!(ack2.coverage.activation_slot_exclusive, 110);
}

#[test]
fn p1_03_linearization_and_nonblocking_invalidation_with_single_first_rejection() {
    let td = TestDir::new("p103-lin-inv");
    let producer = start_producer(
        &td,
        75,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

    // Part A: pause account callback right after the (seq, gate) linearization point while
    // BlockMeta + Processed + Receipt arrive for the same bank. Bank MUST NOT seal early!
    let seq_taken = Arc::new(Barrier::new(2));
    let release_cb = Arc::new(Barrier::new(2));
    {
        let s_bar = Arc::clone(&seq_taken);
        let r_bar = Arc::clone(&release_cb);
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        producer
            .registry()
            .set_after_admit_seq_hook_for_test(Some(Arc::new(move || {
                if !fired.swap(true, Ordering::AcqRel) {
                    s_bar.wait();
                    r_bar.wait();
                }
            })));
    }

    let prod_acc = Arc::clone(&producer);
    let acc_handle = std::thread::spawn(move || {
        let borrowed = BorrowedAccount {
            slot: 101,
            bank_id: 101,
            key: [0x01; 32],
            owner: [0x02; 32],
            lamports: 999,
            executable: false,
            rent_epoch: 9,
            data: &[0x11, 0x22, 0x33],
            write_version: 21,
            signature: None,
            callback_mono_ns: now_ns() + 30_000,
        };
        let ingress = prod_acc.admit_account(borrowed).expect("admit 101");
        let seq = ingress.ingress_seq().expect("seq");
        let owned = OwnedAccount::from_borrowed(borrowed, seq).expect("owned");
        ingress.commit(owned).expect("commit 101");
    });

    // Wait until account callback has taken its seq + gate guard.
    seq_taken.wait();

    // Deliver all remaining bank 101 events including BlockMeta fence & ReconstructionReceipt.
    producer
        .on_created_bank(101, 101, Some(100), now_ns() + 30_010)
        .expect("cb 101");
    feed_four_sysvars(&producer, 101, 101, now_ns() + 30_020);
    producer
        .close_accounts(BankMeta {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            last_blockhash: [101u8; 32],
            parent_last_blockhash: [100u8; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: now_ns() + 30_030,
        })
        .expect("close 101");
    producer
        .on_processed(101, 101, Some(100), now_ns() + 30_040)
        .expect("proc 101");
    producer
        .on_reconstructed(ReconstructionReceipt {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            sysvar_mask: 0x0f,
            footer_required: false,
            footer_present: false,
            tx_count: 0,
            entry_count: 0,
            blockmeta_digest: hash_block_meta_fields(101, 101, 100, [101u8; 32], [100u8; 32], 0, 0),
            footer_digest: [0u8; 32],
        })
        .expect("receipt 101");
    producer.flush().expect("flush while guard paused");

    // Bank 101 MUST still be pending (not sealed without the paused admitted account)!
    let mid_snap = producer.control_snapshot().expect("mid snap");
    assert_eq!(mid_snap.state, Some(ControlState::Ready));
    assert_eq!(
        mid_snap.latest_generation, 1,
        "BlockMeta fence must not close/seal while seq-assigned account guard is still active"
    );

    release_cb.wait();
    acc_handle.join().expect("acc join");
    producer.registry().set_after_admit_seq_hook_for_test(None);
    producer.flush().expect("flush after commit");

    let after_snap = producer.control_snapshot().expect("after snap");
    assert_eq!(after_snap.state, Some(ControlState::Ready));
    assert_eq!(after_snap.latest_generation, 2);
    let page2 = read_generation_page(&producer, 1, 2);
    let k1 = page2
        .accounts()
        .iter()
        .find(|a| a.record.key == [0x01; 32])
        .expect("k1 in gen 2");
    assert_eq!(k1.record.lamports, 999);

    // Part B: Hold the pin registry mutex while triggering an intake failure.
    // ActiveEpoch::invalidate must publish Invalid to shared control WITHOUT blocking on pins.lock().
    let active = producer.active_epoch().expect("active");
    let lock_acquired = Arc::new(Barrier::new(2));
    let release_pin_lock = Arc::new(Barrier::new(2));
    let active_holder = Arc::clone(&active);
    let la = Arc::clone(&lock_acquired);
    let rpl = Arc::clone(&release_pin_lock);
    let pin_lock_thread = std::thread::spawn(move || {
        active_holder.with_pin_registry_lock_for_test(|| {
            la.wait();
            rpl.wait();
        });
    });

    lock_acquired.wait();

    // Trigger an oversized account intake failure while pins.lock() is held!
    let huge = vec![0xab; 2048]; // exceeds manifest max_data_len=1024
    let err = producer
        .admit_account(BorrowedAccount {
            slot: 102,
            bank_id: 102,
            key: [0x01; 32],
            owner: [0x02; 32],
            lamports: 10,
            executable: false,
            rent_epoch: 0,
            data: &huge,
            write_version: 1,
            signature: None,
            callback_mono_ns: now_ns() + 40_000,
        })
        .expect_err("oversized account must fail immediately without blocking on pins.lock()");
    assert!(matches!(err, PublicationError::ResourceLimit { .. }));

    // Shared control MUST already show Invalid + ResourceLimit BEFORE pins.lock() is released!
    let ctrl_while_locked = active.control_snapshot();
    assert_eq!(ctrl_while_locked.state, Some(ControlState::Invalid));
    assert_eq!(
        ctrl_while_locked.fatal_code,
        Invalidation::ResourceLimit.code()
    );
    assert_eq!(active.fatal_reason(), Some(Invalidation::ResourceLimit));

    // A second invalidation with a different reason must NOT overwrite the single first rejection.
    active.invalidate(Invalidation::DeadFork);
    assert_eq!(
        active.control_snapshot().fatal_code,
        Invalidation::ResourceLimit.code()
    );
    assert_eq!(active.fatal_reason(), Some(Invalidation::ResourceLimit));

    release_pin_lock.wait();
    pin_lock_thread.join().expect("pin lock holder join");
}

#[test]
fn p1_04_competing_banks_revoke_whole_published_chain_before_confirmed_and_check_winner() {
    // Case A: B completes after A was already published (and head has advanced past A to 102).
    // Revocation must happen immediately without any Confirmed event.
    {
        let td = TestDir::new("p104-after-pub");
        let producer = start_producer(
            &td,
            76,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        // Publish 101A -> gen 2, then 102A -> gen 3 (head is now 102, not 100!).
        complete_bank_events(
            &producer,
            101,
            1010,
            100,
            [0xa1; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 30_000,
        );
        complete_bank_events(
            &producer,
            102,
            1020,
            101,
            [0xa2; 32],
            [0xa1; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 35_000,
        );
        assert_eq!(
            producer.control_snapshot().expect("ctrl").latest_generation,
            3
        );

        // Now competing bank 101B arrives for already-published non-head slot 101.
        let _ = producer.on_created_bank(101, 1011, Some(100), now_ns() + 40_000);
        feed_four_sysvars(&producer, 101, 1011, now_ns() + 40_010);
        let _ = producer.close_accounts(BankMeta {
            slot: 101,
            bank_id: 1011,
            parent_slot: 100,
            last_blockhash: [0xb1; 32],
            parent_last_blockhash: [100u8; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: now_ns() + 40_020,
        });
        let _ = producer.on_processed(101, 1011, Some(100), now_ns() + 40_030);
        let _ = producer.on_reconstructed(ReconstructionReceipt {
            slot: 101,
            bank_id: 1011,
            parent_slot: 100,
            sysvar_mask: 0x0f,
            footer_required: false,
            footer_present: false,
            tx_count: 0,
            entry_count: 0,
            blockmeta_digest: hash_block_meta_fields(101, 1011, 100, [0xb1; 32], [100u8; 32], 0, 0),
            footer_digest: [0u8; 32],
        });
        producer.flush().expect("flush competing B");

        let snap = producer.control_snapshot().expect("ctrl after B");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ForkUnproven.code());
        assert_eq!(snap.latest_generation, 3);
    }

    // Case B1: Winner arrives first & publishes (before any Confirmed), then loser arrives later ->
    // MUST revoke immediately before Confirmed.
    {
        let td = TestDir::new("p104-win-then-lose-unconfirmed");
        let producer = start_producer(
            &td,
            77,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        complete_bank_events(
            &producer,
            101,
            1010,
            100,
            [0xc1; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 30_000,
        );
        assert_eq!(
            producer.control_snapshot().expect("ctrl").latest_generation,
            2
        );

        // Loser 1011 with different hash arrives at slot 101 with NO Confirmed yet.
        let _ = producer.on_created_bank(101, 1011, Some(100), now_ns() + 35_000);
        let _ = producer.close_accounts(BankMeta {
            slot: 101,
            bank_id: 1011,
            parent_slot: 100,
            last_blockhash: [0xc2; 32],
            parent_last_blockhash: [100u8; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: now_ns() + 35_010,
        });
        producer.flush().expect("flush loser");
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ForkUnproven.code());
    }

    // Case B2: Winner is Confirmed first, then loser's late data arrives -> authoritative_by_slot
    // retires the known loser on admission & completion without revoking the proven winner!
    {
        let td = TestDir::new("p104-confirmed-winner-late-loser");
        let producer = start_producer(
            &td,
            78,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        complete_bank_events(
            &producer,
            101,
            1010,
            100,
            [0xd1; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 30_000,
        );
        producer
            .on_confirmed(101, 1010, Some(100), now_ns() + 31_000)
            .expect("confirm winner 1010");
        producer.flush().expect("flush confirm");

        // Now late data for loser 1011 arrives at slot 101.
        producer
            .on_created_bank(101, 1011, Some(100), now_ns() + 32_000)
            .expect("late loser cb");
        producer
            .close_accounts(BankMeta {
                slot: 101,
                bank_id: 1011,
                parent_slot: 100,
                last_blockhash: [0xd2; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: now_ns() + 32_010,
            })
            .expect("late loser meta");
        producer.flush().expect("flush late loser");

        let st_loser = producer
            .query_bank_status((101, 1011))
            .expect("query loser")
            .expect("epoch");
        assert!(st_loser.target_retired, "known loser must be retired");
        assert!(!st_loser.target_completed);
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Ready));
        assert_eq!(snap.latest_generation, 2);
    }

    // Case C: Same slot with a different hash on an alternate fork branching from published head
    // (100 -> 101A published, then 100 -> 102B skipped-slot competing child) revokes before Confirmed.
    {
        let td = TestDir::new("p104-skipped-competing-child");
        let producer = start_producer(
            &td,
            79,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        complete_bank_events(
            &producer,
            101,
            1010,
            100,
            [0xe1; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 30_000,
        );
        assert_eq!(
            producer.control_snapshot().expect("ctrl").latest_generation,
            2
        );
        // Competing child 102B also directly has parent 100 -> unconfirmed fork off published chain!
        complete_bank_events(
            &producer,
            102,
            1021,
            100,
            [0xe2; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 35_000,
        );
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ForkUnproven.code());
        assert_eq!(snap.latest_generation, 2);
    }
}

#[test]
fn p1_05_revocation_ordering_pending_descendants_and_multilevel_ancestor() {
    // Case A: Dead(101) already enqueued while ReconstructionReceipt(101) arrives on control queue.
    // Bank 101 must NEVER be published before processing the admitted Dead obligation.
    {
        let td = TestDir::new("p105-dead-vs-receipt");
        let producer = start_producer(
            &td,
            80,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

        producer
            .on_created_bank(101, 101, Some(100), now_ns() + 30_000)
            .expect("cb 101");
        feed_four_sysvars(&producer, 101, 101, now_ns() + 30_010);
        producer
            .close_accounts(BankMeta {
                slot: 101,
                bank_id: 101,
                parent_slot: 100,
                last_blockhash: [101u8; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: now_ns() + 30_020,
            })
            .expect("close 101");
        producer
            .on_processed(101, 101, Some(100), now_ns() + 30_030)
            .expect("proc 101");
        producer.flush().expect("flush pre-receipt");

        // Enqueue Dead(101) to intake AND immediately enqueue ReconstructionReceipt(101) to control.
        let _ = producer.on_dead_slot(101);
        let _ = producer.on_reconstructed(ReconstructionReceipt {
            slot: 101,
            bank_id: 101,
            parent_slot: 100,
            sysvar_mask: 0x0f,
            footer_required: false,
            footer_present: false,
            tx_count: 0,
            entry_count: 0,
            blockmeta_digest: hash_block_meta_fields(101, 101, 100, [101u8; 32], [100u8; 32], 0, 0),
            footer_digest: [0u8; 32],
        });
        producer.flush().expect("flush race");

        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::DeadFork.code());
        assert_eq!(
            snap.latest_generation, 1,
            "Dead(101) must prevent bank 101 from ever publishing as generation 2"
        );
    }

    // Case B (updated for P1-01): ClearedBank retires completed banks AND pending descendants
    // whose parent linkage is proven by a unique matching BlockMeta hash (never by weak
    // "no other bank currently observed at slot" inference on CreatedBank-only pending children).
    {
        let td = TestDir::new("p105-pending-descendants");
        let producer = start_producer(
            &td,
            81,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

        let t0 = now_ns() + 30_000;
        let hash_501 = [0x51; 32];
        let hash_502 = [0x52; 32];
        let hash_503 = [0x53; 32];

        // Build an unpublished hash-proven pending chain: 501 -> 502 -> 503.
        producer
            .on_created_bank(101, 501, Some(100), t0)
            .expect("cb 101");
        producer
            .close_accounts(BankMeta {
                slot: 101,
                bank_id: 501,
                parent_slot: 100,
                last_blockhash: hash_501,
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 5,
            })
            .expect("meta 501");
        producer
            .on_created_bank(102, 502, Some(101), t0 + 10)
            .expect("cb 102");
        producer
            .close_accounts(BankMeta {
                slot: 102,
                bank_id: 502,
                parent_slot: 101,
                last_blockhash: hash_502,
                parent_last_blockhash: hash_501,
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 15,
            })
            .expect("meta 502");
        producer
            .on_created_bank(103, 503, Some(102), t0 + 20)
            .expect("cb 103");
        producer
            .close_accounts(BankMeta {
                slot: 103,
                bank_id: 503,
                parent_slot: 102,
                last_blockhash: hash_503,
                parent_last_blockhash: hash_502,
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 25,
            })
            .expect("meta 503");
        producer.flush().expect("flush pending chain");

        // Clear root of unpublished chain (101, 501) -> hash-proven pending descendants 502 and 503 retire.
        producer.on_cleared_bank(101, 501).expect("clear 501");
        producer.flush().expect("flush clear");

        for key in [(101, 501), (102, 502), (103, 503)] {
            let st = producer
                .query_bank_status(key)
                .expect("query")
                .expect("epoch");
            assert!(
                st.target_retired,
                "hash-proven pending descendant {key:?} must be retired when ancestor is cleared"
            );
            assert_eq!(st.pending_count, 0);
        }
        assert_eq!(
            producer.control_snapshot().expect("ctrl").state,
            Some(ControlState::Ready)
        );
    }

    // Case C: Revocation of a normalised ancestor several levels up (slot 98 is 4 levels below head 102).
    {
        let td = TestDir::new("p105-multilevel-ancestor");
        let producer = start_producer(
            &td,
            82,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        complete_bank_events(
            &producer,
            101,
            101,
            100,
            [101u8; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 30_000,
        );
        complete_bank_events(
            &producer,
            102,
            102,
            101,
            [102u8; 32],
            [101u8; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 35_000,
        );
        assert_eq!(
            producer.control_snapshot().expect("ctrl").latest_generation,
            3
        );

        // ClearedBank on normalized ancestor 99 (3 levels below head 102, not a direct parent of 102)
        // must immediately revoke the epoch with ClearedBank!
        producer.on_cleared_bank(99, 99).expect("clear ancestor 99");
        producer.flush().expect("flush clear ancestor");
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ClearedBank.code());
    }
}

#[test]
fn p1_06_fixed_deadlines_reject_last_item_at_and_after_deadline() {
    // Case A: Last missing item (own Processed) arrives EXACTLY AT and AFTER the fixed 15s (50ms) deadline.
    for (tag, delta_ns) in [("exact", 50_000_000u64), ("after", 50_000_001u64)] {
        let td = TestDir::new(&format!("p106-bank-{tag}"));
        let timing = ProducerTimingConfig {
            completion_deadline_ns: 50_000_000, // 50ms fixed deadline
            fence_drain_deadline_ns: 1_000_000_000,
            heartbeat_interval_ns: 100_000_000,
            ..ProducerTimingConfig::default()
        };
        let producer = start_producer(
            &td,
            83,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            timing,
            false,
        );
        let _ack = register_epoch(&producer, standard_manifest(), 0, Limits::hard_limits());

        let t0 = now_ns();
        // Start bank 10 with CreatedBank at t0, then deliver an earlier-timestamped sysvar (t0 - 10_000)
        // to verify earliest observation time is preserved.
        let earliest = t0 - 10_000;
        producer
            .on_created_bank(10, 10, Some(9), t0)
            .expect("cb at t0");
        feed_four_sysvars(&producer, 10, 10, earliest);
        producer
            .close_accounts(BankMeta {
                slot: 10,
                bank_id: 10,
                parent_slot: 9,
                last_blockhash: [10u8; 32],
                parent_last_blockhash: [9u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 1_000,
            })
            .expect("close 10");
        producer
            .on_reconstructed(ReconstructionReceipt {
                slot: 10,
                bank_id: 10,
                parent_slot: 9,
                sysvar_mask: 0x0f,
                footer_required: false,
                footer_present: false,
                tx_count: 0,
                entry_count: 0,
                blockmeta_digest: hash_block_meta_fields(10, 10, 9, [10u8; 32], [9u8; 32], 0, 0),
                footer_digest: [0u8; 32],
            })
            .expect("receipt 10");
        producer.flush().expect("flush before last item");

        // Deliver the last missing item (own Processed) at `earliest + delta_ns` (at/after deadline).
        let _ = producer.on_processed(10, 10, Some(9), earliest + delta_ns);
        producer.flush().expect("flush last item");

        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(
            snap.state,
            Some(ControlState::Invalid),
            "last item arriving {tag} bank deadline must fail with CompletionTimeout"
        );
        assert_eq!(snap.fatal_code, Invalidation::CompletionTimeout.code());
        let st = producer
            .query_bank_status((10, 10))
            .expect("query")
            .expect("epoch");
        assert!(
            !st.target_completed,
            "bank must NOT complete when last item arrives {tag} deadline"
        );
    }

    // Case B: Fence drain deadline (1s, shortened to 40ms here): admitted account guard exits
    // AFTER fence + deadline; bank must fail with CompletionTimeout even after guard commits!
    {
        let td = TestDir::new("p106-fence-drain");
        let timing = ProducerTimingConfig {
            completion_deadline_ns: 15_000_000_000,
            fence_drain_deadline_ns: 40_000_000, // 40ms fence drain deadline
            heartbeat_interval_ns: 100_000_000,
            ..ProducerTimingConfig::default()
        };
        let producer = start_producer(
            &td,
            84,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            timing,
            false,
        );
        let _ack = register_epoch(&producer, standard_manifest(), 0, Limits::hard_limits());

        let t0 = now_ns();
        producer
            .on_created_bank(10, 10, Some(9), t0)
            .expect("cb 10");
        feed_four_sysvars(&producer, 10, 10, t0 + 1_000);
        let borrowed = BorrowedAccount {
            slot: 10,
            bank_id: 10,
            key: [0x01; 32],
            owner: [0x02; 32],
            lamports: 100,
            executable: false,
            rent_epoch: 0,
            data: &[1, 2, 3],
            write_version: 1,
            signature: None,
            callback_mono_ns: t0 + 2_000,
        };
        let guard = producer.admit_account(borrowed).expect("admit 10");
        let seq = guard.ingress_seq().expect("seq");

        // BlockMeta closes the gate at t0 + 3_000 while `guard` is still active.
        producer
            .close_accounts(BankMeta {
                slot: 10,
                bank_id: 10,
                parent_slot: 9,
                last_blockhash: [10u8; 32],
                parent_last_blockhash: [9u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 3_000,
            })
            .expect("close 10");
        producer
            .on_processed(10, 10, Some(9), t0 + 4_000)
            .expect("proc 10");
        producer
            .on_reconstructed(ReconstructionReceipt {
                slot: 10,
                bank_id: 10,
                parent_slot: 9,
                sysvar_mask: 0x0f,
                footer_required: false,
                footer_present: false,
                tx_count: 0,
                entry_count: 0,
                blockmeta_digest: hash_block_meta_fields(10, 10, 9, [10u8; 32], [9u8; 32], 0, 0),
                footer_digest: [0u8; 32],
            })
            .expect("receipt 10");

        // Hold guard past the 40ms fence-drain deadline, then commit.
        std::thread::sleep(Duration::from_millis(55));
        let owned = OwnedAccount::from_borrowed(borrowed, seq).expect("owned");
        let _ = guard.commit(owned);
        producer.flush().expect("flush late guard");

        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::CompletionTimeout.code());
        let st = producer
            .query_bank_status((10, 10))
            .expect("query")
            .expect("epoch");
        assert!(!st.target_completed);
    }
}

#[test]
fn p1_07_real_scale_large_accounts_baseline_and_encoding_scratch_accounting() {
    // Manifest with a large 1 MiB account capacity (realistic ProgramData / AMM account scale).
    let large_len = 1024 * 1024usize;
    let large_data = vec![0x5au8; large_len];
    let mut large_manifest = vec![
        ManifestEntry {
            key: [0x01; 32],
            roles: 1,
            max_data_len: 2 * 1024 * 1024,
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
    sorted_manifest(&mut large_manifest);

    // 1. BootstrapRoot scratch must charge ALL simultaneously live copies (old code reserved <= 16 KiB!).
    // With 1 MiB account + ~1.33 MiB base64 baseline JSON, peak copies > 5 MiB.
    // A 2 MiB publisher_scratch_bytes cap MUST fail closed with ResourceLimit!
    {
        let td = TestDir::new("p107-boot-scratch");
        let mut extra = ExtraBudgetCaps::hard_caps();
        extra.publisher_scratch_bytes = 2 * 1024 * 1024;
        let producer = start_producer(
            &td,
            85,
            Limits::hard_limits(),
            extra,
            ProducerTimingConfig::default(),
            false,
        );
        producer.observe_callback(97);
        let ack = register_epoch(&producer, large_manifest.clone(), 0, Limits::hard_limits());
        complete_bank_events(
            &producer,
            98,
            98,
            97,
            [98u8; 32],
            [97u8; 32],
            &[],
            0,
            0,
            true,
            now_ns(),
        );
        // Submit baseline with a 1 MiB account -> decode scratch alone (3x raw_response ~ 4 MiB)
        // exceeds the 2 MiB scratch cap and fails closed with ResourceLimit!
        let b0 = make_rpc_baseline_batch(
            ack.coverage.ack_digest,
            0,
            98,
            98,
            98,
            0,
            &large_manifest,
            &[
                Some(([0x02; 32], 500, false, 1, large_data.clone())),
                Some((SYSVAR_OWNER, 1, false, 0, clock_data(98))),
            ],
        );
        let err = producer
            .submit_baseline(b0)
            .expect_err("large baseline decode scratch must hit 2 MiB cap");
        assert!(matches!(
            err,
            PublicationError::ResourceLimit { .. }
                | PublicationError::Revoked {
                    reason: Invalidation::ResourceLimit,
                    ..
                }
        ));
        assert_eq!(
            producer.control_snapshot().expect("ctrl").fatal_code,
            Invalidation::ResourceLimit.code()
        );
    }

    // 2. IPC SubmitBaselineBatch copy scratch: with 512 KiB scratch cap, extracting a 1 MiB
    // baseline payload over Unix socket must fail closed with ResourceLimit (P1-07).
    {
        let td = TestDir::new("p107-ipc-copy-scratch");
        let mut extra = ExtraBudgetCaps::hard_caps();
        extra.publisher_scratch_bytes = 512 * 1024;
        let producer = start_producer(
            &td,
            86,
            Limits::hard_limits(),
            extra,
            ProducerTimingConfig::default(),
            true,
        );
        producer.observe_callback(97);
        let mut client =
            IpcControlClient::connect(&td.sock_path, Duration::from_secs(5)).expect("conn");
        let (_src, _lims) = client.hello().expect("hello");
        let ack = client
            .register_manifest(
                producer.registry().source_digest(),
                0,
                Limits::hard_limits(),
                &large_manifest,
            )
            .expect("reg");
        complete_bank_events(
            &producer,
            98,
            98,
            97,
            [98u8; 32],
            [97u8; 32],
            &[],
            0,
            0,
            true,
            now_ns(),
        );
        let b0 = make_rpc_baseline_batch(
            ack.coverage.ack_digest,
            0,
            98,
            98,
            98,
            0,
            &large_manifest,
            &[
                Some(([0x02; 32], 500, false, 1, large_data.clone())),
                Some((SYSVAR_OWNER, 1, false, 0, clock_data(98))),
            ],
        );
        let (code, _detail) = client
            .submit_baseline_batch(ack.coverage.coverage_epoch, &b0)
            .expect_err("IPC baseline extraction copy must respect publisher_scratch_bytes");
        assert_eq!(code, IpcErrorCode::ResourceLimit);
        assert_eq!(
            producer.control_snapshot().expect("ctrl").fatal_code,
            Invalidation::ResourceLimit.code()
        );
    }

    // 3. Descendant scratch & Arc deduplication: allow BootstrapRoot (with 20 MiB scratch),
    // verify duplicate callbacks on 1 MiB account share one Arc and charge accurately, and verify
    // Descendant publication succeeds cleanly with scratch returning to 0 afterwards.
    {
        let td = TestDir::new("p107-large-ok");
        let mut extra = ExtraBudgetCaps::hard_caps();
        extra.publisher_scratch_bytes = 24 * 1024 * 1024;
        let producer = start_producer(
            &td,
            87,
            Limits::hard_limits(),
            extra,
            ProducerTimingConfig::default(),
            false,
        );
        producer.observe_callback(97);
        let ack = register_epoch(&producer, large_manifest.clone(), 0, Limits::hard_limits());
        let t0 = now_ns();
        complete_bank_events(
            &producer,
            98,
            98,
            97,
            [98u8; 32],
            [97u8; 32],
            &[],
            0,
            0,
            true,
            t0,
        );
        complete_bank_events(
            &producer,
            99,
            99,
            98,
            [99u8; 32],
            [98u8; 32],
            &[],
            0,
            0,
            true,
            t0 + 5_000,
        );
        let b0 = make_rpc_baseline_batch(
            ack.coverage.ack_digest,
            0,
            99,
            99,
            98,
            0,
            &large_manifest,
            &[
                Some(([0x02; 32], 500, false, 1, large_data.clone())),
                Some((SYSVAR_OWNER, 1, false, 0, clock_data(99))),
            ],
        );
        producer.submit_baseline(b0).expect("submit large baseline");
        let active = producer.active_epoch().expect("active");
        let retained_before_finish = active.budgets.retained_delta_bytes.used();
        assert!(
            retained_before_finish >= large_len as u64,
            "decoded baseline accounts must be charged to retained_delta_bytes before finish"
        );
        producer
            .finish_baseline()
            .expect("finish large BootstrapRoot");
        assert_eq!(
            active.budgets.publisher_scratch_bytes.used(),
            0,
            "scratch budget must refund cleanly after BootstrapRoot"
        );

        // Publish Descendant bank 100 updating the 1 MiB account with an identical duplicate callback.
        let new_large_data = vec![0x7bu8; large_len];
        complete_bank_events(
            &producer,
            100,
            100,
            99,
            [100u8; 32],
            [99u8; 32],
            &[
                (
                    [0x01; 32],
                    [0x02; 32],
                    501,
                    false,
                    1,
                    &new_large_data,
                    20,
                    None,
                ),
                (
                    [0x01; 32],
                    [0x02; 32],
                    501,
                    false,
                    1,
                    &new_large_data,
                    20,
                    None,
                ),
            ],
            0,
            0,
            false,
            t0 + 20_000,
        );
        assert_eq!(
            producer.control_snapshot().expect("ctrl").latest_generation,
            2
        );
        assert_eq!(active.budgets.publisher_scratch_bytes.used(), 0);
        let page2 = read_generation_page(&producer, 1, 2);
        assert_eq!(page2.completion().duplicate_account_callbacks, 1);
        let acc = page2
            .accounts()
            .iter()
            .find(|a| a.record.key == [0x01; 32])
            .expect("large account");
        assert_eq!(acc.data.len(), large_len);
        assert_eq!(acc.data[0], 0x7b);
    }

    // 4. Descendant scratch tight cap: BootstrapRoot succeeds with 1 MiB account when scratch is
    // 6.5 MiB (wait: if we use 512 KiB account, baseline+bootstrap fits in 4.5 MiB, then growing
    // account to 1.5 MiB on Descendant requires > 5 MiB scratch -> fails closed with ResourceLimit).
    {
        let td = TestDir::new("p107-desc-scratch");
        let mut extra = ExtraBudgetCaps::hard_caps();
        extra.publisher_scratch_bytes = 5 * 1024 * 1024;
        let producer = start_producer(
            &td,
            88,
            Limits::hard_limits(),
            extra,
            ProducerTimingConfig::default(),
            false,
        );
        producer.observe_callback(97);
        let ack = register_epoch(&producer, large_manifest.clone(), 0, Limits::hard_limits());
        let t0 = now_ns();
        complete_bank_events(
            &producer,
            98,
            98,
            97,
            [98u8; 32],
            [97u8; 32],
            &[],
            0,
            0,
            true,
            t0,
        );
        complete_bank_events(
            &producer,
            99,
            99,
            98,
            [99u8; 32],
            [98u8; 32],
            &[],
            0,
            0,
            true,
            t0 + 5_000,
        );
        let b0 = make_rpc_baseline_batch(
            ack.coverage.ack_digest,
            0,
            99,
            99,
            98,
            0,
            &large_manifest,
            &[
                Some(([0x02; 32], 500, false, 1, vec![0x11; 64])),
                Some((SYSVAR_OWNER, 1, false, 0, clock_data(99))),
            ],
        );
        producer.submit_baseline(b0).expect("submit small baseline");
        producer.finish_baseline().expect("finish BootstrapRoot");

        // Now bank 100 writes a 2 MiB account -> Descendant scratch needs >= 3x * 2 MiB = 6 MiB > 5 MiB cap!
        let two_mib = vec![0xeeu8; 2 * 1024 * 1024];
        complete_bank_events(
            &producer,
            100,
            100,
            99,
            [100u8; 32],
            [99u8; 32],
            &[([0x01; 32], [0x02; 32], 600, false, 1, &two_mib, 30, None)],
            0,
            0,
            false,
            t0 + 20_000,
        );
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ResourceLimit.code());
        assert_eq!(snap.latest_generation, 1);
    }
}

#[test]
fn p1_08_reclaim_over_4096_normal_banks_cross_epoch_cleanup_and_unlink_failure() {
    // Part A: More than 4096 consecutive normal banks (4200 banks) advancing behind proven GC floor
    // must reclaim gates, completed deltas, sealed records, published chain, and roots cleanly.
    {
        let td = TestDir::new("p108-4200-banks");
        let producer = start_producer(
            &td,
            89,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

        let total_banks: u64 = 4200;
        let mut prev_bh = [100u8; 32];
        for step in 1..=total_banks {
            let slot = 100 + step;
            let mut bh = [0u8; 32];
            bh[0..8].copy_from_slice(&slot.to_le_bytes());
            let ts = now_ns();

            producer
                .on_created_bank(slot, slot, Some(slot - 1), ts)
                .expect("cb");
            feed_four_sysvars(&producer, slot, slot, ts + 10);
            producer
                .close_accounts(BankMeta {
                    slot,
                    bank_id: slot,
                    parent_slot: slot - 1,
                    last_blockhash: bh,
                    parent_last_blockhash: prev_bh,
                    executed_transaction_count: 0,
                    entries_count: 0,
                    callback_mono_ns: ts + 20,
                })
                .expect("close");
            producer
                .on_processed(slot, slot, Some(slot - 1), ts + 30)
                .expect("proc");
            producer
                .on_reconstructed(ReconstructionReceipt {
                    slot,
                    bank_id: slot,
                    parent_slot: slot - 1,
                    sysvar_mask: 0x0f,
                    footer_required: false,
                    footer_present: false,
                    tx_count: 0,
                    entry_count: 0,
                    blockmeta_digest: hash_block_meta_fields(
                        slot,
                        slot,
                        slot - 1,
                        bh,
                        prev_bh,
                        0,
                        0,
                    ),
                    footer_digest: [0u8; 32],
                })
                .expect("receipt");

            // Advance proven GC floor periodically via Rooted + ReconstructionGc (every 32 banks).
            if step % 32 == 0 {
                producer.flush().expect("flush batch");
                producer
                    .on_rooted(slot, slot, Some(slot - 1), ts + 40)
                    .expect("rooted");
                producer
                    .on_reconstruction_gc(slot)
                    .expect("reconstruction gc");
                producer.flush().expect("flush gc");
            }
            prev_bh = bh;
        }
        producer.flush().expect("final flush");

        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Ready));
        assert_eq!(snap.latest_generation, 1 + total_banks);
        let active = producer.active_epoch().expect("active");
        let intake = producer.registry().active_intake().expect("intake");
        assert!(
            intake.gate_count() < 128,
            "old gates must be reclaimed behind GC floor, got {}",
            intake.gate_count()
        );
        assert!(
            active.budgets.root_retired_entries.used() < 128,
            "old root entries must be reclaimed behind GC floor, got {}",
            active.budgets.root_retired_entries.used()
        );
        // Retained generations on disk stay O(1) bounded (first_generation + previous + latest <= 3).
        let (retained_gens, _) = active.retained_shm_stats();
        assert!(
            retained_gens <= 3,
            "expected <= 3 retained gens, got {retained_gens}"
        );
    }

    // Part B: Re-register across epochs cleans old-epoch latest generation, control.shm, and dir.
    {
        let td = TestDir::new("p108-cross-epoch-clean");
        let producer = start_producer(
            &td,
            90,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack1, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep1 = producer.active_epoch().expect("ep1");
        let ep1_dir = ep1.coverage_dir.clone();
        let ep1_ctrl = ep1_dir.join("control.shm");
        let ep1_gen1 = ep1.generation_path(1);
        assert!(ep1_ctrl.exists());
        assert!(ep1_gen1.exists());

        producer
            .invalidate(Invalidation::CoverageChanged)
            .expect("invalidate ep1");
        let ack2 = register_epoch(&producer, standard_manifest(), 1, Limits::hard_limits());
        assert_eq!(ack2.coverage.coverage_epoch, 2);

        // Old epoch 1's latest generation file, control.shm, and coverage directory MUST be cleaned!
        assert!(
            !ep1_gen1.exists(),
            "old epoch latest generation file must be removed on re-registration"
        );
        assert!(
            !ep1_ctrl.exists(),
            "old epoch control.shm must be removed on re-registration"
        );
        assert!(
            !ep1_dir.exists(),
            "empty old epoch coverage directory must be removed"
        );
    }

    // Part C: Unlink failure MUST NOT refund retained_shm_bytes or evict the retained descriptor.
    {
        let td = TestDir::new("p108-unlink-fail");
        let mut lim = Limits::hard_limits();
        lim.retained_publications = 2;
        let producer = start_producer(
            &td,
            91,
            lim,
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, lim);
        complete_bank_events(
            &producer,
            101,
            101,
            100,
            [101u8; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 30_000,
        );
        let active = producer.active_epoch().expect("active");
        assert_eq!(
            producer.control_snapshot().expect("ctrl").latest_generation,
            2
        );
        let (count_before, bytes_before) = active.retained_shm_stats();
        assert_eq!(count_before, 2);
        assert!(bytes_before > 0);

        // Inject unlink failure: attempting to publish gen 3 needs to reclaim gen 1, but unlink
        // fails -> must NOT refund bytes or drop descriptor -> ResourceLimit!
        active.set_fail_unlink_for_test(true);
        complete_bank_events(
            &producer,
            102,
            102,
            101,
            [102u8; 32],
            [101u8; 32],
            &[],
            0,
            0,
            false,
            now_ns() + 40_000,
        );
        let snap = producer.control_snapshot().expect("ctrl after unlink fail");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::ResourceLimit.code());
        assert_eq!(snap.latest_generation, 2);
        let (count_after, bytes_after) = active.retained_shm_stats();
        assert_eq!(
            count_after, count_before,
            "failed unlink must not drop retained generation descriptor"
        );
        assert_eq!(
            bytes_after, bytes_before,
            "failed unlink must not refund retained_shm_bytes"
        );
        active.set_fail_unlink_for_test(false);
    }
}

#[test]
fn p1_15_finish_baseline_ack_and_first_generation_normalization_verifiable() {
    let td = TestDir::new("p115-first-gen");
    let producer = start_producer(
        &td,
        92,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        true,
    );
    producer.observe_callback(97);
    let manifest = standard_manifest();
    let mut owner =
        IpcControlClient::connect(&td.sock_path, Duration::from_secs(5)).expect("owner conn");
    let (src, _lims) = owner.hello().expect("hello");
    let ack = owner
        .register_manifest(
            producer.registry().source_digest(),
            0,
            Limits::hard_limits(),
            &manifest,
        )
        .expect("reg");

    // Complete rooted 98 -> 99 -> 100 AND also complete processed successors 101 -> 102 BEFORE
    // calling FinishBaseline!
    let t0 = now_ns();
    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            42,
            true,
            9,
            &[0x00, 0x01, 0xfe],
            11,
            None,
        )],
        0,
        0,
        true,
        t0 + 10_000,
    );
    complete_bank_events(
        &producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 20_000,
    );
    complete_bank_events(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[],
        0,
        0,
        false,
        t0 + 30_000,
    );
    complete_bank_events(
        &producer,
        102,
        102,
        101,
        [102u8; 32],
        [101u8; 32],
        &[],
        0,
        0,
        false,
        t0 + 40_000,
    );

    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        98,
        98,
        98,
        0,
        &manifest[0..1],
        &[Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd]))],
    );
    let b1 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        1,
        99,
        99,
        98,
        1,
        &manifest[1..2],
        &[None],
    );
    let b2 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        2,
        99,
        99,
        98,
        2,
        &manifest[2..3],
        &[Some((SYSVAR_OWNER, 1, false, 0, clock_data(99)))],
    );
    let owned_batches = vec![
        OwnedBaselineBatch {
            record: b0.record,
            raw_request: b0.raw_request.clone(),
            raw_response: b0.raw_response.clone(),
        },
        OwnedBaselineBatch {
            record: b1.record,
            raw_request: b1.raw_request.clone(),
            raw_response: b1.raw_response.clone(),
        },
        OwnedBaselineBatch {
            record: b2.record,
            raw_request: b2.raw_request.clone(),
            raw_response: b2.raw_response.clone(),
        },
    ];
    let baseline_digest = compute_baselines_digest(&owned_batches).expect("baseline digest");
    owner
        .submit_baseline_batch(ack.coverage.coverage_epoch, &b0)
        .expect("sub b0");
    owner
        .submit_baseline_batch(ack.coverage.coverage_epoch, &b1)
        .expect("sub b1");
    owner
        .submit_baseline_batch(ack.coverage.coverage_epoch, &b2)
        .expect("sub b2");

    let ready = owner
        .finish_baseline(
            ack.coverage.coverage_epoch,
            ack.coverage.ack_digest,
            3,
            baseline_digest,
        )
        .expect("finish baseline");
    assert_eq!(ready.first_generation, 1);

    // Advance successors (101, 102, plus 103) so latest_generation moves well past first_generation.
    complete_bank_events(
        &producer,
        103,
        103,
        102,
        [103u8; 32],
        [102u8; 32],
        &[],
        0,
        0,
        false,
        t0 + 50_000,
    );
    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        4
    );

    // Even after successors advanced to gen 4, `first_generation` (gen 1) MUST remain pinned/retrievable
    // and carry the complete BootstrapRoot + PathProof for independent normalization verification!
    let pin1 = owner
        .pin(
            ack.coverage.coverage_epoch,
            producer.registry().source_digest(),
            ready.first_generation,
            ready.publication_id,
        )
        .expect("first_generation must stay retrievable even after successors advance");
    assert_eq!(pin1.generation, 1);
    assert_eq!(pin1.publication_id, ready.publication_id);
    let page1 = read_generation_page(&producer, ack.coverage.coverage_epoch, 1);
    assert_eq!(
        page1.completion().kind,
        solana_shm_accounts::publication::CompletionKind::BootstrapRoot
    );
    assert_eq!(page1.identity().publication_id, ready.publication_id);
    let path = page1
        .path_proof()
        .expect("first_generation must carry PathProof");
    assert_eq!(path.nodes.len(), 2, "expected PathProof nodes 99 and 100");
    assert_eq!(path.nodes[0].bank.slot, 99);
    assert_eq!(path.nodes[1].bank.slot, 100);
    assert_eq!(src.source_uuid, page1.source().source_uuid);
    owner
        .release_pin(ack.coverage.coverage_epoch, pin1.pin_id)
        .expect("release pin 1");
}

#[test]
fn p1_10_ipc_reader_quota_lifecycle_ack_eligibility_epoch_isolation_and_frame_cap() {
    let td = TestDir::new("p110-ipc-sessions");
    let producer = start_producer(
        &td,
        93,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        true,
    );
    producer.observe_callback(97);
    let manifest = standard_manifest();
    let src_digest = producer.registry().source_digest();

    // 1. Register via IPC owner with a negotiated LOWER control_frame_bytes = 2048 (< 16 MiB server cap).
    let mut negotiated = Limits::hard_limits();
    negotiated.control_frame_bytes = 2048;
    let mut owner =
        IpcControlClient::connect(&td.sock_path, Duration::from_secs(5)).expect("owner conn");
    let (_src, _lims) = owner.hello().expect("owner hello");
    let ack = owner
        .register_manifest(src_digest, 0, negotiated, &manifest)
        .expect("owner register with lower frame cap");
    let ep = ack.coverage.coverage_epoch;
    assert_eq!(ack.limits.control_frame_bytes, 2048);

    // 2. Pin before owner receives FinishBaseline Ready ACK MUST fail with NotReady (P1-10).
    {
        let mut early_reader =
            IpcControlClient::connect(&td.sock_path, Duration::from_secs(5)).expect("early reader");
        early_reader.hello().expect("early reader hello");
        let (code, _) = early_reader
            .pin(ep, src_digest, 1, [0u8; 32])
            .expect_err("Pin before owner Ready ACK must be rejected");
        assert_eq!(code, IpcErrorCode::NotReady);
    }

    // Complete 98 -> 99 -> 100 and submit baseline via owner.
    let t0 = now_ns();
    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            42,
            true,
            9,
            &[0x00, 0x01, 0xfe],
            11,
            None,
        )],
        0,
        0,
        true,
        t0 + 10_000,
    );
    complete_bank_events(
        &producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 20_000,
    );

    // 3. GetBankAnchor with wrong epoch MUST fail with CoverageChanged (P1-10).
    {
        let (code, _) = owner
            .get_bank_anchor(ep + 99, 98)
            .expect_err("GetBankAnchor with wrong epoch must fail");
        assert_eq!(code, IpcErrorCode::CoverageChanged);
        // Valid epoch succeeds.
        let anchor = owner
            .get_bank_anchor(ep, 98)
            .expect("GetBankAnchor with matching epoch");
        assert_eq!(anchor.bank.slot, 98);
    }

    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        98,
        98,
        98,
        0,
        &manifest[0..1],
        &[Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd]))],
    );
    let b1 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        1,
        99,
        99,
        98,
        1,
        &manifest[1..2],
        &[None],
    );
    let b2 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        2,
        99,
        99,
        98,
        2,
        &manifest[2..3],
        &[Some((SYSVAR_OWNER, 1, false, 0, clock_data(99)))],
    );
    let owned_batches = vec![
        OwnedBaselineBatch {
            record: b0.record,
            raw_request: b0.raw_request.clone(),
            raw_response: b0.raw_response.clone(),
        },
        OwnedBaselineBatch {
            record: b1.record,
            raw_request: b1.raw_request.clone(),
            raw_response: b1.raw_response.clone(),
        },
        OwnedBaselineBatch {
            record: b2.record,
            raw_request: b2.raw_request.clone(),
            raw_response: b2.raw_response.clone(),
        },
    ];
    let baseline_digest = compute_baselines_digest(&owned_batches).expect("baseline digest");
    owner.submit_baseline_batch(ep, &b0).expect("sub b0");
    owner.submit_baseline_batch(ep, &b1).expect("sub b1");
    owner.submit_baseline_batch(ep, &b2).expect("sub b2");
    let ready = owner
        .finish_baseline(ep, ack.coverage.ack_digest, 3, baseline_digest)
        .expect("finish baseline");
    assert_eq!(ready.first_generation, 1);

    // 4. Five resident readers taking turns pinning & releasing: the 5th resident reader MUST be
    // rejected with ResourceLimit because reader quota binds to connection lifetime (P1-10).
    let mut readers: Vec<IpcControlClient> = (0..5)
        .map(|_| {
            let mut r =
                IpcControlClient::connect(&td.sock_path, Duration::from_secs(5)).expect("reader");
            r.hello().expect("reader hello");
            r
        })
        .collect();
    for (idx, r) in readers[..4].iter_mut().enumerate() {
        let pin = r
            .pin(ep, src_digest, 1, ready.publication_id)
            .unwrap_or_else(|e| panic!("reader {idx} pin failed: {e:?}"));
        // ReleasePin with WRONG epoch must fail with CoverageChanged while keeping the pin intact!
        let (wrong_code, _) = r
            .release_pin(ep + 7, pin.pin_id)
            .expect_err("ReleasePin with wrong epoch must fail");
        assert_eq!(wrong_code, IpcErrorCode::CoverageChanged);
        // ReleasePin with matching epoch succeeds, yet reader stays counted for its connection lifetime.
        r.release_pin(ep, pin.pin_id)
            .expect("release pin with correct epoch");
    }
    let (fifth_code, _) = readers[4]
        .pin(ep, src_digest, 1, ready.publication_id)
        .expect_err("5th resident reader must be rejected even after readers 1..4 released pins");
    assert_eq!(fifth_code, IpcErrorCode::ResourceLimit);

    // Closing reader 0 frees its connection slot so reader 4 can now pin.
    readers[0].close(ep).expect("close reader 0");
    std::thread::sleep(Duration::from_millis(10));
    let pin5 = readers[4]
        .pin(ep, src_digest, 1, ready.publication_id)
        .expect("5th reader succeeds after reader 0 closes");
    readers[4]
        .release_pin(ep, pin5.pin_id)
        .expect("release pin5");

    // 5. Unregistered connection triggering control budget overflow MUST NOT spend the existing
    // owner's epoch budget or revoke the owner (P1-10).
    {
        let mut rogue =
            IpcControlClient::connect(&td.sock_path, Duration::from_secs(5)).expect("rogue conn");
        // Send a huge payload (> FIXED_CONTROL_QUEUE_BYTES = 1 MiB, within 16 MiB server frame limit)
        // on an unassigned connection.
        let oversized_ctrl =
            yellowstone_grpc_geyser::publication::budget::FIXED_CONTROL_QUEUE_BYTES + 1024;
        let hdr = make_ipc_header(IpcOpcode::Hello.as_u16(), 1, oversized_ctrl, 0);
        let (resp_hdr, resp_payload) = rogue.send_raw_frame(&hdr, &[]).expect("rogue error frame");
        assert_eq!(resp_hdr.opcode, 0xffff);
        let (code, _) =
            solana_shm_accounts::publication::control::decode_ipc_error_payload(&resp_payload)
                .expect("decode rogue err");
        assert_eq!(code, IpcErrorCode::ResourceLimit);
    }
    // Existing owner epoch MUST still be Ready and untouched!
    let snap_after_rogue = producer.control_snapshot().expect("ctrl");
    assert_eq!(snap_after_rogue.state, Some(ControlState::Ready));
    assert_eq!(snap_after_rogue.fatal_code, 0);

    // 6. Negotiated lower frame limit (2048 bytes) MUST be enforced continuously on the owner
    // connection after registration (input > 2048 - 48 = 2000 bytes rejected with InvalidRequest).
    {
        // Next request_id on `owner` is after: hello(1), register(2), get_anchor_err(3),
        // get_anchor_ok(4), sub0(5), sub1(6), sub2(7), finish(8) -> next is 9.
        let over_negotiated_hdr = make_ipc_header(IpcOpcode::PollReady.as_u16(), 9, 2048, ep);
        let (resp_hdr, resp_payload) = owner
            .send_raw_frame(&over_negotiated_hdr, &[])
            .expect("over negotiated frame error");
        assert_eq!(resp_hdr.opcode, 0xffff);
        let (code, _) =
            solana_shm_accounts::publication::control::decode_ipc_error_payload(&resp_payload)
                .expect("decode negotiated limit error");
        assert_eq!(code, IpcErrorCode::InvalidRequest);
    }
}

#[test]
fn p2_05_build_script_fails_on_dirty_deps_sysroot_and_readelf_errors() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    let td = TestDir::new("p2-05-build");
    let td_abs = fs::canonicalize(&td.root).expect("canonicalize td.root");
    let real_y_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("Y_ROOT")
        .to_path_buf();
    let real_script = real_y_root.join("scripts/build-lsb-tsw.sh");
    assert!(real_script.is_file(), "real build script must exist");

    // Build an isolated synthetic A-LS + nested Y-LS repo layout inside target/test-data/publication-v2
    // so we exercise the real build-lsb-tsw.sh failure and manifest gates without touching real A-LS.
    let fake_a = td_abs.join("fake-agave");
    let fake_y = fake_a.join("geyser-plugin/yellowstone-grpc-lsb");
    let fake_shm = fake_a.join("geyser-plugin/solana-shm-accounts");
    let fake_iface = fake_a.join("geyser-plugin-interface");
    let fake_sysroot = td_abs.join("fake-sysroot");
    let stub_bin = td_abs.join("stub-bin");

    fs::create_dir_all(fake_y.join("scripts/cross")).expect("mkdir fake_y scripts/cross");
    fs::create_dir_all(fake_y.join("yellowstone-grpc-geyser")).expect("mkdir fake_y geyser");
    fs::create_dir_all(&fake_shm).expect("mkdir fake_shm");
    fs::create_dir_all(&fake_iface).expect("mkdir fake_iface");
    fs::create_dir_all(fake_sysroot.join("usr/include")).expect("mkdir sysroot include");
    fs::create_dir_all(fake_sysroot.join("lib/x86_64-linux-gnu")).expect("mkdir sysroot lib");
    fs::create_dir_all(&stub_bin).expect("mkdir stub_bin");

    // Copy real build script and cross wrappers into synthetic Y-LS.
    fs::copy(&real_script, fake_y.join("scripts/build-lsb-tsw.sh")).expect("copy build script");
    for name in ["cc.sh", "cxx.sh", "linker.sh"] {
        fs::copy(
            real_y_root.join("scripts/cross").join(name),
            fake_y.join("scripts/cross").join(name),
        )
        .expect("copy cross wrapper");
    }
    fs::write(fake_y.join("Cargo.toml"), "[workspace]\n").expect("write y Cargo.toml");
    fs::write(fake_y.join("Cargo.lock"), "version = 4\n").expect("write y Cargo.lock");
    fs::write(
        fake_y.join("yellowstone-grpc-geyser/Cargo.toml"),
        "[package]\nname = \"yellowstone-grpc-geyser\"\n",
    )
    .expect("write geyser Cargo.toml");
    fs::write(
        fake_y.join("yellowstone-grpc-geyser/build.rs"),
        "fn main() {}\n",
    )
    .expect("write build.rs");
    fs::write(
        fake_y.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.98.1\"\n",
    )
    .expect("write rust-toolchain.toml");
    fs::write(fake_y.join(".gitignore"), "/target\n").expect("write y gitignore");

    fs::write(
        fake_shm.join("Cargo.toml"),
        "[package]\nname = \"solana-shm-accounts\"\n",
    )
    .expect("write shm Cargo.toml");
    fs::write(fake_shm.join("Cargo.lock"), "version = 4\n").expect("write shm Cargo.lock");
    fs::write(
        fake_iface.join("Cargo.toml"),
        "[package]\nname = \"agave-geyser-plugin-interface\"\n",
    )
    .expect("write iface Cargo.toml");

    // Minimal valid sysroot files.
    fs::write(fake_sysroot.join("usr/include/stdio.h"), "/* stub */\n").expect("write stdio.h");
    fs::write(
        fake_sysroot.join("lib/x86_64-linux-gnu/libc.so.6"),
        b"\x7fELFstub-libc",
    )
    .expect("write libc.so.6");

    let run_git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} in {:?} failed: {}",
            args,
            dir,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // Init A-LS repo first (excluding nested fake_y), then init nested Y-LS repo.
    run_git(&fake_a, &["init", "-q"]);
    run_git(
        &fake_a,
        &[
            "add",
            "geyser-plugin/solana-shm-accounts",
            "geyser-plugin-interface",
        ],
    );
    run_git(
        &fake_a,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@local",
            "commit",
            "-q",
            "-m",
            "init fake A-LS",
        ],
    );
    let fake_a_sha = run_git(&fake_a, &["rev-parse", "HEAD"]);

    run_git(&fake_y, &["init", "-q"]);
    run_git(&fake_y, &["add", "."]);
    run_git(
        &fake_y,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@local",
            "commit",
            "-q",
            "-m",
            "init fake Y-LS",
        ],
    );
    let fake_y_sha = run_git(&fake_y, &["rev-parse", "HEAD"]);
    let fake_y_desc = run_git(&fake_y, &["describe", "--always", "--dirty=-modified"]);

    // Helper to install executable shell stub.
    let write_exe = |path: &Path, body: &str| {
        fs::write(path, body).expect("write stub");
        let mut perms = fs::metadata(path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod");
    };

    // Stub cargo: handles `--version` cleanly and on `build` emits a stub .so file containing
    // the expected GIT_VERSION and 40-char GIT_SHA.
    let stub_cargo = stub_bin.join("cargo");
    write_exe(
        &stub_cargo,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
for arg in "$@"; do
  if [[ "$arg" == "--version" ]]; then
    echo "cargo 1.98.1-stub"
    exit 0
  fi
done
mkdir -p "${{CARGO_TARGET_DIR}}/x86_64-unknown-linux-gnu/release"
printf '\177ELF-stub-so\n{desc}\n{sha}\n' > "${{CARGO_TARGET_DIR}}/x86_64-unknown-linux-gnu/release/libyellowstone_grpc_geyser.so"
"#,
            desc = fake_y_desc,
            sha = fake_y_sha
        ),
    );

    // Stub readelf: mode controlled by STUB_READELF_MODE env var:
    //   "fail_ver"  -> fails with exit 1 on --version-info
    //   "empty_ver" -> returns 0 with empty GLIBC versions despite libc.so.6 in NEEDED
    //   "ok"        -> returns GLIBC_2.39
    let stub_readelf = stub_bin.join("llvm-readelf");
    write_exe(
        &stub_readelf,
        r#"#!/usr/bin/env bash
set -euo pipefail
case "${1:-}" in
  --version) echo "LLVM readelf stub 20.0" ;;
  -h)
    printf 'ELF Header:\n  Class: ELF64\n  Type: DYN (Shared object file)\n  Machine: Advanced Micro Devices X86-64\n'
    ;;
  --dyn-syms)
    printf '0000000000001000 100 FUNC GLOBAL DEFAULT 12 _create_plugin\n'
    ;;
  -d)
    printf ' 0x0000000000000001 (NEEDED) Shared library: [libc.so.6]\n'
    ;;
  --version-info)
    case "${STUB_READELF_MODE:-ok}" in
      fail_ver)
        echo "readelf: simulated --version-info failure" >&2
        exit 1
        ;;
      empty_ver)
        echo "Version symbols section '.gnu.version' contains 0 entries:"
        ;;
      ok)
        echo "0x0010:   Name: GLIBC_2.39  Flags: none  Version: 2"
        echo "0x0020:   Name: GLIBC_2.17  Flags: none  Version: 3"
        ;;
    esac
    ;;
  *)
    echo "unexpected stub readelf args: $*" >&2
    exit 2
    ;;
esac
"#,
    );

    let stub_strings = stub_bin.join("llvm-strings");
    write_exe(
        &stub_strings,
        r#"#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == "--version" ]]; then
  echo "LLVM strings stub 20.0"
  exit 0
fi
cat "$1"
"#,
    );

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{}", stub_bin.display(), orig_path);
    let script_in_fake_y = fake_y.join("scripts/build-lsb-tsw.sh");

    let run_build = |sysroot: &Path, out_dir: &Path, readelf_mode: &str| {
        Command::new("bash")
            .arg(&script_in_fake_y)
            .arg("--sysroot")
            .arg(sysroot)
            .arg("--out")
            .arg(out_dir)
            .env("PATH", &test_path)
            .env("LSB_CROSS_READELF", &stub_readelf)
            .env("LSB_CROSS_STRINGS", &stub_strings)
            .env("STUB_READELF_MODE", readelf_mode)
            .output()
            .expect("spawn build-lsb-tsw.sh")
    };

    // Case 1: Dirty Y-LS tree MUST fail.
    let dirty_y_file = fake_y.join("untracked-dirty.txt");
    fs::write(&dirty_y_file, "dirty\n").expect("write dirty y");
    let out1 = run_build(&fake_sysroot, &td_abs.join("out-1"), "ok");
    assert!(
        !out1.status.success(),
        "dirty Y-LS tree must fail build-lsb-tsw.sh"
    );
    let err1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        err1.contains("dirty Y-LS tree"),
        "expected dirty Y-LS error, got: {err1}"
    );
    fs::remove_file(&dirty_y_file).expect("clean dirty y");

    // Case 2: Dirty A-LS path dependency (solana-shm-accounts) MUST fail.
    let dirty_dep_file = fake_shm.join("dirty-dep.rs");
    fs::write(&dirty_dep_file, "// dirty path dep\n").expect("write dirty dep");
    let out2 = run_build(&fake_sysroot, &td_abs.join("out-2"), "ok");
    assert!(
        !out2.status.success(),
        "dirty A-LS path dependency must fail build-lsb-tsw.sh"
    );
    let err2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        err2.contains("dirty A-LS tree or path dependencies"),
        "expected dirty A-LS path dep error, got: {err2}"
    );
    fs::remove_file(&dirty_dep_file).expect("clean dirty dep");

    // Case 3: Missing / incomplete sysroot MUST fail (cannot produce sysroot digest manifest).
    let missing_sysroot = td_abs.join("does-not-exist-sysroot");
    let out3a = run_build(&missing_sysroot, &td_abs.join("out-3a"), "ok");
    assert!(!out3a.status.success(), "missing sysroot must fail");
    let empty_sysroot = td_abs.join("incomplete-sysroot");
    fs::create_dir_all(empty_sysroot.join("usr/include")).expect("mkdir incomplete");
    let out3b = run_build(&empty_sysroot, &td_abs.join("out-3b"), "ok");
    assert!(
        !out3b.status.success(),
        "sysroot missing libc.so.6 must fail"
    );

    // Case 4: readelf --version-info non-zero exit MUST fail (no `|| true`).
    let out4 = run_build(&fake_sysroot, &td_abs.join("out-4"), "fail_ver");
    assert!(
        !out4.status.success(),
        "symbol-version read failure must terminate build"
    );

    // Case 5: readelf --version-info returning 0 with no GLIBC_* while libc.so.6 is NEEDED MUST fail.
    let out5 = run_build(&fake_sysroot, &td_abs.join("out-5"), "empty_ver");
    assert!(
        !out5.status.success(),
        "empty GLIBC symbol versions with libc.so.6 NEEDED must terminate build"
    );
    let err5 = String::from_utf8_lossy(&out5.stderr);
    assert!(
        err5.contains("no GLIBC_* symbol versions"),
        "expected missing GLIBC error, got: {err5}"
    );

    // Case 6: Clean Y-LS + clean A-LS + valid sysroot + readable GLIBC_2.39 succeeds and writes
    // complete frozen provenance manifest and file-level sysroot digest manifest.
    let out6_dir = td_abs.join("out-6");
    let out6 = run_build(&fake_sysroot, &out6_dir, "ok");
    assert!(
        out6.status.success(),
        "clean build with valid stubs must succeed; stderr={}",
        String::from_utf8_lossy(&out6.stderr)
    );
    let sysroot_manifest_path = out6_dir.join("sysroot-manifest.sha256");
    assert!(
        sysroot_manifest_path.is_file(),
        "sysroot-manifest.sha256 must be emitted"
    );
    let sysroot_manifest_text =
        fs::read_to_string(&sysroot_manifest_path).expect("read sysroot-manifest.sha256");
    assert!(sysroot_manifest_text.contains("usr/include/stdio.h"));
    assert!(sysroot_manifest_text.contains("lib/x86_64-linux-gnu/libc.so.6"));

    let manifest_text =
        fs::read_to_string(out6_dir.join("build-manifest.json")).expect("read build-manifest.json");
    let manifest: serde_json::Value =
        serde_json::from_str(&manifest_text).expect("parse build-manifest.json");
    assert_eq!(manifest["schema"], "lsb-u2-build-manifest-v2");
    assert_eq!(manifest["git_sha"], fake_y_sha);
    assert_eq!(manifest["git_dirty"], false);
    assert_eq!(manifest["agave_git_sha"], fake_a_sha);
    assert_eq!(manifest["agave_git_dirty"], false);
    assert_eq!(
        manifest["path_dependencies"]["solana-shm-accounts"]["clean"],
        true
    );
    assert_eq!(
        manifest["path_dependencies"]["agave-geyser-plugin-interface"]["clean"],
        true
    );
    assert_eq!(manifest["sysroot"]["regular_file_count"], 2);
    assert_eq!(
        manifest["sysroot"]["manifest_file"],
        "sysroot-manifest.sha256"
    );
    assert_eq!(
        manifest["sysroot"]["manifest_sha256"]
            .as_str()
            .expect("manifest_sha256")
            .len(),
        64
    );
    assert_eq!(manifest["abi"]["highest_glibc"], "2.39");
    assert_eq!(
        manifest["build_input_sha256"]["build_script"]
            .as_str()
            .expect("build_script sha")
            .len(),
        64
    );
    assert_eq!(
        manifest["build_input_sha256"]["dep_solana_shm_accounts_cargo_lock"]
            .as_str()
            .expect("dep shm lock sha")
            .len(),
        64
    );
}

#[test]
fn i1_bootstrap_root_resolves_pre_activation_rooted_parent_from_ledger() {
    let td = TestDir::new("i1-parent-ok");
    let producer = start_producer(
        &td,
        91,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let t0 = now_ns();
    let s_slot: u64 = 500;
    let s_bank_id: u64 = 500_042;
    let s_blockhash = [0x50u8; 32];
    let f_slot: u64 = s_slot + 1;
    let f_bank_id: u64 = 501_007;
    let f_blockhash = [0x51u8; 32];

    // Before registration: competing fork at S (distinct blockhash, unrooted) + winning rooted S.
    producer
        .close_accounts(BankMeta {
            slot: s_slot,
            bank_id: 500_099,
            parent_slot: s_slot - 1,
            last_blockhash: [0x59u8; 32],
            parent_last_blockhash: [0x49u8; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: t0,
        })
        .expect("pre-reg competing blockmeta");
    producer
        .close_accounts(BankMeta {
            slot: s_slot,
            bank_id: s_bank_id,
            parent_slot: s_slot - 1,
            last_blockhash: s_blockhash,
            parent_last_blockhash: [0x49u8; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: t0 + 10,
        })
        .expect("pre-reg winning blockmeta");
    producer
        .on_rooted(s_slot, s_bank_id, Some(s_slot - 1), t0 + 20)
        .expect("pre-reg rooted");

    // Register at S = 500.
    let manifest = standard_manifest();
    let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
    assert_eq!(ack.coverage.activation_slot_exclusive, s_slot);

    // Finalized slot crosses S immediately at F = S + 1 whose parent is S <= activation_slot_exclusive.
    complete_bank_events(
        &producer,
        f_slot,
        f_bank_id,
        s_slot,
        f_blockhash,
        s_blockhash,
        &[([0x01; 32], [0x02; 32], 77, true, 9, &[0xaa, 0xbb], 1, None)],
        0,
        0,
        true,
        t0 + 10_000,
    );

    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        f_slot,
        f_bank_id,
        f_slot,
        0,
        &manifest[0..3],
        &[
            Some(([0x02; 32], 77, true, 9, vec![0xaa, 0xbb])),
            None,
            Some((SYSVAR_OWNER, 1, false, 0, clock_data(f_slot))),
        ],
    );
    let owned_batches = vec![OwnedBaselineBatch {
        record: b0.record,
        raw_request: b0.raw_request.clone(),
        raw_response: b0.raw_response.clone(),
    }];
    let baseline_digest = compute_baselines_digest(&owned_batches).expect("baseline digest");
    producer.submit_baseline(b0).expect("submit b0");

    let ready = producer
        .finish_baseline_checked(ack.coverage.ack_digest, 1, baseline_digest)
        .expect("BootstrapRoot at F = S + 1 must resolve rooted parent from source ledger");
    assert_eq!(ready.first_generation, 1);
    assert_eq!(ready.coverage.anchor_slot, f_slot);
    assert_eq!(ready.coverage.anchor_bank_id, f_bank_id);

    let page = read_generation_page(&producer, ack.coverage.coverage_epoch, 1);
    assert_ne!(
        page.bank().flags & BANK_FLAG_PARENT_ID_PRESENT,
        0,
        "BootstrapRoot must set BANK_FLAG_PARENT_ID_PRESENT"
    );
    assert_eq!(page.bank().parent_slot, s_slot);
    assert_eq!(page.bank().parent_bank_id, s_bank_id);
    assert_eq!(page.bank().parent_last_blockhash, s_blockhash);

    // Verify normal covered DeltaProof descendant S + 2 still resolves parent via covered banks.
    let next_slot = f_slot + 1;
    let next_bank_id = 502_009;
    complete_bank_events(
        &producer,
        next_slot,
        next_bank_id,
        f_slot,
        [0x52u8; 32],
        f_blockhash,
        &[],
        0,
        0,
        false,
        t0 + 20_000,
    );
    let page2 = read_generation_page(&producer, ack.coverage.coverage_epoch, 2);
    assert_ne!(page2.bank().flags & BANK_FLAG_PARENT_ID_PRESENT, 0);
    assert_eq!(page2.bank().parent_slot, f_slot);
    assert_eq!(page2.bank().parent_bank_id, f_bank_id);
}

#[test]
fn i1_bootstrap_root_rejects_unrooted_or_ambiguous_pre_activation_parent() {
    #[derive(Clone, Copy)]
    enum NegCase {
        Unrooted,
        AmbiguousRoots,
        AmbiguousDuplicateBlockhash,
        BlockhashMismatch,
    }

    for (idx, case) in [
        NegCase::Unrooted,
        NegCase::AmbiguousRoots,
        NegCase::AmbiguousDuplicateBlockhash,
        NegCase::BlockhashMismatch,
    ]
    .into_iter()
    .enumerate()
    {
        let td = TestDir::new(&format!("i1-parent-neg-{idx}"));
        let producer = start_producer(
            &td,
            92 + idx as u8,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let t0 = now_ns();
        let s_slot: u64 = 600 + (idx as u64) * 100;
        let s_bank_id: u64 = s_slot * 10 + 1;
        let s_blockhash = [0x60u8 + idx as u8; 32];
        let f_slot: u64 = s_slot + 1;
        let f_bank_id: u64 = f_slot * 10 + 1;

        match case {
            NegCase::Unrooted => {
                producer
                    .close_accounts(BankMeta {
                        slot: s_slot,
                        bank_id: s_bank_id,
                        parent_slot: s_slot - 1,
                        last_blockhash: s_blockhash,
                        parent_last_blockhash: [0x5fu8; 32],
                        executed_transaction_count: 0,
                        entries_count: 0,
                        callback_mono_ns: t0,
                    })
                    .expect("pre-reg unrooted blockmeta");
            }
            NegCase::AmbiguousRoots => {
                producer
                    .close_accounts(BankMeta {
                        slot: s_slot,
                        bank_id: s_bank_id,
                        parent_slot: s_slot - 1,
                        last_blockhash: s_blockhash,
                        parent_last_blockhash: [0x5fu8; 32],
                        executed_transaction_count: 0,
                        entries_count: 0,
                        callback_mono_ns: t0,
                    })
                    .expect("pre-reg blockmeta");
                producer
                    .on_rooted(s_slot, s_bank_id, Some(s_slot - 1), t0 + 10)
                    .expect("first root");
                producer
                    .on_rooted(s_slot, s_bank_id + 1, Some(s_slot - 1), t0 + 20)
                    .expect("conflicting second root");
            }
            NegCase::AmbiguousDuplicateBlockhash => {
                producer
                    .close_accounts(BankMeta {
                        slot: s_slot,
                        bank_id: s_bank_id,
                        parent_slot: s_slot - 1,
                        last_blockhash: s_blockhash,
                        parent_last_blockhash: [0x5fu8; 32],
                        executed_transaction_count: 0,
                        entries_count: 0,
                        callback_mono_ns: t0,
                    })
                    .expect("first blockmeta");
                producer
                    .close_accounts(BankMeta {
                        slot: s_slot,
                        bank_id: s_bank_id + 1,
                        parent_slot: s_slot - 1,
                        last_blockhash: s_blockhash,
                        parent_last_blockhash: [0x5fu8; 32],
                        executed_transaction_count: 0,
                        entries_count: 0,
                        callback_mono_ns: t0 + 10,
                    })
                    .expect("duplicate blockhash sibling blockmeta");
                producer
                    .on_rooted(s_slot, s_bank_id, Some(s_slot - 1), t0 + 20)
                    .expect("root");
            }
            NegCase::BlockhashMismatch => {
                producer
                    .close_accounts(BankMeta {
                        slot: s_slot,
                        bank_id: s_bank_id,
                        parent_slot: s_slot - 1,
                        last_blockhash: [0xeeu8; 32],
                        parent_last_blockhash: [0x5fu8; 32],
                        executed_transaction_count: 0,
                        entries_count: 0,
                        callback_mono_ns: t0,
                    })
                    .expect("mismatched blockhash blockmeta");
                producer
                    .on_rooted(s_slot, s_bank_id, Some(s_slot - 1), t0 + 10)
                    .expect("root");
            }
        }

        let manifest = standard_manifest();
        let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
        assert_eq!(ack.coverage.activation_slot_exclusive, s_slot);

        complete_bank_events(
            &producer,
            f_slot,
            f_bank_id,
            s_slot,
            [0x70u8 + idx as u8; 32],
            s_blockhash,
            &[],
            0,
            0,
            true,
            t0 + 10_000,
        );

        let b0 = make_rpc_baseline_batch(
            ack.coverage.ack_digest,
            0,
            f_slot,
            f_bank_id,
            f_slot,
            0,
            &manifest[0..3],
            &[
                Some(([0x02; 32], 10, false, 0, vec![1])),
                None,
                Some((SYSVAR_OWNER, 1, false, 0, clock_data(f_slot))),
            ],
        );
        let owned_batches = vec![OwnedBaselineBatch {
            record: b0.record,
            raw_request: b0.raw_request.clone(),
            raw_response: b0.raw_response.clone(),
        }];
        let baseline_digest = compute_baselines_digest(&owned_batches).expect("baseline digest");
        producer.submit_baseline(b0).expect("submit b0");

        let (code, detail) = producer
            .finish_baseline_checked(ack.coverage.ack_digest, 1, baseline_digest)
            .expect_err("unproven or ambiguous pre-activation parent must fail closed");
        assert_eq!(code, IpcErrorCode::InvalidRequest);
        assert!(
            detail.contains("parent_id_present=1"),
            "expected codec parent_id_present=1 rejection, got: {detail}"
        );
        let ep = producer.active_epoch().expect("active epoch");
        assert!(ep.is_revoked());
        assert_eq!(ep.fatal_reason(), Some(Invalidation::SourceConflict));
        assert_eq!(ep.fatal_trigger(), Some("bootstrap_verified_completion"));
    }
}

#[test]
fn i2_revocation_captures_first_cause_suppresses_callback_flood_and_flushes_on_recovery() {
    use yellowstone_grpc_geyser::publication::revocation_log::{
        CallbackErrorKind, CallbackLogOutcome, REVOCATION_SUMMARY_INTERVAL_NS,
    };

    let td = TestDir::new("i2-log-suppress");
    let producer = start_producer(
        &td,
        96,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let manifest = standard_manifest();
    let ack1 = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
    let ep1 = producer.active_epoch().expect("active epoch 1");

    // Trigger revocation via explicit first-cause trigger (and verify a second invalidation does
    // not overwrite the first cause).
    let t_base = monotonic_now_ns().expect("monotonic clock");
    producer
        .invalidate_with_cause(
            Invalidation::DeadFork,
            "dead_slot_not_proven_unrelated_to_published",
        )
        .expect("invalidate");
    ep1.invalidate_with_cause(Invalidation::LateData, "second_trigger_ignored");

    assert!(ep1.is_revoked());
    assert_eq!(ep1.fatal_reason(), Some(Invalidation::DeadFork));
    assert_eq!(
        ep1.fatal_trigger(),
        Some("dead_slot_not_proven_unrelated_to_published")
    );
    assert_eq!(
        producer.registry().revocation_log().revoked_epoch(),
        ack1.coverage.coverage_epoch
    );

    // Burst of callbacks while revoked: all suppressed within 60s, counted lock-free by kind.
    for i in 0..50u64 {
        let acc_err = producer
            .admit_account(BorrowedAccount {
                slot: 1000 + i,
                bank_id: 1000 + i,
                key: manifest[0].key,
                owner: [0x02; 32],
                lamports: 10,
                executable: false,
                rent_epoch: 0,
                data: &[1, 2, 3],
                write_version: i + 1,
                signature: None,
                callback_mono_ns: t_base + 1_000 + i,
            })
            .expect_err("revoked account intake must fail");
        assert_eq!(
            producer.report_callback_error(
                CallbackErrorKind::Account,
                &acc_err,
                t_base + 1_000 + i,
            ),
            CallbackLogOutcome::Suppressed
        );

        let st_err = producer
            .on_processed(1000 + i, 1000 + i, Some(999 + i), t_base + 2_000 + i)
            .expect_err("revoked bank status must fail");
        assert_eq!(
            producer.report_callback_error(
                CallbackErrorKind::BankStatus,
                &st_err,
                t_base + 2_000 + i,
            ),
            CallbackLogOutcome::Suppressed
        );
    }

    assert_eq!(
        producer
            .registry()
            .revocation_log()
            .episode_suppressed_total(),
        100
    );

    // Crossing the 60s boundary emits exactly one summary line with per-kind counts.
    let summary_ts = t_base
        .saturating_add(REVOCATION_SUMMARY_INTERVAL_NS)
        .saturating_add(1_000_000_000);
    let dead_err = producer
        .on_dead_slot(1200)
        .expect_err("revoked dead slot must fail");
    match producer.report_callback_error(CallbackErrorKind::DeadSlot, &dead_err, summary_ts) {
        CallbackLogOutcome::EmittedSummary {
            epoch,
            reason,
            window,
            episode_total,
        } => {
            assert_eq!(epoch, 1);
            assert_eq!(reason, Some(Invalidation::DeadFork));
            assert_eq!(window.account, 50);
            assert_eq!(window.bank_status, 50);
            assert_eq!(window.dead_slot, 1);
            assert_eq!(window.total(), 101);
            assert_eq!(episode_total, 101);
        }
        other => panic!("expected EmittedSummary after 60s, got {other:?}"),
    }

    // Re-registering epoch 2 recovers and resets revoked suppression state.
    let ack2 = register_epoch(
        &producer,
        manifest,
        ack1.coverage.coverage_epoch,
        Limits::hard_limits(),
    );
    assert_eq!(ack2.coverage.coverage_epoch, 2);
    assert_eq!(producer.registry().revocation_log().revoked_epoch(), 0);
}

#[test]
fn p1_01_channel_loss_blocks_bootstrap_root_parent_resolution() {
    let td = TestDir::new("p1-01-channel-loss");
    let producer = start_producer(
        &td,
        97,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let t0 = now_ns();
    let s_slot: u64 = 550;
    let s_bank_id: u64 = 550_042;
    let s_blockhash = [0x55u8; 32];
    let f_slot: u64 = s_slot + 1;
    let f_bank_id: u64 = 551_007;

    // Pre-registration: slot S has matching BlockMeta + Rooted in the ledger.
    producer
        .close_accounts(BankMeta {
            slot: s_slot,
            bank_id: s_bank_id,
            parent_slot: s_slot - 1,
            last_blockhash: s_blockhash,
            parent_last_blockhash: [0x54u8; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: t0,
        })
        .expect("pre-reg blockmeta");
    producer
        .on_rooted(s_slot, s_bank_id, Some(s_slot - 1), t0 + 10)
        .expect("pre-reg rooted");
    producer.flush().expect("flush pre-reg ledger");

    // Simulate a full-channel drop of a conflicting Rooted / same-hash sibling at slot S.
    producer.ancestry_loss_state().record_channel_full(s_slot);

    // Register at S = 550 and finish at F = S + 1.
    let manifest = standard_manifest();
    let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
    assert_eq!(ack.coverage.activation_slot_exclusive, s_slot);

    complete_bank_events(
        &producer,
        f_slot,
        f_bank_id,
        s_slot,
        [0x56u8; 32],
        s_blockhash,
        &[],
        0,
        0,
        true,
        t0 + 10_000,
    );

    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        f_slot,
        f_bank_id,
        f_slot,
        0,
        &manifest[0..3],
        &[
            Some(([0x02; 32], 10, false, 0, vec![1])),
            None,
            Some((SYSVAR_OWNER, 1, false, 0, clock_data(f_slot))),
        ],
    );
    let owned_batches = vec![OwnedBaselineBatch {
        record: b0.record,
        raw_request: b0.raw_request.clone(),
        raw_response: b0.raw_response.clone(),
    }];
    let baseline_digest = compute_baselines_digest(&owned_batches).expect("baseline digest");
    producer.submit_baseline(b0).expect("submit b0");

    // Sticky channel-loss marker must refuse parent resolution so U1 rejects fail-closed.
    let (code, detail) = producer
        .finish_baseline_checked(ack.coverage.ack_digest, 1, baseline_digest)
        .expect_err("channel loss covering parent slot S must fail closed");
    assert_eq!(code, IpcErrorCode::InvalidRequest);
    assert!(
        detail.contains("parent_id_present=1"),
        "expected parent_id_present=1 rejection after ledger loss, got: {detail}"
    );
    let ep = producer.active_epoch().expect("active epoch");
    assert!(ep.is_revoked());
    assert_eq!(ep.fatal_reason(), Some(Invalidation::SourceConflict));
}

#[test]
fn p2_02_concurrent_revocation_winner_aligns_reason_trigger_and_control_fatal_code() {
    let td = TestDir::new("p2-02-race");
    let producer = start_producer(
        &td,
        98,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let manifest = standard_manifest();
    let mut prev_epoch = 0u64;

    for _ in 0..32 {
        let ack = register_epoch(
            &producer,
            manifest.clone(),
            prev_epoch,
            Limits::hard_limits(),
        );
        prev_epoch = ack.coverage.coverage_epoch;
        let ep = producer.active_epoch().expect("active epoch");

        let barrier = Arc::new(Barrier::new(2));
        let ep_a = Arc::clone(&ep);
        let b_a = Arc::clone(&barrier);
        let t_a = std::thread::spawn(move || {
            b_a.wait();
            ep_a.invalidate_with_cause(Invalidation::DeadFork, "race_trigger_dead_fork");
        });

        let ep_b = Arc::clone(&ep);
        let b_b = Arc::clone(&barrier);
        let t_b = std::thread::spawn(move || {
            b_b.wait();
            ep_b.invalidate_with_cause(Invalidation::LateData, "race_trigger_late_data");
        });

        t_a.join().expect("thread A");
        t_b.join().expect("thread B");

        let reason = ep.fatal_reason().expect("fatal_reason must be set");
        let trigger = ep.fatal_trigger().expect("fatal_trigger must be set");
        let ctrl_code = ep.control_snapshot().fatal_code;
        assert_eq!(ctrl_code, reason.code());
        match (reason, trigger) {
            (Invalidation::DeadFork, "race_trigger_dead_fork")
            | (Invalidation::LateData, "race_trigger_late_data") => {}
            other => panic!("mismatched first-cause (reason, trigger) pair: {other:?}"),
        }
    }
}

#[test]
fn p2_02_distinct_ipc_rejection_points_record_specific_triggers() {
    let td = TestDir::new("p2-02-ipc-triggers");
    let mut lim = Limits::hard_limits();
    lim.control_frame_bytes = 2048;
    let producer = start_producer(
        &td,
        99,
        lim,
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        true,
    );
    let manifest = standard_manifest();
    let source_digest = producer.registry().source_digest();
    let mut prev_epoch = 0u64;

    // Helper: connect owner via IPC and register a fresh epoch (consumes request_id 1 and 2).
    let connect_and_register = |prev_ep: u64| -> (IpcControlClient, u64) {
        let mut client =
            IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("ipc connect");
        let _ = client.hello().expect("Hello req_id=1");
        let ack = client
            .register_manifest(source_digest, prev_ep, lim, &manifest)
            .expect("RegisterManifest req_id=2");
        (client, ack.coverage.coverage_epoch)
    };

    // 1. Out-of-order request_id (replay request_id = 2 instead of 3).
    {
        let (mut c, ep_num) = connect_and_register(prev_epoch);
        prev_epoch = ep_num;
        let bad_hdr = make_ipc_header(IpcOpcode::Close.as_u16(), 2, 0, ep_num);
        let (resp_hdr, _) = c.send_raw_frame(&bad_hdr, &[]).expect("error frame");
        assert_eq!(resp_hdr.opcode, 0xffff);
        let ep = producer.active_epoch().expect("active epoch");
        assert_eq!(ep.fatal_trigger(), Some("ipc_request_id_out_of_order"));
    }

    // 2. Unknown opcode (0x00fe with valid request_id = 3).
    {
        let (mut c, ep_num) = connect_and_register(prev_epoch);
        prev_epoch = ep_num;
        let bad_hdr = make_ipc_header(0x00fe, 3, 0, ep_num);
        let (resp_hdr, _) = c.send_raw_frame(&bad_hdr, &[]).expect("error frame");
        assert_eq!(resp_hdr.opcode, 0xffff);
        let ep = producer.active_epoch().expect("active epoch");
        assert_eq!(ep.fatal_trigger(), Some("ipc_unknown_opcode"));
    }

    // 3. Invalid IPC header magic (corrupt first byte).
    {
        let (mut c, ep_num) = connect_and_register(prev_epoch);
        prev_epoch = ep_num;
        let mut bad_hdr = make_ipc_header(IpcOpcode::Close.as_u16(), 3, 0, ep_num);
        bad_hdr.magic[0] = b'X';
        let (resp_hdr, _) = c.send_raw_frame(&bad_hdr, &[]).expect("error frame");
        assert_eq!(resp_hdr.opcode, 0xffff);
        let ep = producer.active_epoch().expect("active epoch");
        assert_eq!(
            ep.fatal_trigger(),
            Some("ipc_invalid_header_magic_or_version")
        );
    }

    // 4. Truncated FinishBaseline payload (request_id = 3, payload_len = 4).
    {
        let (mut c, ep_num) = connect_and_register(prev_epoch);
        prev_epoch = ep_num;
        let bad_hdr = make_ipc_header(IpcOpcode::FinishBaseline.as_u16(), 3, 4, ep_num);
        let (resp_hdr, _) = c
            .send_raw_frame(&bad_hdr, &[1, 2, 3, 4])
            .expect("error frame");
        assert_eq!(resp_hdr.opcode, 0xffff);
        let ep = producer.active_epoch().expect("active epoch");
        assert_eq!(
            ep.fatal_trigger(),
            Some("ipc_finish_baseline_decode_failed")
        );
    }

    // 5. Explicit owner Close.
    {
        let (mut c, ep_num) = connect_and_register(prev_epoch);
        c.close(ep_num).expect("explicit owner Close");
        let ep = producer.active_epoch().expect("active epoch");
        assert_eq!(ep.fatal_trigger(), Some("ipc_owner_explicit_close"));
    }
}

/// Builds a multi-key manifest (63 AmmState keys + Clock sysvar) sized so each Descendant
/// publication takes tens of milliseconds in debug mode, exercising real encode/hash/decode work.
fn large_heartbeat_manifest(num_amm_keys: usize, max_data_len: u64) -> Vec<ManifestEntry> {
    let mut entries = Vec::with_capacity(num_amm_keys + 1);
    for i in 0..num_amm_keys {
        let mut key = [0u8; 32];
        key[0] = 0x20;
        key[1..9].copy_from_slice(&(i as u64 + 1).to_le_bytes());
        entries.push(ManifestEntry {
            key,
            roles: 1,
            max_data_len,
            presence_policy: PresencePolicy::MustPresent,
            source_class: SourceClass::AmmState,
        });
    }
    entries.push(ManifestEntry {
        key: CLOCK_SYSVAR_KEY,
        roles: 1 << 13,
        max_data_len: 40,
        presence_policy: PresencePolicy::MustPresent,
        source_class: SourceClass::ProgramAndRuntime,
    });
    sorted_manifest(&mut entries);
    entries
}

/// Bootstraps `producer` to Ready (gen 1 at slot 100) for an arbitrary sorted manifest containing
/// `CLOCK_SYSVAR_KEY` and `MustPresent` AmmState keys.
fn bootstrap_ready_at_slot_100_for_manifest(
    producer: &PublicationProducer,
    manifest: &[ManifestEntry],
    amm_payload_len: usize,
    limits: Limits,
) -> RegistrationAck {
    producer.observe_callback(97);
    let ack = register_epoch(producer, manifest.to_vec(), 0, limits);
    assert_eq!(ack.coverage.activation_slot_exclusive, 97);
    let t0 = now_ns();

    complete_bank_events(
        producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    complete_bank_events(
        producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 10_000,
    );
    complete_bank_events(
        producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 20_000,
    );

    let chunk_size = 16usize;
    let mut batches = Vec::new();
    let mut owned_batches = Vec::new();
    let mut batch_id = 0u64;
    let mut first_key_index = 0usize;
    while first_key_index < manifest.len() {
        let end = (first_key_index + chunk_size).min(manifest.len());
        let slice = &manifest[first_key_index..end];
        let values: Vec<Option<RpcAccountSpec>> = slice
            .iter()
            .enumerate()
            .map(|(j, entry)| {
                if entry.key == CLOCK_SYSVAR_KEY {
                    Some((SYSVAR_OWNER, 1, false, 0, clock_data(99)))
                } else {
                    let fill = ((first_key_index + j) & 0xff) as u8;
                    Some(([0x02; 32], 100, false, 0, vec![fill; amm_payload_len]))
                }
            })
            .collect();
        let batch = make_rpc_baseline_batch(
            ack.coverage.ack_digest,
            batch_id,
            99,
            99,
            98,
            first_key_index as u32,
            slice,
            &values,
        );
        owned_batches.push(OwnedBaselineBatch {
            record: batch.record,
            raw_request: batch.raw_request.clone(),
            raw_response: batch.raw_response.clone(),
        });
        batches.push(batch);
        batch_id += 1;
        first_key_index = end;
    }

    let baseline_digest = compute_baselines_digest(&owned_batches).expect("baseline digest");
    let batch_count = batches.len() as u32;
    for batch in batches {
        producer.submit_baseline(batch).expect("submit baseline");
    }
    let ready = producer
        .finish_baseline_checked(ack.coverage.ack_digest, batch_count, baseline_digest)
        .expect("finish baseline");
    assert_eq!(ready.first_generation, 1);
    assert_eq!(ready.coverage.anchor_slot, 100);
    ack
}

/// Helper: enqueues all bank events for a child bank without calling `flush()`, optionally
/// withholding `ReconstructionReceipt` so callers can stage a multi-bank backlog and release
/// it in a single drain.
#[allow(clippy::too_many_arguments)]
fn enqueue_child_bank_no_flush(
    producer: &PublicationProducer,
    slot: u64,
    parent_slot: u64,
    last_bh: [u8; 32],
    parent_bh: [u8; 32],
    extra_accounts: &[ExtraAccountSpec<'_>],
    send_receipt: bool,
    mono_ns: u64,
) -> ReconstructionReceipt {
    producer
        .on_created_bank(slot, slot, Some(parent_slot), mono_ns)
        .expect("created bank");
    feed_four_sysvars(producer, slot, slot, mono_ns + 10);
    for (idx, &(k, owner, lamports, exec, rent, data, wv, sig)) in extra_accounts.iter().enumerate()
    {
        commit_account(
            producer,
            slot,
            slot,
            k,
            owner,
            lamports,
            exec,
            rent,
            data,
            wv,
            sig,
            mono_ns + 20 + idx as u64,
        )
        .expect("commit extra account");
    }
    producer
        .close_accounts(BankMeta {
            slot,
            bank_id: slot,
            parent_slot,
            last_blockhash: last_bh,
            parent_last_blockhash: parent_bh,
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: mono_ns + 100,
        })
        .expect("close_accounts");
    producer
        .on_processed(slot, slot, Some(parent_slot), mono_ns + 110)
        .expect("processed");
    let receipt = ReconstructionReceipt {
        slot,
        bank_id: slot,
        parent_slot,
        sysvar_mask: 0x0f,
        footer_required: false,
        footer_present: false,
        tx_count: 0,
        entry_count: 0,
        blockmeta_digest: hash_block_meta_fields(slot, slot, parent_slot, last_bh, parent_bh, 0, 0),
        footer_digest: [0u8; 32],
    };
    if send_receipt {
        producer.on_reconstructed(receipt).expect("reconstructed");
    }
    receipt
}

#[test]
fn heartbeat_stays_fresh_across_back_to_back_descendant_publications() {
    let td = TestDir::new("hb-back-to-back");
    let hb_interval_ns: u64 = 15_000_000; // 15 ms
    let timing = ProducerTimingConfig {
        heartbeat_interval_ns: hb_interval_ns,
        ..ProducerTimingConfig::default()
    };
    let limits = Limits::hard_limits();
    let producer = start_producer(
        &td,
        101,
        limits,
        ExtraBudgetCaps::hard_caps(),
        timing,
        false,
    );

    // 63 AmmState keys * 16 KiB + Clock sysvar (~1 MiB account payload + ~1.4 MiB baseline JSON)
    // so each descendant verify/publish does real work (~tens of ms in debug).
    let manifest = large_heartbeat_manifest(63, 16_384);
    let _ack = bootstrap_ready_at_slot_100_for_manifest(&producer, &manifest, 16_384, limits);

    // Calibrate single-publication duration on this machine by publishing slot 101 alone.
    let single_start = monotonic_now_ns().expect("mono start");
    complete_bank_events(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[],
        0,
        0,
        false,
        now_ns(),
    );
    let single_pub_ns = monotonic_now_ns()
        .expect("mono end")
        .saturating_sub(single_start);
    assert_eq!(
        producer
            .control_snapshot()
            .expect("ctrl 101")
            .latest_generation,
        2
    );

    // Stage a backlog of 12 completed child banks (slots 102..=113): hold back slot 102's
    // ReconstructionReceipt so 103..=113 all sit completed in bank_mgr waiting on 102.
    let backlog_count: u64 = 12;
    let first_backlog_slot: u64 = 102;
    let last_backlog_slot: u64 = first_backlog_slot + backlog_count - 1;
    let t_stage = now_ns();
    let receipt_102 = enqueue_child_bank_no_flush(
        &producer,
        first_backlog_slot,
        101,
        [first_backlog_slot as u8; 32],
        [101u8; 32],
        &[],
        false,
        t_stage,
    );
    for slot in (first_backlog_slot + 1)..=last_backlog_slot {
        enqueue_child_bank_no_flush(
            &producer,
            slot,
            slot - 1,
            [slot as u8; 32],
            [(slot - 1) as u8; 32],
            &[],
            true,
            t_stage + (slot - first_backlog_slot) * 1_000,
        );
    }
    producer.flush().expect("flush staged children");
    assert_eq!(
        producer
            .control_snapshot()
            .expect("ctrl before release")
            .latest_generation,
        2,
        "children 103..=113 must remain queued behind unsealed slot 102"
    );

    // Wait one heartbeat interval so the worker has a fresh baseline heartbeat before release.
    std::thread::sleep(Duration::from_millis(25));

    let target_gen = 2 + backlog_count;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let max_gap_ns = Arc::new(AtomicU64::new(0));
    let hb_advances = Arc::new(AtomicU64::new(0));
    let initial_hb = producer
        .control_snapshot()
        .expect("initial ctrl")
        .heartbeat_mono_ns;

    let prod_mon = Arc::clone(&producer);
    let stop_mon = Arc::clone(&stop);
    let max_gap_mon = Arc::clone(&max_gap_ns);
    let advances_mon = Arc::clone(&hb_advances);
    let monitor = std::thread::spawn(move || {
        let mut last_seen_hb = initial_hb;
        while !stop_mon.load(Ordering::Acquire) {
            if let Some(snap) = prod_mon.control_snapshot() {
                let now = monotonic_now_ns().expect("monitor mono");
                let gap = now.saturating_sub(snap.heartbeat_mono_ns);
                max_gap_mon.fetch_max(gap, Ordering::AcqRel);
                if snap.heartbeat_mono_ns > last_seen_hb {
                    advances_mon.fetch_add(1, Ordering::AcqRel);
                    last_seen_hb = snap.heartbeat_mono_ns;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });

    // Release all 12 descendants through one drain by delivering slot 102's receipt.
    producer
        .on_reconstructed(receipt_102)
        .expect("release slot 102");

    // Wait for the worker main loop to publish all 12 generations without calling flush().
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let snap = producer.control_snapshot().expect("poll ctrl");
        assert_eq!(
            snap.state,
            Some(ControlState::Ready),
            "epoch must stay Ready while draining descendant backlog"
        );
        if snap.latest_generation == target_gen {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for latest_generation == {target_gen}, stuck at {}",
            snap.latest_generation
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    stop.store(true, Ordering::Release);
    monitor.join().expect("join heartbeat monitor");

    let observed_max_gap_ns = max_gap_ns.load(Ordering::Acquire);
    let observed_advances = hb_advances.load(Ordering::Acquire);
    // Theoretical bound with per-generation heartbeat refreshes is:
    //   heartbeat_interval_ns + T_single_pub.
    // Allow generous scheduling headroom (3x single_pub + 4x interval), which is still far
    // below 12 back-to-back publications with zero refreshes.
    let bound_ns = hb_interval_ns
        .saturating_mul(4)
        .saturating_add(single_pub_ns.saturating_mul(3));
    assert!(
        observed_max_gap_ns < bound_ns,
        "heartbeat starved during back-to-back descendant publications: max_gap_ms={:.2} >= bound_ms={:.2} (interval_ms={:.2}, single_pub_ms={:.2}, hb_advances={observed_advances})",
        observed_max_gap_ns as f64 / 1_000_000.0,
        bound_ns as f64 / 1_000_000.0,
        hb_interval_ns as f64 / 1_000_000.0,
        single_pub_ns as f64 / 1_000_000.0,
    );
    assert!(
        observed_advances >= 2,
        "expected heartbeat to advance multiple times during {backlog_count} back-to-back publications, got {observed_advances}"
    );
    assert_eq!(
        producer
            .control_snapshot()
            .expect("final ctrl")
            .latest_generation,
        target_gen
    );
}

#[test]
fn heartbeat_stays_fresh_during_synthetic_intake_burst_and_preserves_p1_05() {
    let td = TestDir::new("hb-intake-burst-p105");
    let hb_interval_ns: u64 = 10_000_000; // 10 ms
    let timing = ProducerTimingConfig {
        heartbeat_interval_ns: hb_interval_ns,
        ..ProducerTimingConfig::default()
    };
    let limits = Limits::hard_limits();
    let producer = start_producer(
        &td,
        102,
        limits,
        ExtraBudgetCaps::hard_caps(),
        timing,
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, limits);

    // Stage slot 101 so it has everything except ReconstructionReceipt.
    let t0 = now_ns();
    let receipt_101 = enqueue_child_bank_no_flush(
        &producer,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[],
        false,
        t0,
    );
    producer.flush().expect("flush staged slot 101");

    // Create child bank 102 so the synthetic intake burst lands on an active pending bank.
    producer
        .on_created_bank(102, 102, Some(101), t0 + 1_000)
        .expect("created bank 102");
    producer.flush().expect("flush bank 102");

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let start_barrier = Arc::new(Barrier::new(2));
    let max_gap_ns = Arc::new(AtomicU64::new(0));
    let hb_advances = Arc::new(AtomicU64::new(0));
    let initial_hb = producer
        .control_snapshot()
        .expect("initial ctrl")
        .heartbeat_mono_ns;

    let prod_mon = Arc::clone(&producer);
    let stop_mon = Arc::clone(&stop);
    let barrier_mon = Arc::clone(&start_barrier);
    let max_gap_mon = Arc::clone(&max_gap_ns);
    let advances_mon = Arc::clone(&hb_advances);
    let monitor = std::thread::spawn(move || {
        let mut last_seen_hb = initial_hb;
        barrier_mon.wait();
        while !stop_mon.load(Ordering::Acquire) {
            if let Some(snap) = prod_mon.control_snapshot() {
                let now = monotonic_now_ns().expect("monitor mono");
                let gap = now.saturating_sub(snap.heartbeat_mono_ns);
                max_gap_mon.fetch_max(gap, Ordering::AcqRel);
                if snap.heartbeat_mono_ns > last_seen_hb {
                    advances_mon.fetch_add(1, Ordering::AcqRel);
                    last_seen_hb = snap.heartbeat_mono_ns;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    start_barrier.wait();

    // Flood intake_rx with 8,000 tracked 1 KiB account updates on bank 102, followed immediately
    // by ClearedBank(101, 101) at the tail of intake_rx and ReconstructionReceipt(101) on
    // control_rx. Bounded intake draining must refresh the heartbeat during the burst AND must
    // NOT touch control_rx or publish bank 101 before ClearedBank(101, 101) is drained (P1-05).
    let payload = [0x5au8; 1024];
    for i in 0..8_000u64 {
        commit_account(
            &producer,
            102,
            102,
            [0x01; 32],
            [0x02; 32],
            1_000 + i,
            false,
            0,
            &payload,
            10_000 + i,
            None,
            t0 + 2_000 + i,
        )
        .expect("commit synthetic intake burst account");
    }
    producer
        .close_accounts(BankMeta {
            slot: 102,
            bank_id: 102,
            parent_slot: 101,
            last_blockhash: [102u8; 32],
            parent_last_blockhash: [101u8; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: t0 + 20_000,
        })
        .expect("blockmeta bank 102 proving parent hash [101u8; 32]");
    producer
        .on_cleared_bank(101, 101)
        .expect("enqueue ClearedBank(101, 101) at tail of intake burst");
    producer
        .on_reconstructed(receipt_101)
        .expect("enqueue ReconstructionReceipt(101) on control_rx");

    // Wait for the burst and revocation to finish draining.
    producer.flush().expect("flush after intake burst");

    stop.store(true, Ordering::Release);
    monitor.join().expect("join heartbeat monitor");

    let observed_max_gap_ns = max_gap_ns.load(Ordering::Acquire);
    let observed_advances = hb_advances.load(Ordering::Acquire);
    let bound_ns: u64 = 100_000_000; // 100 ms (10x the 10 ms interval; well below an unrefreshed 8k burst)
    assert!(
        observed_max_gap_ns < bound_ns,
        "heartbeat starved during synthetic intake burst: max_gap_ms={:.2} >= bound_ms={:.2} (hb_advances={observed_advances})",
        observed_max_gap_ns as f64 / 1_000_000.0,
        bound_ns as f64 / 1_000_000.0,
    );
    assert!(
        observed_advances >= 2,
        "expected heartbeat to advance multiple times during synthetic intake burst, got {observed_advances}"
    );

    // P1-05: ClearedBank(101, 101) MUST have taken effect before ReconstructionReceipt(101)
    // and publication, so bank 101 was retired without ever publishing generation 2.
    let snap = producer.control_snapshot().expect("final ctrl");
    assert_eq!(snap.state, Some(ControlState::Ready));
    assert_eq!(
        snap.latest_generation, 1,
        "P1-05 violated: cleared bank 101 must never publish ahead of intake drain"
    );
    let st101 = producer
        .query_bank_status((101, 101))
        .expect("query 101")
        .expect("active epoch");
    assert!(st101.target_retired && !st101.target_completed);
    let st102 = producer
        .query_bank_status((102, 102))
        .expect("query 102")
        .expect("active epoch");
    assert!(st102.target_retired && !st102.target_completed);
}

#[test]
fn explicit_close_then_fresh_process_reregister_advances_epoch_and_keeps_guards() {
    let td = TestDir::new("close-rereg-fresh-proc");
    let producer = start_producer(
        &td,
        103,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        true,
    );
    let manifest = standard_manifest();

    // 1. owner1 connects via IPC and registers epoch 1 with previous_epoch=0.
    let mut owner1 =
        IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("connect owner1");
    let (src1, lims1) = owner1.hello().expect("hello owner1");
    let src_digest = domain_hash("source", &encode_source(&src1));
    let ack1 = owner1
        .register_manifest(src_digest, 0, lims1, &manifest)
        .expect("owner1 register epoch 1");
    assert_eq!(ack1.coverage.coverage_epoch, 1);

    // 2. While owner1 is live, an intruder with previous_epoch=0 MUST still get SessionBusy.
    {
        let mut intruder = IpcControlClient::connect(&td.sock_path, Duration::from_secs(2))
            .expect("connect intruder");
        let (_, lims_i) = intruder.hello().expect("hello intruder");
        let err = intruder
            .register_manifest(src_digest, 0, lims_i, &manifest)
            .expect_err("live owner must reject intruder");
        assert_eq!(err.0, IpcErrorCode::SessionBusy);
    }

    // 3. owner1 explicit Close leaves epoch 1 Invalid (SourceChanged).
    owner1.close(1).expect("owner1 explicit Close");
    drop(owner1);
    let snap1 = producer
        .control_snapshot()
        .expect("ctrl after owner1 close");
    assert_eq!(snap1.state, Some(ControlState::Invalid));
    assert_eq!(snap1.fatal_code, Invalidation::SourceChanged.code());
    assert_eq!(
        producer
            .active_epoch()
            .expect("epoch 1 active")
            .fatal_trigger(),
        Some("ipc_owner_explicit_close")
    );

    // 4. Fresh OS process (owner2) has no cross-process epoch memory and sends previous_epoch=0;
    //    must succeed with monotonic epoch 2, CatchingUp, latest_generation=0, fresh coverage dir.
    let mut owner2 =
        IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("connect owner2");
    let (_, lims2) = owner2.hello().expect("hello owner2");
    let ack2 = owner2
        .register_manifest(src_digest, 0, lims2, &manifest)
        .expect("fresh process owner2 with previous_epoch=0 must succeed after explicit Close");
    assert_eq!(ack2.coverage.coverage_epoch, 2);
    let snap2 = producer.control_snapshot().expect("ctrl epoch 2");
    assert_eq!(snap2.state, Some(ControlState::CatchingUp));
    assert_eq!(snap2.latest_generation, 0);
    let cov2_ctrl = producer
        .registry()
        .data_root()
        .join(format_source_dir_name(&src1.source_uuid))
        .join(format_coverage_dir_name(2))
        .join("control.shm");
    assert!(
        cov2_ctrl.is_file(),
        "expected new coverage-00000000000000000002/control.shm at {}",
        cov2_ctrl.display()
    );

    // 5. After owner2 closes, stale non-zero previous_epoch=1 MUST still be rejected with
    //    EpochMismatch (CoverageChanged), while matching previous_epoch=2 yields epoch 3.
    owner2.close(2).expect("owner2 explicit Close");
    drop(owner2);

    let mut owner3_stale = IpcControlClient::connect(&td.sock_path, Duration::from_secs(2))
        .expect("connect owner3 stale");
    let (_, lims3) = owner3_stale.hello().expect("hello owner3 stale");
    let err_stale = owner3_stale
        .register_manifest(src_digest, 1, lims3, &manifest)
        .expect_err("stale non-zero previous_epoch=1 must be rejected");
    assert_eq!(err_stale.0, IpcErrorCode::CoverageChanged);
    assert!(
        err_stale.1.contains("expected 2, got 1"),
        "expected detail mentioning 'expected 2, got 1', got: {}",
        err_stale.1
    );

    let mut owner4 =
        IpcControlClient::connect(&td.sock_path, Duration::from_secs(2)).expect("connect owner4");
    let (_, lims4) = owner4.hello().expect("hello owner4");
    let ack3 = owner4
        .register_manifest(src_digest, 2, lims4, &manifest)
        .expect("owner4 with matching previous_epoch=2 must advance to epoch 3");
    assert_eq!(ack3.coverage.coverage_epoch, 3);
    let snap3 = producer.control_snapshot().expect("ctrl epoch 3");
    assert_eq!(snap3.state, Some(ControlState::CatchingUp));
    assert_eq!(snap3.latest_generation, 0);
}

// ===========================================================================
// C9: Producer-side per-generation timing diagnostics
// ===========================================================================

fn read_generation_bytes(producer: &PublicationProducer, epoch: u64, generation: u64) -> Vec<u8> {
    let dir = producer
        .registry()
        .data_root()
        .join(format_source_dir_name(
            &producer.registry().source().source_uuid,
        ))
        .join(format_coverage_dir_name(epoch));
    fs::read(dir.join(format_generation_file_name(generation))).expect("read generation file bytes")
}

/// Runs a deterministic bootstrap (gen 1 at slot 100) plus `descendant_count` descendants
/// (slots 101..=100+descendant_count) using a caller-supplied anchor timestamp `t0`, returning
/// `(generation, raw_file_bytes)` captured immediately after each generation publishes (before
/// unpinned intermediate generations are reclaimed by subsequent publishes).
fn run_deterministic_bootstrap_and_descendants(
    producer: &PublicationProducer,
    t0: u64,
    descendant_count: u64,
) -> Vec<(u64, Vec<u8>)> {
    let limits = Limits::hard_limits();
    producer.observe_callback(97);
    let manifest = standard_manifest();
    let ack = register_epoch(producer, manifest.clone(), 0, limits);
    assert_eq!(ack.coverage.activation_slot_exclusive, 97);

    complete_bank_events(
        producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    complete_bank_events(
        producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            42,
            true,
            9,
            &[0x00, 0x01, 0xfe],
            11,
            None,
        )],
        0,
        0,
        true,
        t0 + 10_000,
    );
    complete_bank_events(
        producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 20_000,
    );

    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        98,
        98,
        98,
        0,
        &manifest[0..1],
        &[Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd]))],
    );
    let b1 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        1,
        99,
        99,
        98,
        1,
        &manifest[1..2],
        &[None],
    );
    let b2 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        2,
        99,
        99,
        98,
        2,
        &manifest[2..3],
        &[Some((SYSVAR_OWNER, 1, false, 0, clock_data(99)))],
    );
    let owned_batches = vec![
        OwnedBaselineBatch {
            record: b0.record,
            raw_request: b0.raw_request.clone(),
            raw_response: b0.raw_response.clone(),
        },
        OwnedBaselineBatch {
            record: b1.record,
            raw_request: b1.raw_request.clone(),
            raw_response: b1.raw_response.clone(),
        },
        OwnedBaselineBatch {
            record: b2.record,
            raw_request: b2.raw_request.clone(),
            raw_response: b2.raw_response.clone(),
        },
    ];
    let baseline_digest = compute_baselines_digest(&owned_batches).expect("baseline digest");
    producer.submit_baseline(b0).expect("submit b0");
    producer.submit_baseline(b1).expect("submit b1");
    producer.submit_baseline(b2).expect("submit b2");
    let ready = producer
        .finish_baseline_checked(ack.coverage.ack_digest, 3, baseline_digest)
        .expect("finish baseline");
    assert_eq!(ready.first_generation, 1);

    let mut published_files = Vec::with_capacity((1 + descendant_count) as usize);
    published_files.push((1, read_generation_bytes(producer, 1, 1)));

    for step in 1..=descendant_count {
        let slot = 100 + step;
        let parent_slot = slot - 1;
        let payload = vec![step as u8; 16 + (step as usize) * 8];
        complete_bank_events(
            producer,
            slot,
            slot,
            parent_slot,
            [slot as u8; 32],
            [parent_slot as u8; 32],
            &[(
                [0x01; 32],
                [0x02; 32],
                100 + step,
                false,
                9,
                &payload,
                100 + step,
                None,
            )],
            0,
            0,
            false,
            t0 + 20_000 + step * 10_000,
        );
        let gen_num = 1 + step;
        published_files.push((gen_num, read_generation_bytes(producer, 1, gen_num)));
    }
    producer.flush().expect("flush descendants");
    published_files
}

#[cfg(feature = "lsb-test-hooks")]
#[test]
fn c9_diagnostic_timing_enabled_records_monotonic_bootstrap_and_descendants() {
    let td = TestDir::new("c9-timing-on");
    let timing = ProducerTimingConfig {
        diagnostic_timing: true,
        ..ProducerTimingConfig::default()
    };
    let producer = start_producer(
        &td,
        111,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        timing,
        false,
    );

    let (sink_tx, sink_rx) = crossbeam_channel::bounded::<PublicationTimingRecord>(16);
    producer
        .set_timing_sink_for_test(Some(sink_tx))
        .expect("attach test timing sink");

    let descendant_count = 3u64;
    let t0 = now_ns();
    let published_files =
        run_deterministic_bootstrap_and_descendants(&producer, t0, descendant_count);

    let snap = producer.control_snapshot().expect("ctrl snapshot");
    assert_eq!(snap.state, Some(ControlState::Ready));
    assert_eq!(snap.latest_generation, 1 + descendant_count);

    let mut records = Vec::new();
    while let Ok(rec) = sink_rx.try_recv() {
        records.push(rec);
    }
    assert_eq!(
        records.len(),
        (1 + descendant_count) as usize,
        "expected N+1 timing records for 1 bootstrap + {descendant_count} descendants"
    );

    let expected_source_uuid = producer.registry().source().source_uuid;
    for (idx, (rec, (file_gen, raw_bytes))) in
        records.iter().zip(published_files.iter()).enumerate()
    {
        let expected_gen = (idx as u64) + 1;
        assert_eq!(*file_gen, expected_gen);
        let expected_slot = 100 + (idx as u64);
        let expected_kind = if idx == 0 {
            CompletionKind::BootstrapRoot
        } else {
            CompletionKind::Descendant
        };
        let page = PublicationCodec::decode(raw_bytes).expect("decode published generation page");

        assert_eq!(rec.source_uuid, expected_source_uuid);
        assert_eq!(rec.coverage_epoch, 1);
        assert_eq!(rec.generation, expected_gen);
        assert_eq!(rec.publication_id, page.identity().publication_id);
        assert_eq!(rec.slot, expected_slot);
        assert_eq!(rec.bank_id, expected_slot);
        assert_eq!(rec.completion_kind, expected_kind);
        assert_eq!(rec.file_len, page.header().file_len);
        assert!(rec.scratch_est_bytes > 0);

        if idx == 0 {
            // Anchor bank 100 only changed Clock (40 bytes).
            assert_eq!(rec.changed_keys, 1);
            assert_eq!(rec.changed_data_bytes, 40);
        } else {
            // Descendant bank changed Clock (40 bytes) + key [0x01; 32] (16 + idx*8 bytes).
            assert_eq!(rec.changed_keys, 2);
            assert_eq!(rec.changed_data_bytes, 40 + 16 + (idx as u64) * 8);
        }

        let t_begin = rec.t_begin.expect("t_begin measured");
        let t_wire = rec.t_wire.expect("t_wire measured");
        let t_completion_verified = rec
            .t_completion_verified
            .expect("t_completion_verified measured");
        let t_encoded = rec.t_encoded.expect("t_encoded measured");
        let t_file_done = rec.t_file_done.expect("t_file_done measured");
        let t_acl_done = rec.t_acl_done.expect("t_acl_done measured");
        let t_release_before = rec.t_release_before.expect("t_release_before measured");
        let t_release_after = rec.t_release_after.expect("t_release_after measured");

        assert_eq!(t_wire, page.publication().published_mono_ns);
        assert!(
            t_begin <= t_completion_verified
                && t_completion_verified <= t_encoded
                && t_encoded <= t_file_done
                && t_file_done <= t_acl_done
                && t_acl_done <= t_release_before
                && t_release_before <= t_release_after,
            "non-monotonic timing record at gen {expected_gen}: {rec}"
        );
        assert!(
            t_begin <= t_wire && t_wire <= t_encoded,
            "t_wire ({t_wire}) outside [t_begin={t_begin}, t_encoded={t_encoded}] at gen {expected_gen}"
        );

        let formatted = rec.to_string();
        assert!(!formatted.contains("unmeasured"), "{formatted}");
        assert!(formatted.contains(&format!("generation={expected_gen} ")));
        assert!(formatted.contains(&format!("slot={expected_slot} ")));
    }
}

#[cfg(feature = "lsb-test-hooks")]
#[test]
fn c9_diagnostic_timing_disabled_emits_no_records() {
    let td = TestDir::new("c9-timing-off");
    let producer = start_producer(
        &td,
        112,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );

    let (sink_tx, sink_rx) = crossbeam_channel::bounded::<PublicationTimingRecord>(16);
    producer
        .set_timing_sink_for_test(Some(sink_tx))
        .expect("attach test timing sink");

    let t0 = now_ns();
    let _published = run_deterministic_bootstrap_and_descendants(&producer, t0, 2);

    let snap = producer.control_snapshot().expect("ctrl snapshot");
    assert_eq!(snap.state, Some(ControlState::Ready));
    assert_eq!(snap.latest_generation, 3);
    assert!(
        sink_rx.try_recv().is_err(),
        "disabled diagnostic_timing must produce zero timing records"
    );
}

#[test]
fn c9_diagnostic_timing_preserves_published_output_equivalence() {
    // Note on byte-identity: the producer samples real `CLOCK_MONOTONIC` for `seal_mono_ns`
    // (inside BankManager) and `published_mono_ns` (inside finish_baseline_in_worker /
    // try_publish_descendants), and those two fields feed `normalization_path_digest` /
    // `baseline_root_digest` (on BootstrapRoot), `completion_digest`, `publication_id`,
    // descendant `parent_publication_id`, `body_sha256`, and `header_sha256`. Because the harness
    // uses the real monotonic clock (which cannot and must not be mocked or moved), two separate
    // runs cannot be whole-file byte-identical. We therefore feed identical deterministic inputs
    // and assert that:
    //  1. Every non-clock header and publication/source/coverage/bank/completion/limits/manifest/
    //     accounts/key_counts/baselines/clock field is strictly equal across all generations;
    //  2. Raw file lengths and every non-clock-dependent raw byte slice of the published files are
    //     byte-identical.
    let td_off = TestDir::new("c9-eq-off");
    let td_on = TestDir::new("c9-eq-on");
    let prod_off = start_producer(
        &td_off,
        113,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let prod_on = start_producer(
        &td_on,
        113,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig {
            diagnostic_timing: true,
            ..ProducerTimingConfig::default()
        },
        false,
    );

    let t0 = now_ns();
    let files_off = run_deterministic_bootstrap_and_descendants(&prod_off, t0, 2);
    let files_on = run_deterministic_bootstrap_and_descendants(&prod_on, t0, 2);
    assert_eq!(files_off.len(), files_on.len());

    for ((gen_off, raw_off), (gen_on, raw_on)) in files_off.iter().zip(files_on.iter()) {
        assert_eq!(gen_off, gen_on);
        let gen = *gen_off;
        assert_eq!(
            raw_off.len(),
            raw_on.len(),
            "gen {gen} file length mismatch"
        );

        let page_off = PublicationCodec::decode(raw_off).expect("decode off page");
        let page_on = PublicationCodec::decode(raw_on).expect("decode on page");

        // Header equality (all fields except hashes derived from live monotonic timestamps).
        let mut h_off = *page_off.header();
        let mut h_on = *page_on.header();
        h_off.body_sha256 = [0u8; 32];
        h_on.body_sha256 = [0u8; 32];
        h_off.header_sha256 = [0u8; 32];
        h_on.header_sha256 = [0u8; 32];
        assert_eq!(h_off, h_on, "gen {gen} header layout/fields differ");

        // Publication record equality (all fields except live published_mono_ns & derived digests).
        let mut p_off = *page_off.publication();
        let mut p_on = *page_on.publication();
        p_off.published_mono_ns = 0;
        p_on.published_mono_ns = 0;
        p_off.completion_digest = [0u8; 32];
        p_on.completion_digest = [0u8; 32];
        p_off.publication_id = [0u8; 32];
        p_on.publication_id = [0u8; 32];
        assert_eq!(p_off, p_on, "gen {gen} publication record fields differ");

        assert_eq!(page_off.source(), page_on.source());
        assert_eq!(page_off.coverage(), page_on.coverage());
        assert_eq!(page_off.bank(), page_on.bank());
        assert_eq!(page_off.limits(), page_on.limits());
        assert_eq!(page_off.manifest(), page_on.manifest());
        assert_eq!(page_off.accounts(), page_on.accounts());
        assert_eq!(page_off.key_counts(), page_on.key_counts());
        assert_eq!(page_off.baselines(), page_on.baselines());
        assert_eq!(page_off.clock(), page_on.clock());

        // Completion record equality (all fields except live seal_mono_ns and digests derived
        // directly from live timestamps: normalization_path_digest/baseline_root_digest on
        // BootstrapRoot, and parent_publication_id on Descendant).
        let mut c_off = *page_off.completion();
        let mut c_on = *page_on.completion();
        c_off.seal_mono_ns = 0;
        c_on.seal_mono_ns = 0;
        if gen > 1 {
            c_off.parent_publication_id = [0u8; 32];
            c_on.parent_publication_id = [0u8; 32];
        } else {
            c_off.normalization_path_digest = [0u8; 32];
            c_on.normalization_path_digest = [0u8; 32];
            c_off.baseline_root_digest = [0u8; 32];
            c_on.baseline_root_digest = [0u8; 32];
        }
        assert_eq!(c_off, c_on, "gen {gen} completion record fields differ");

        // Non-clock raw file regions are byte-identical:
        // [source_offset..completion_offset] covers Source256 + Coverage256 + Bank256.
        let src_off = page_off.header().source_offset as usize;
        let comp_off = page_off.header().completion_offset as usize;
        assert_eq!(
            &raw_off[src_off..comp_off],
            &raw_on[src_off..comp_off],
            "gen {gen} source/coverage/bank bytes differ"
        );
        // [limits_offset..tail] covers Limits + Manifest + Accounts + KeyCounts + Baselines + Blobs
        // (stopping before normalization_path_offset on BootstrapRoot because PathProof embeds
        // live seal_mono_ns; reaching EOF on Descendant).
        let lim_off = page_off.header().limits_offset as usize;
        let end_off = if page_off.header().normalization_path_len > 0 {
            page_off.header().normalization_path_offset as usize
        } else {
            raw_off.len()
        };
        assert_eq!(
            &raw_off[lim_off..end_off],
            &raw_on[lim_off..end_off],
            "gen {gen} limits/tables/payload bytes differ"
        );
    }
}

#[test]
fn c9_diagnostic_timing_format_emits_unmeasured_on_clock_failure() {
    let rec = PublicationTimingRecord {
        source_uuid: [0xab; 16],
        coverage_epoch: 2,
        generation: 7,
        publication_id: [0xcd; 32],
        slot: 500,
        bank_id: 500,
        completion_kind: CompletionKind::Descendant,
        file_len: 4096,
        changed_keys: 2,
        changed_data_bytes: 128,
        scratch_est_bytes: 16384,
        t_begin: Some(1000),
        t_wire: Some(1010),
        t_completion_verified: None,
        t_encoded: Some(1050),
        t_file_done: None,
        t_acl_done: Some(1100),
        t_release_before: None,
        t_release_after: Some(1120),
    };
    let line = rec.to_string();
    assert_eq!(
        line,
        "source_uuid=abababababababababababababababab \
         coverage_epoch=2 generation=7 \
         publication_id=cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd \
         slot=500 bank_id=500 completion_kind=descendant file_len=4096 \
         changed_keys=2 changed_data_bytes=128 scratch_est_bytes=16384 \
         t_begin=1000 t_wire=1010 t_completion_verified=unmeasured t_encoded=1050 \
         t_file_done=unmeasured t_acl_done=1100 t_release_before=unmeasured t_release_after=1120"
    );
}

#[test]
fn large_manifest_c9_timing_and_equivalence() {
    use solana_shm_accounts::publication::codec::{
        CompletionFacts, PublicationInputs, VerifiedCompletion, VerifiedPublication,
    };
    use solana_shm_accounts::publication::layout::COVERAGE_FLAG_FULL_MANIFEST_PRE_DROP;
    use solana_shm_accounts::publication::writer::PublicationWriter;

    const NUM_KEYS: usize = 3200;
    const NUM_BATCHES: usize = 320;
    const BATCH_SIZE: usize = NUM_KEYS / NUM_BATCHES;
    const NUM_DESCENDANTS: u64 = 20;
    const CHANGED_KEYS_PER_DESC: usize = 8;

    #[cfg(feature = "lsb-test-hooks")]
    fn nearest_rank_ms(samples_ns: &[u64], pct: f64) -> f64 {
        let mut sorted = samples_ns.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        assert!(n > 0);
        let idx = ((pct * (n as f64)).ceil() as usize)
            .saturating_sub(1)
            .min(n - 1);
        (sorted[idx] as f64) / 1_000_000.0
    }

    // Build deterministic 3200-key manifest (3199 synthetic keys + CLOCK_SYSVAR_KEY), sorted.
    let mut manifest = Vec::with_capacity(NUM_KEYS);
    manifest.push(ManifestEntry {
        key: CLOCK_SYSVAR_KEY,
        roles: 1 << 13,
        max_data_len: 40,
        presence_policy: PresencePolicy::MustPresent,
        source_class: SourceClass::ProgramAndRuntime,
    });
    for i in 1..NUM_KEYS {
        let mut key = [0u8; 32];
        key[0] = 0x20;
        key[1..5].copy_from_slice(&(i as u32).to_be_bytes());
        key[31] = (i & 0xff) as u8;
        let allow_absent = i % 10 == 0;
        manifest.push(ManifestEntry {
            key,
            roles: 1,
            max_data_len: 8192,
            presence_policy: if allow_absent {
                PresencePolicy::AllowProvenAbsent
            } else {
                PresencePolicy::MustPresent
            },
            source_class: SourceClass::AmmState,
        });
    }
    sorted_manifest(&mut manifest);
    let clock_idx = manifest
        .iter()
        .position(|m| m.key == CLOCK_SYSVAR_KEY)
        .expect("clock key in manifest");

    // Pick 8 deterministic non-clock present keys to mutate on each descendant.
    let mut mutable_indices = Vec::with_capacity(CHANGED_KEYS_PER_DESC);
    for (idx, entry) in manifest.iter().enumerate() {
        if idx != clock_idx && entry.presence_policy == PresencePolicy::MustPresent {
            mutable_indices.push(idx);
            if mutable_indices.len() == CHANGED_KEYS_PER_DESC {
                break;
            }
        }
    }
    assert_eq!(mutable_indices.len(), CHANGED_KEYS_PER_DESC);

    let td = TestDir::new("large-manifest-c9");
    let timing = ProducerTimingConfig {
        diagnostic_timing: true,
        ..ProducerTimingConfig::default()
    };
    let producer = start_producer(
        &td,
        120,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        timing,
        false,
    );
    #[cfg(feature = "lsb-test-hooks")]
    let sink_rx = {
        let (sink_tx, sink_rx) = crossbeam_channel::bounded::<PublicationTimingRecord>(64);
        producer
            .set_timing_sink_for_test(Some(sink_tx))
            .expect("attach timing sink");
        sink_rx
    };

    producer.observe_callback(97);
    let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());

    // Complete rooted baseline anchor bank 98 and bootstrap anchor bank 99.
    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        now_ns(),
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[],
        0,
        0,
        true,
        now_ns(),
    );

    // Submit 320 baseline batches (10 keys each) at context_slot 98.
    let mut owned_batches = Vec::with_capacity(NUM_BATCHES);
    for b_idx in 0..NUM_BATCHES {
        let start = b_idx * BATCH_SIZE;
        let end = start + BATCH_SIZE;
        let slice = &manifest[start..end];
        let mut vals = Vec::with_capacity(BATCH_SIZE);
        for (offset, entry) in slice.iter().enumerate() {
            let global_idx = start + offset;
            if entry.key == CLOCK_SYSVAR_KEY {
                vals.push(Some((SYSVAR_OWNER, 1, false, 0, clock_data(98))));
            } else if entry.presence_policy == PresencePolicy::AllowProvenAbsent {
                vals.push(None);
            } else {
                let len = 256 + (global_idx % 16) * 256;
                let mut data = vec![((global_idx.wrapping_mul(31)) & 0xff) as u8; len];
                data[0..4].copy_from_slice(&(global_idx as u32).to_le_bytes());
                vals.push(Some(([0x02; 32], 1000 + global_idx as u64, false, 9, data)));
            }
        }
        let batch = make_rpc_baseline_batch(
            ack.coverage.ack_digest,
            b_idx as u64,
            98,
            98,
            98,
            start as u32,
            slice,
            &vals,
        );
        owned_batches.push(OwnedBaselineBatch {
            record: batch.record,
            raw_request: batch.raw_request.clone(),
            raw_response: batch.raw_response.clone(),
        });
        producer
            .submit_baseline(batch)
            .expect("submit baseline batch");
    }

    let baseline_digest = compute_baselines_digest(&owned_batches).expect("baseline digest");
    let ready = producer
        .finish_baseline_checked(ack.coverage.ack_digest, NUM_BATCHES as u32, baseline_digest)
        .expect("finish baseline");
    assert_eq!(ready.first_generation, 1);

    let boot_raw = read_generation_bytes(&producer, 1, 1);
    let boot_page = PublicationCodec::decode(&boot_raw).expect("decode bootstrap gen 1");
    assert_eq!(boot_page.manifest().len(), NUM_KEYS);
    assert_eq!(boot_page.baselines().len(), NUM_BATCHES);
    assert_eq!(boot_page.clock().slot, 99);

    // Publish 20 descendants with 8 changed business keys + Clock each; vary data lengths so
    // baseline offsets relocate every generation.
    for step in 1..=NUM_DESCENDANTS {
        let slot = 99 + step;
        let parent_slot = slot - 1;
        let payloads: Vec<Vec<u8>> = mutable_indices
            .iter()
            .enumerate()
            .map(|(j, &kidx)| {
                let len = 128 + (((step as usize) + j) % 12) * 192;
                let mut v = vec![((step as usize + j * 17) & 0xff) as u8; len];
                v[0..4].copy_from_slice(&(kidx as u32).to_le_bytes());
                v[4..12].copy_from_slice(&step.to_le_bytes());
                v
            })
            .collect();
        let extras: Vec<ExtraAccountSpec<'_>> = mutable_indices
            .iter()
            .enumerate()
            .map(|(j, &kidx)| {
                (
                    manifest[kidx].key,
                    [0x02; 32],
                    5000 + step * 10 + j as u64,
                    false,
                    9,
                    payloads[j].as_slice(),
                    slot * 100 + j as u64,
                    None,
                )
            })
            .collect();
        complete_bank_events(
            &producer,
            slot,
            slot,
            parent_slot,
            [(slot & 0xff) as u8; 32],
            [(parent_slot & 0xff) as u8; 32],
            &extras,
            0,
            0,
            false,
            now_ns(),
        );
    }
    producer.flush().expect("flush all descendants");

    let snap = producer.control_snapshot().expect("ctrl snapshot");
    assert_eq!(snap.state, Some(ControlState::Ready));
    assert_eq!(snap.latest_generation, 1 + NUM_DESCENDANTS);

    // Verify last descendant page decodes cleanly, has expected mutations, and re-encodes
    // byte-identically via the independent reference `VerifiedPublication::verify`.
    let last_gen = 1 + NUM_DESCENDANTS;
    let prev_raw = read_generation_bytes(&producer, 1, last_gen - 1);
    let prev_page = PublicationCodec::decode(&prev_raw).expect("decode previous descendant");
    let prev_parent_binding = prev_page
        .parent_binding()
        .expect("extract parent binding from previous published page");
    let last_raw = read_generation_bytes(&producer, 1, last_gen);
    let last_page = PublicationCodec::decode(&last_raw).expect("decode last descendant");
    assert_eq!(last_page.identity().generation, last_gen);
    assert_eq!(last_page.manifest().len(), NUM_KEYS);
    assert_eq!(last_page.baselines().len(), NUM_BATCHES);
    assert_eq!(last_page.clock().slot, 99 + NUM_DESCENDANTS);
    assert_eq!(
        last_page.completion().distinct_changed_keys,
        (CHANGED_KEYS_PER_DESC + 1) as u64
    );

    // Re-encode the last descendant through PublicationInputs and assert byte equality.
    let mut delta_accounts = Vec::with_capacity(CHANGED_KEYS_PER_DESC + 1);
    for (idx, kc) in last_page.key_counts().iter().enumerate() {
        if kc.admitted > 0 {
            let mut acc = last_page.accounts()[idx].clone();
            acc.record.data_offset = 0;
            delta_accounts.push(acc);
        }
    }
    let comp = last_page.completion();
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
        parent_publication_id: comp.parent_publication_id,
        account_events_digest: comp.account_events_digest,
        transactions_digest: comp.transactions_digest,
        entries_digest: comp.entries_digest,
        first_account_mono_ns: comp.first_account_mono_ns,
        last_account_mono_ns: comp.last_account_mono_ns,
        seal_mono_ns: comp.seal_mono_ns,
    };
    let vc = VerifiedCompletion::verify(
        &facts,
        last_page.bank(),
        last_page.manifest(),
        last_page.key_counts(),
        &delta_accounts,
        last_page.limits(),
    )
    .expect("re-verify last completion");
    let vp = VerifiedPublication::verify(PublicationInputs {
        generation: last_page.identity().generation,
        source: *last_page.source(),
        coverage_epoch: last_page.coverage().coverage_epoch,
        activation_slot_exclusive: last_page.coverage().activation_slot_exclusive,
        activation_seq: last_page.coverage().activation_seq,
        registration_request_id: last_page.coverage().registration_request_id,
        coverage_flags: COVERAGE_FLAG_FULL_MANIFEST_PRE_DROP,
        anchor_slot: last_page.coverage().anchor_slot,
        anchor_bank_id: last_page.coverage().anchor_bank_id,
        anchor_last_blockhash: last_page.coverage().anchor_last_blockhash,
        limits: *last_page.limits(),
        bank: *last_page.bank(),
        completion: vc,
        manifest: last_page.manifest().to_vec(),
        accounts: last_page.accounts().to_vec(),
        key_counts: last_page.key_counts().to_vec(),
        baselines: last_page.baselines().to_vec(),
        path_proof: None,
        parent: Some(prev_parent_binding),
        published_mono_ns: last_page.publication().published_mono_ns,
        publish_ingress_high_seq: last_page.publication().publish_ingress_high_seq,
        revocation_epoch: last_page.publication().revocation_epoch,
    })
    .expect("re-encode last descendant");
    let prep = PublicationWriter::verify_and_prepare(vp).expect("prepare last descendant");
    assert_eq!(
        prep.as_bytes(),
        last_raw.as_slice(),
        "last descendant must be byte-identical to reference PublicationInputs re-encode"
    );

    // Collect and validate all C9 timing records when test hooks are enabled (P2-04).
    #[cfg(feature = "lsb-test-hooks")]
    {
        let mut records = Vec::new();
        while let Ok(rec) = sink_rx.try_recv() {
            records.push(rec);
        }
        assert_eq!(records.len(), (1 + NUM_DESCENDANTS) as usize);

        let mut desc_total_ns = Vec::with_capacity(NUM_DESCENDANTS as usize);
        let mut desc_verify_ns = Vec::with_capacity(NUM_DESCENDANTS as usize);
        let mut desc_write_ns = Vec::with_capacity(NUM_DESCENDANTS as usize);
        let mut desc_acl_ns = Vec::with_capacity(NUM_DESCENDANTS as usize);
        let mut boot_total_ms = 0.0f64;

        for (idx, rec) in records.iter().enumerate() {
            let t_begin = rec.t_begin.expect("t_begin");
            let t_comp = rec.t_completion_verified.expect("t_completion_verified");
            let t_enc = rec.t_encoded.expect("t_encoded");
            let t_file = rec.t_file_done.expect("t_file_done");
            let t_acl = rec.t_acl_done.expect("t_acl_done");
            let t_rel_b = rec.t_release_before.expect("t_release_before");
            let t_rel_a = rec.t_release_after.expect("t_release_after");
            assert!(
                t_begin <= t_comp
                    && t_comp <= t_enc
                    && t_enc <= t_file
                    && t_file <= t_acl
                    && t_acl <= t_rel_b
                    && t_rel_b <= t_rel_a,
                "non-monotonic timing at gen {}: {rec}",
                rec.generation
            );
            if idx == 0 {
                assert_eq!(rec.completion_kind, CompletionKind::BootstrapRoot);
                boot_total_ms = (t_rel_a - t_begin) as f64 / 1_000_000.0;
            } else {
                assert_eq!(rec.completion_kind, CompletionKind::Descendant);
                desc_total_ns.push(t_rel_a - t_begin);
                desc_verify_ns.push(t_enc - t_comp);
                desc_write_ns.push(t_file - t_enc);
                desc_acl_ns.push(t_acl - t_file);
            }
        }

        let last_rec = records.last().expect("last timing record");
        eprintln!(
            "[C9-LARGE-MANIFEST-SUMMARY] keys={NUM_KEYS} batches={NUM_BATCHES} descendants={NUM_DESCENDANTS} \
             file_len={} scratch_est={} boot_total_ms={:.2} \
             desc_total_ms(p50={:.2},p95={:.2},max={:.2}) \
             desc_verify_ms(p50={:.2},p95={:.2},max={:.2}) \
             desc_write_ms(p50={:.2},p95={:.2},max={:.2}) \
             desc_acl_ms(p50={:.2},p95={:.2},max={:.2})",
            last_rec.file_len,
            last_rec.scratch_est_bytes,
            boot_total_ms,
            nearest_rank_ms(&desc_total_ns, 0.50),
            nearest_rank_ms(&desc_total_ns, 0.95),
            nearest_rank_ms(&desc_total_ns, 1.00),
            nearest_rank_ms(&desc_verify_ns, 0.50),
            nearest_rank_ms(&desc_verify_ns, 0.95),
            nearest_rank_ms(&desc_verify_ns, 1.00),
            nearest_rank_ms(&desc_write_ns, 0.50),
            nearest_rank_ms(&desc_write_ns, 0.95),
            nearest_rank_ms(&desc_write_ns, 1.00),
            nearest_rank_ms(&desc_acl_ns, 0.50),
            nearest_rank_ms(&desc_acl_ns, 0.95),
            nearest_rank_ms(&desc_acl_ns, 1.00),
        );
    }
}

#[test]
fn c2_c3_budget_ownership_refunds_only_after_last_owner_drops() {
    use yellowstone_grpc_geyser::publication::baseline::BudgetedAccountEncoding;

    // 1. Direct Arc<BudgetedAccountEncoding> ownership: refund must happen ONLY after the
    //    final Arc clone is dropped, never on an intermediate drop.
    let td_unit = TestDir::new("c3-arc-budget");
    let prod_unit = start_producer(
        &td_unit,
        121,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    prod_unit.observe_callback(97);
    let manifest = standard_manifest();
    let _ack = register_epoch(&prod_unit, manifest.clone(), 0, Limits::hard_limits());
    let epoch = prod_unit.active_epoch().expect("active epoch");
    let before_used = epoch.budgets.retained_delta_bytes.used();

    let epoch_key = solana_shm_accounts::publication::codec::EpochKey {
        schema_id: epoch.coverage.schema_id,
        source_digest: prod_unit.registry().source_digest(),
        coverage_epoch: epoch.coverage_epoch,
        manifest_digest: epoch.coverage.manifest_digest,
        limits_digest: epoch.coverage.limits_digest,
        activation_slot_exclusive: epoch.activation_slot_exclusive,
        activation_seq: epoch.activation_seq,
        registration_request_id: epoch.coverage.registration_request_id,
        anchor_slot: 100,
        anchor_bank_id: 100,
        anchor_last_blockhash: [0x64; 32],
    };
    let entry = manifest
        .iter()
        .find(|m| m.key == [0x01; 32])
        .expect("entry 0x01");
    let payload = vec![0x5a; 512];
    let rec = solana_shm_accounts::publication::identity::AccountRecord {
        key: entry.key,
        owner: [0x02; 32],
        lamports: 100,
        rent_epoch: 0,
        data_offset: 0,
        data_len: payload.len() as u64,
        last_write_slot: 99,
        last_write_bank_id: 99,
        write_version: 1,
        baseline_observed_slot: 0,
        baseline_observed_bank_id: 0,
        covered_observed_seq: 10,
        signature: [0u8; 64],
        data_sha256: raw_sha256(&payload),
        state: AccountState::Present,
        source_kind: AccountSourceKind::CommittedStore,
        executable: false,
        flags: solana_shm_accounts::publication::layout::ACCOUNT_FLAG_LAST_WRITE_PAIR
            | solana_shm_accounts::publication::layout::ACCOUNT_FLAG_WRITE_VERSION,
    };
    let owner1 =
        BudgetedAccountEncoding::from_borrowed_data(&epoch, epoch_key, entry, rec, &payload)
            .expect("create budgeted account encoding");
    let charged_used = epoch.budgets.retained_delta_bytes.used();
    assert!(
        charged_used >= before_used + 512,
        "retained_delta_bytes must be charged upon creation"
    );
    let owner2 = Arc::clone(&owner1);
    drop(owner1);
    assert_eq!(
        epoch.budgets.retained_delta_bytes.used(),
        charged_used,
        "dropping non-last Arc owner must NOT refund retained_delta_bytes"
    );
    drop(owner2);
    assert_eq!(
        epoch.budgets.retained_delta_bytes.used(),
        before_used,
        "dropping last Arc owner must refund exact retained_delta_bytes"
    );

    // 2. End-to-end producer lifecycle: unchanged accounts stay charged, replaced large account
    //    refunds after descendant swap, and replacing the epoch refunds all old epoch pools to 0.
    let td = TestDir::new("c2-c3-lifecycle");
    let mut m = vec![
        ManifestEntry {
            key: [0x01; 32],
            roles: 1,
            max_data_len: 512 * 1024,
            presence_policy: PresencePolicy::MustPresent,
            source_class: SourceClass::AmmState,
        },
        ManifestEntry {
            key: [0x02; 32],
            roles: 1,
            max_data_len: 512 * 1024,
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
    sorted_manifest(&mut m);
    let producer = start_producer(
        &td,
        122,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    producer.observe_callback(97);
    let ack1 = register_epoch(&producer, m.clone(), 0, Limits::hard_limits());
    let ep1 = producer.active_epoch().expect("epoch 1");

    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        now_ns(),
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[],
        0,
        0,
        true,
        now_ns(),
    );
    let big_a = vec![0xaa; 256 * 1024];
    let big_b = vec![0xbb; 128 * 1024];
    let b0 = make_rpc_baseline_batch(
        ack1.coverage.ack_digest,
        0,
        98,
        98,
        98,
        0,
        &m,
        &[
            Some(([0x09; 32], 100, false, 0, big_a)),
            Some(([0x09; 32], 100, false, 0, big_b)),
            Some((SYSVAR_OWNER, 1, false, 0, clock_data(98))),
        ],
    );
    let bl_digest = compute_baselines_digest(&[OwnedBaselineBatch {
        record: b0.record,
        raw_request: b0.raw_request.clone(),
        raw_response: b0.raw_response.clone(),
    }])
    .expect("bl digest");
    producer.submit_baseline(b0).expect("submit baseline");
    producer
        .finish_baseline_checked(ack1.coverage.ack_digest, 1, bl_digest)
        .expect("finish bootstrap");

    let retained_after_boot = ep1.budgets.retained_delta_bytes.used();
    assert!(retained_after_boot >= (256 + 128) * 1024);
    assert!(ep1.budgets.baseline_raw_bytes.used() > 0);
    assert!(ep1.budgets.metadata_index_bytes.used() > 0);
    assert_eq!(ep1.budgets.publisher_scratch_bytes.used(), 0);

    // Descendant shrinks key 0x01 from 256 KiB -> 16 B while key 0x02 (128 KiB) stays unchanged.
    complete_bank_events(
        &producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[([0x01; 32], [0x09; 32], 101, false, 0, &[0x11; 16], 50, None)],
        0,
        0,
        false,
        now_ns(),
    );
    let retained_after_shrink = ep1.budgets.retained_delta_bytes.used();
    assert!(
        retained_after_shrink + 200 * 1024 <= retained_after_boot,
        "shrinking replaced 256 KiB account must refund old owner after swap: boot={retained_after_boot} shrink={retained_after_shrink}"
    );
    assert!(
        retained_after_shrink >= 128 * 1024,
        "unchanged 128 KiB Arc owner must remain charged: {retained_after_shrink}"
    );
    assert_eq!(ep1.budgets.publisher_scratch_bytes.used(), 0);

    // Revoke epoch 1 and install epoch 2 so old WorkerEpochState (including FrozenEpochBaselines
    // and PublishedHeadState) drops completely; every pool on epoch 1 must return to 0.
    ep1.invalidate_with_cause(Invalidation::SourceChanged, "test_epoch_rollover");
    let _ack2 = register_epoch(&producer, m, 1, Limits::hard_limits());
    producer.flush().expect("flush epoch 2 install");
    assert_eq!(ep1.budgets.baseline_raw_bytes.used(), 0);
    assert_eq!(ep1.budgets.retained_delta_bytes.used(), 0);
    assert_eq!(ep1.budgets.publisher_scratch_bytes.used(), 0);
    assert_eq!(ep1.budgets.metadata_index_bytes.used(), 0);
}

#[test]
fn d1_bank_failure_context_captured_on_completion_and_fence_deadlines() {
    use yellowstone_grpc_geyser::publication::revocation_log::format_revoked_warn_line;
    use yellowstone_grpc_geyser::publication::ParentCompletionState;

    // Case 1: Bank 101 has CreatedBank, 4 sysvars, BlockMeta, own Processed, drained gate, and
    // completed parent (100, 100), missing ONLY ReconstructionReceipt.
    {
        let td = TestDir::new("d1-missing-receipt");
        let producer = start_producer(
            &td,
            101,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("active epoch");

        let t0 = now_ns() + 50_000;
        producer
            .on_created_bank(101, 1010, Some(100), t0)
            .expect("cb 1010");
        feed_four_sysvars(&producer, 101, 1010, t0 + 10);
        producer
            .close_accounts(BankMeta {
                slot: 101,
                bank_id: 1010,
                parent_slot: 100,
                last_blockhash: [0x11; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 20,
            })
            .expect("close 1010");
        producer
            .on_processed(101, 1010, Some(100), t0 + 30)
            .expect("proc 1010");
        producer.flush().expect("flush pending 1010");

        // Trigger the exact 15s deadline via virtual time.
        producer
            .tick_deadlines_at(t0 + 15_000_000_000)
            .expect("tick 15s");

        // A second invalidation must NOT overwrite the first-cause BankFailureContext.
        ep.invalidate_with_cause(Invalidation::LateData, "second_cause_must_not_win");

        assert!(ep.is_revoked());
        assert_eq!(ep.fatal_reason(), Some(Invalidation::CompletionTimeout));
        assert_eq!(
            ep.fatal_trigger(),
            Some("bank_completion_deadline_exceeded")
        );

        let ctx = ep
            .fatal_bank_context()
            .expect("bank failure context must be recorded on deadline revocation");
        assert_eq!(ctx.slot, 101);
        assert_eq!(ctx.bank_id, 1010);
        assert_eq!(ctx.parent_slot, Some(100));
        assert_eq!(ctx.parent_last_blockhash, Some([100u8; 32]));
        assert_eq!(ctx.pending_age_ms, 15_000);
        assert!(ctx.created_seen);
        assert!(ctx.processed_seen);
        assert!(ctx.blockmeta_seen);
        assert!(!ctx.receipt_seen);
        assert!(ctx.gate_present);
        assert!(ctx.gate_closed);
        assert!(ctx.gate_drained);
        assert_eq!(ctx.active_guards, 0);
        assert!(ctx.counts_ok);
        assert_eq!(ctx.parent_completed, ParentCompletionState::Completed);
        assert_eq!(ctx.head, Some((100, 100)));
        assert_eq!(ctx.pending_count, 1);

        let warn_line = format_revoked_warn_line(
            &producer.registry().source().source_uuid,
            ack.coverage.coverage_epoch,
            ep.control_snapshot().revocation_epoch,
            Invalidation::CompletionTimeout,
            "bank_completion_deadline_exceeded",
            Some(&ctx),
        );
        assert!(warn_line.contains("slot=101 bank_id=1010 parent_slot=100"));
        assert!(warn_line.contains("pending_age_ms=15000"));
        assert!(warn_line.contains("unmet=[receipt]"));
        assert!(warn_line.contains("head=(100,100)"));
        assert!(warn_line.contains("pending_count=1"));
    }

    // Case 2: Sparse pending bank (CreatedBank only, no BlockMeta) must report
    // `parent_completed=NotEvaluated` (not `Missing`) and `parent_last_blockhash=None`.
    {
        let td = TestDir::new("d1-sparse-pending");
        let producer = start_producer(
            &td,
            102,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("active epoch");

        let t0 = now_ns() + 60_000;
        producer
            .on_created_bank(102, 1020, Some(101), t0)
            .expect("cb 1020");
        producer.flush().expect("flush sparse 1020");
        producer
            .tick_deadlines_at(t0 + 15_005_000_000)
            .expect("tick 15.005s");

        let ctx = ep.fatal_bank_context().expect("sparse failure context");
        assert_eq!(ctx.slot, 102);
        assert_eq!(ctx.bank_id, 1020);
        assert_eq!(ctx.parent_slot, Some(101));
        assert_eq!(ctx.parent_last_blockhash, None);
        assert_eq!(ctx.pending_age_ms, 15_005);
        assert!(ctx.created_seen);
        assert!(!ctx.processed_seen);
        assert!(!ctx.blockmeta_seen);
        assert!(!ctx.receipt_seen);
        assert!(!ctx.gate_drained);
        assert!(!ctx.counts_ok);
        assert_eq!(ctx.parent_completed, ParentCompletionState::NotEvaluated);
        assert_eq!(ctx.head, Some((100, 100)));
        assert_eq!(ctx.pending_count, 1);
    }

    // Case 3: Active account guard exceeds the 1s fence-drain deadline.
    {
        let td = TestDir::new("d1-fence-drain-active");
        let producer = start_producer(
            &td,
            103,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("active epoch");

        let t0 = now_ns() + 70_000;
        producer
            .on_created_bank(101, 1011, Some(100), t0)
            .expect("cb 1011");
        feed_four_sysvars(&producer, 101, 1011, t0 + 10);
        let held_guard = producer
            .admit_account(BorrowedAccount {
                slot: 101,
                bank_id: 1011,
                key: [0x01; 32],
                owner: [0x02; 32],
                lamports: 100,
                executable: false,
                rent_epoch: 0,
                data: &[1, 2, 3],
                write_version: 20,
                signature: None,
                callback_mono_ns: t0 + 20,
            })
            .expect("admit held guard");
        producer
            .close_accounts(BankMeta {
                slot: 101,
                bank_id: 1011,
                parent_slot: 100,
                last_blockhash: [0x12; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 30,
            })
            .expect("close 1011");
        producer.flush().expect("flush fenced 1011");

        // Advance past the 1s fence-drain deadline while `held_guard` is still active.
        producer
            .tick_deadlines_at(t0 + 1_500_000_000)
            .expect("tick 1.5s");

        assert_eq!(ep.fatal_reason(), Some(Invalidation::CompletionTimeout));
        assert_eq!(
            ep.fatal_trigger(),
            Some("bank_fence_drain_active_deadline_exceeded")
        );
        let ctx = ep.fatal_bank_context().expect("fence failure context");
        assert_eq!(ctx.slot, 101);
        assert_eq!(ctx.bank_id, 1011);
        assert!(ctx.gate_present);
        assert!(ctx.gate_closed);
        assert!(!ctx.gate_drained);
        assert_eq!(ctx.active_guards, 1);
        assert_eq!(ctx.head, Some((100, 100)));
        assert_eq!(ctx.pending_count, 1);

        // Commit or drop guard cleanly after revocation (epoch already revoked).
        drop(held_guard);
    }
}

#[test]
fn rooted_pending_loser_retires_descendants_before_deadline() {
    let td = TestDir::new("e1-rooted-pending-closure");
    let producer = start_producer(
        &td,
        104,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    // 1. Bootstrap and publish H=(100, 100) as generation 1.
    let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
    let epoch = ack.coverage.coverage_epoch;
    let gen1 = read_generation_page(&producer, epoch, 1);
    assert_eq!(gen1.bank().slot, 100);
    assert_eq!(gen1.bank().bank_id, 100);

    let t0 = now_ns() + 50_000;
    let hash_l = [0x11; 32];
    let hash_d = [0x33; 32];
    let hash_w = [0x22; 32];
    let hash_c = [0x44; 32];
    let hash_105 = [0x55; 32];

    // 2. L=(101, 1010) on parent H: CreatedBank, 4 sysvars, BlockMeta(hash L), own Processed,
    //    distinct loser account write, intentionally WITHOUT ReconstructionReceipt.
    let _unsent_l_receipt = feed_bank_events_without_receipt(
        &producer,
        101,
        1010,
        100,
        hash_l,
        [100u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            999,
            true,
            9,
            &[0xde, 0xad, 0x01],
            50,
            None,
        )],
        0,
        0,
        t0,
    );
    producer.flush().expect("flush L");
    let st_l = producer
        .query_bank_status((101, 1010))
        .expect("q L")
        .expect("ep");
    assert!(!st_l.target_completed && !st_l.target_retired);
    assert_eq!(st_l.pending_count, 1);

    // 3. D=(103, 1030) with parent (101, hash L), complete data INCLUDING receipt.
    let d_first = t0 + 10_000;
    complete_bank_events(
        &producer,
        103,
        1030,
        101,
        hash_d,
        hash_l,
        &[(
            [0x01; 32],
            [0x02; 32],
            888,
            true,
            9,
            &[0xde, 0xad, 0x03],
            51,
            None,
        )],
        0,
        0,
        false,
        d_first,
    );
    let st_d = producer
        .query_bank_status((103, 1030))
        .expect("q D")
        .expect("ep");
    assert!(
        !st_d.target_completed && !st_d.target_retired,
        "D must remain pending while parent L is not completed"
    );
    assert_eq!(st_d.pending_count, 2);

    // 4. W=(102, 1020) on parent H with canonical write + Rooted(102, parent=100).
    complete_bank_events(
        &producer,
        102,
        1020,
        100,
        hash_w,
        [100u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            200,
            true,
            9,
            &[0xca, 0xfe, 0x02],
            60,
            None,
        )],
        0,
        0,
        true,
        t0 + 20_000,
    );
    let snap2 = producer.control_snapshot().expect("ctrl 2");
    assert_eq!(snap2.state, Some(ControlState::Ready));
    assert_eq!(snap2.latest_generation, 2);

    let st_l_after = producer
        .query_bank_status((101, 1010))
        .expect("q L after")
        .expect("ep");
    let st_d_after = producer
        .query_bank_status((103, 1030))
        .expect("q D after")
        .expect("ep");
    assert!(
        st_l_after.target_retired && !st_l_after.target_completed,
        "L must be retired and never completed"
    );
    assert!(
        st_d_after.target_retired && !st_d_after.target_completed,
        "D must be retired together with L's descendant closure"
    );
    assert_eq!(st_d_after.pending_count, 0);

    let gen2 = read_generation_page(&producer, epoch, 2);
    assert_eq!(gen2.bank().slot, 102);
    assert_eq!(gen2.bank().bank_id, 1020);
    assert_eq!(
        gen2.completion().parent_publication_id,
        gen1.publication().publication_id
    );

    // 5. C=(104, 1040) on parent W without Rooted -> publishes gen 3 with canonical H->W->C state.
    complete_bank_events(
        &producer,
        104,
        1040,
        102,
        hash_c,
        hash_w,
        &[(
            [0x01; 32],
            [0x02; 32],
            300,
            true,
            9,
            &[0xca, 0xfe, 0x04],
            61,
            None,
        )],
        0,
        0,
        false,
        t0 + 30_000,
    );
    let snap3 = producer.control_snapshot().expect("ctrl 3");
    assert_eq!(snap3.state, Some(ControlState::Ready));
    assert_eq!(snap3.latest_generation, 3);
    let gen3 = read_generation_page(&producer, epoch, 3);
    assert_eq!(gen3.bank().slot, 104);
    assert_eq!(gen3.bank().bank_id, 1040);
    assert_eq!(
        gen3.completion().parent_publication_id,
        gen2.publication().publication_id
    );
    let acct3 = gen3
        .accounts()
        .iter()
        .find(|a| a.record.key == [0x01; 32])
        .expect("key 0x01 in gen3");
    assert_eq!(acct3.record.lamports, 300);
    assert_eq!(acct3.data, &[0xca, 0xfe, 0x04]);

    // 6. Advance virtual time past D's 15s deadline -> must stay Ready, and 105 publishes gen 4.
    producer
        .tick_deadlines_at(d_first + 15_000_000_000)
        .expect("tick past D deadline");
    let snap_after_tick = producer.control_snapshot().expect("ctrl after tick");
    assert_eq!(snap_after_tick.state, Some(ControlState::Ready));
    assert_eq!(snap_after_tick.fatal_code, 0);

    complete_bank_events(
        &producer,
        105,
        1050,
        104,
        hash_105,
        hash_c,
        &[],
        0,
        0,
        false,
        t0 + 40_000,
    );
    let snap4 = producer.control_snapshot().expect("ctrl 4");
    assert_eq!(snap4.state, Some(ControlState::Ready));
    assert_eq!(snap4.latest_generation, 4);
    let gen4 = read_generation_page(&producer, epoch, 4);
    assert_eq!(gen4.bank().slot, 105);
    assert_eq!(gen4.bank().bank_id, 1050);
    assert_eq!(
        gen4.completion().parent_publication_id,
        gen3.publication().publication_id
    );
    let acct4 = gen4
        .accounts()
        .iter()
        .find(|a| a.record.key == [0x01; 32])
        .expect("key 0x01 in gen4");
    assert_eq!(acct4.record.lamports, 300);
    assert_eq!(acct4.data, &[0xca, 0xfe, 0x04]);
}

#[test]
fn confirmed_skip_retires_unpublished_loser_without_waiting_for_root() {
    // Variant A (BlockMeta/complete first, then Confirmed; deliberately NO Rooted):
    // H=100 published, L=101(parent 100) only CreatedBank, W=102(parent 100) complete + Confirmed,
    // C=104(parent 102) complete -> L retired on Confirmed without Rooted, stays Ready past L+15s.
    {
        let td = TestDir::new("e2-confirmed-after-complete");
        let producer = start_producer(
            &td,
            105,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let epoch = ack.coverage.coverage_epoch;

        let t0 = now_ns() + 50_000;
        let l_first = t0;
        producer
            .on_created_bank(101, 1010, Some(100), l_first)
            .expect("cb L 1010");
        producer.flush().expect("flush L");

        // Complete W=(102, 1020) on parent 100 WITHOUT Rooted and WITHOUT Confirmed yet.
        complete_bank_events(
            &producer,
            102,
            1020,
            100,
            [0x22; 32],
            [100u8; 32],
            &[(
                [0x01; 32],
                [0x02; 32],
                220,
                true,
                9,
                &[0xaa, 0xbb, 0x02],
                60,
                None,
            )],
            0,
            0,
            false,
            t0 + 10_000,
        );
        // First Processed/published W must NOT retire L before Confirmed/Rooted!
        let st_l_pre = producer
            .query_bank_status((101, 1010))
            .expect("q L pre")
            .expect("ep");
        assert!(
            !st_l_pre.target_retired && !st_l_pre.target_completed,
            "Processed winner alone must NOT retire L before Confirmed"
        );
        assert_eq!(st_l_pre.pending_count, 1);

        // Now deliver Confirmed(102, 1020, Some(100)) with NO Rooted.
        producer
            .on_confirmed(102, 1020, Some(100), t0 + 15_000)
            .expect("confirmed W");
        producer.flush().expect("flush confirmed W");

        let st_l_post = producer
            .query_bank_status((101, 1010))
            .expect("q L post")
            .expect("ep");
        assert!(
            st_l_post.target_retired && !st_l_post.target_completed,
            "validated Confirmed parent edge (100 -> 102) must retire skipped loser L=101"
        );
        assert_eq!(st_l_post.pending_count, 0);

        // C=(104, 1040) on parent 102 completes without Rooted -> gen 3.
        complete_bank_events(
            &producer,
            104,
            1040,
            102,
            [0x44; 32],
            [0x22; 32],
            &[],
            0,
            0,
            false,
            t0 + 20_000,
        );
        let snap3 = producer.control_snapshot().expect("ctrl 3");
        assert_eq!(snap3.state, Some(ControlState::Ready));
        assert_eq!(snap3.latest_generation, 3);
        let gen3 = read_generation_page(&producer, epoch, 3);
        assert_eq!(gen3.bank().slot, 104);

        // Past L's 15s deadline -> must remain Ready!
        producer
            .tick_deadlines_at(l_first + 15_000_000_000)
            .expect("tick past L deadline");
        let snap_after = producer.control_snapshot().expect("ctrl after tick");
        assert_eq!(snap_after.state, Some(ControlState::Ready));
        assert_eq!(snap_after.fatal_code, 0);
    }

    // Variant B (Reverse arrival order: Confirmed arrives BEFORE W's BlockMeta, with L -> D closure):
    {
        let td = TestDir::new("e2-confirmed-before-blockmeta");
        let producer = start_producer(
            &td,
            106,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

        let t0 = now_ns() + 50_000;
        let hash_l = [0x11; 32];
        let _ = feed_bank_events_without_receipt(
            &producer,
            101,
            1010,
            100,
            hash_l,
            [100u8; 32],
            &[],
            0,
            0,
            t0,
        );
        complete_bank_events(
            &producer,
            103,
            1030,
            101,
            [0x33; 32],
            hash_l,
            &[],
            0,
            0,
            false,
            t0 + 5_000,
        );

        // Confirmed(102, 1020, Some(100)) arrives BEFORE W's BlockMeta -> insufficient evidence!
        producer
            .on_confirmed(102, 1020, Some(100), t0 + 10_000)
            .expect("early confirmed W");
        producer.flush().expect("flush early confirmed");

        let st_l_early = producer
            .query_bank_status((101, 1010))
            .expect("q L early")
            .expect("ep");
        let st_d_early = producer
            .query_bank_status((103, 1030))
            .expect("q D early")
            .expect("ep");
        assert!(
            !st_l_early.target_retired && !st_d_early.target_retired,
            "Confirmed without W's BlockMeta/hash must keep L and D pending"
        );
        assert_eq!(st_l_early.pending_count, 2);

        // Now W's BlockMeta arrives (still no Rooted) -> edge validates and retires L + D!
        complete_bank_events(
            &producer,
            102,
            1020,
            100,
            [0x22; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            t0 + 15_000,
        );

        let st_l_done = producer
            .query_bank_status((101, 1010))
            .expect("q L done")
            .expect("ep");
        let st_d_done = producer
            .query_bank_status((103, 1030))
            .expect("q D done")
            .expect("ep");
        assert!(st_l_done.target_retired && !st_l_done.target_completed);
        assert!(st_d_done.target_retired && !st_d_done.target_completed);
        assert_eq!(st_d_done.pending_count, 0);

        producer
            .tick_deadlines_at(t0 + 15_000_000_000)
            .expect("tick past deadline");
        assert_eq!(
            producer.control_snapshot().expect("ctrl").state,
            Some(ControlState::Ready)
        );
    }

    // Negative Variant 1: Confirmed higher slot with NO verifiable parent edge (`parent_slot=None`
    // and `Some(100)` without BlockMeta) must NEVER retire L=101; L still hits CompletionTimeout.
    for (tag, parent_opt) in [("no-parent-slot", None), ("no-blockmeta", Some(100u64))] {
        let td = TestDir::new(&format!("e2-neg-{tag}"));
        let producer = start_producer(
            &td,
            107,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

        let t0 = now_ns() + 50_000;
        producer
            .on_created_bank(101, 1010, Some(100), t0)
            .expect("cb L");
        producer
            .on_confirmed(102, 1020, parent_opt, t0 + 1_000)
            .expect("confirmed W without proof");
        producer.flush().expect("flush");

        let st_l = producer
            .query_bank_status((101, 1010))
            .expect("q L")
            .expect("ep");
        assert!(
            !st_l.target_retired,
            "variant {tag}: unverified Confirmed higher slot must NOT retire L"
        );
        assert_eq!(st_l.pending_count, 1);

        producer
            .tick_deadlines_at(t0 + 15_000_000_000)
            .expect("tick 15s");
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::CompletionTimeout.code());
    }

    // Negative Variant 2: Parent conflict between Confirmed(parent=100) and W's BlockMeta(parent=101)
    // must revoke with SourceConflict and NOT retire L.
    {
        let td = TestDir::new("e2-neg-parent-conflict");
        let producer = start_producer(
            &td,
            108,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("ep");

        let t0 = now_ns() + 50_000;
        producer
            .on_created_bank(101, 1010, Some(100), t0)
            .expect("cb L");
        producer
            .on_created_bank(102, 1020, Some(101), t0 + 100)
            .expect("cb W");
        producer
            .close_accounts(BankMeta {
                slot: 102,
                bank_id: 1020,
                parent_slot: 101,
                last_blockhash: [0x22; 32],
                parent_last_blockhash: [0x11; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 200,
            })
            .expect("meta W");
        producer.flush().expect("flush pre-confirm");

        // Contradicting Confirmed declares parent=100 while BlockMeta declares parent=101.
        let _ = producer.on_confirmed(102, 1020, Some(100), t0 + 300);
        producer.flush().expect("flush conflict");

        assert!(ep.is_revoked());
        assert_eq!(ep.fatal_reason(), Some(Invalidation::SourceConflict));
        assert_eq!(
            ep.fatal_trigger(),
            Some("confirmed_parent_slot_mismatch_with_blockmeta")
        );
        let st_l = producer
            .query_bank_status((101, 1010))
            .expect("q L")
            .expect("ep");
        assert!(
            !st_l.target_retired,
            "contradicting Confirmed must NOT retire L"
        );
    }

    // Negative Variant 3: Multiple parents at parent_slot with identical last_blockhash
    // ("same hash, multiple parents") must revoke ForkUnproven and NOT retire L.
    {
        let td = TestDir::new("e2-neg-same-hash-multi-parent");
        let producer = start_producer(
            &td,
            109,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        producer.observe_callback(199);
        let _ack = register_epoch(&producer, standard_manifest(), 0, Limits::hard_limits());
        let ep = producer.active_epoch().expect("ep");

        let t0 = now_ns() + 50_000;
        let dup_hash = [0x55; 32];
        // Two completed banks at slot 200 with IDENTICAL last_blockhash (CatchingUp).
        complete_bank_events(
            &producer,
            200,
            2001,
            199,
            dup_hash,
            [199u8; 32],
            &[],
            0,
            0,
            false,
            t0,
        );
        complete_bank_events(
            &producer,
            200,
            2002,
            199,
            dup_hash,
            [199u8; 32],
            &[],
            0,
            0,
            false,
            t0 + 1_000,
        );
        // Pending L at slot 201.
        producer
            .on_created_bank(201, 2010, Some(200), t0 + 2_000)
            .expect("cb L 201");
        // W at slot 202 has BlockMeta pointing to (200, dup_hash).
        producer
            .on_created_bank(202, 2020, Some(200), t0 + 3_000)
            .expect("cb W 202");
        producer
            .close_accounts(BankMeta {
                slot: 202,
                bank_id: 2020,
                parent_slot: 200,
                last_blockhash: [0x77; 32],
                parent_last_blockhash: dup_hash,
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 3_100,
            })
            .expect("meta W 202");
        producer.flush().expect("flush pre-confirm");

        let _ = producer.on_confirmed(202, 2020, Some(200), t0 + 4_000);
        producer.flush().expect("flush ambig confirm");

        assert!(ep.is_revoked());
        assert_eq!(ep.fatal_reason(), Some(Invalidation::ForkUnproven));
        assert_eq!(
            ep.fatal_trigger(),
            Some("confirmed_parent_ambiguous_same_hash")
        );
        let st_l = producer
            .query_bank_status((201, 2010))
            .expect("q L 201")
            .expect("ep");
        assert!(
            !st_l.target_retired,
            "ambiguous same-hash parents must revoke ForkUnproven and NOT retire L"
        );
    }
}

#[test]
fn required_parent_missing_receipt_must_not_be_skipped() {
    use yellowstone_grpc_geyser::publication::ParentCompletionState;

    // Failure branch: B=101 (parent 100) has all LS events except ReconstructionReceipt;
    // C=102 (parent 101) has full events including receipt. Must NEVER skip B; must stall at
    // gen 1 and end in CompletionTimeout at 15s, rejecting any receipt delivered at/after deadline.
    {
        let td = TestDir::new("e3-missing-receipt-timeout");
        let producer = start_producer(
            &td,
            110,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("ep");

        let t0 = now_ns() + 50_000;
        let hash_b = [0xb1; 32];
        let hash_c = [0xc2; 32];
        let b_receipt = feed_bank_events_without_receipt(
            &producer,
            101,
            1010,
            100,
            hash_b,
            [100u8; 32],
            &[(
                [0x01; 32],
                [0x02; 32],
                501,
                true,
                9,
                &[0x0b, 0x01, 0x01],
                70,
                None,
            )],
            0,
            0,
            t0,
        );
        complete_bank_events(
            &producer,
            102,
            1020,
            101,
            hash_c,
            hash_b,
            &[(
                [0x01; 32],
                [0x02; 32],
                502,
                true,
                9,
                &[0x0c, 0x02, 0x02],
                71,
                None,
            )],
            0,
            0,
            false,
            t0 + 10_000,
        );

        let snap_pre = producer.control_snapshot().expect("ctrl pre");
        assert_eq!(snap_pre.state, Some(ControlState::Ready));
        assert_eq!(
            snap_pre.latest_generation, 1,
            "C must never skip missing-receipt required parent B"
        );
        let st_b = producer
            .query_bank_status((101, 1010))
            .expect("q B")
            .expect("ep");
        let st_c = producer
            .query_bank_status((102, 1020))
            .expect("q C")
            .expect("ep");
        assert!(!st_b.target_completed && !st_b.target_retired);
        assert!(!st_c.target_completed && !st_c.target_retired);
        assert_eq!(st_c.pending_count, 2);

        // At exact 15s deadline -> CompletionTimeout on B=(101, 1010) with missing receipt.
        producer
            .tick_deadlines_at(t0 + 15_000_000_000)
            .expect("tick 15s");
        assert!(ep.is_revoked());
        assert_eq!(ep.fatal_reason(), Some(Invalidation::CompletionTimeout));
        assert_eq!(
            ep.fatal_trigger(),
            Some("bank_completion_deadline_exceeded")
        );
        let ctx = ep.fatal_bank_context().expect("d1 context on B");
        assert_eq!(ctx.slot, 101);
        assert_eq!(ctx.bank_id, 1010);
        assert!(!ctx.receipt_seen);
        assert_eq!(ctx.parent_completed, ParentCompletionState::Completed);
        assert_eq!(ctx.pending_count, 2);

        // Delivering B's receipt at/after deadline must be rejected and never advance generation.
        let late_res = producer.on_reconstructed(b_receipt);
        assert!(matches!(
            late_res,
            Err(PublicationError::Revoked {
                reason: Invalidation::CompletionTimeout,
                ..
            })
        ));
        assert_eq!(
            producer
                .control_snapshot()
                .expect("ctrl post")
                .latest_generation,
            1
        );
    }

    // Success branch: deliver B's real ReconstructionReceipt BEFORE deadline -> B and C publish
    // sequentially as gen 2 and gen 3 with exact per-key raw values.
    {
        let td = TestDir::new("e3-receipt-before-deadline");
        let producer = start_producer(
            &td,
            111,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let epoch = ack.coverage.coverage_epoch;
        let gen1 = read_generation_page(&producer, epoch, 1);

        let t0 = now_ns() + 50_000;
        let hash_b = [0xb1; 32];
        let hash_c = [0xc2; 32];
        let b_receipt = feed_bank_events_without_receipt(
            &producer,
            101,
            1010,
            100,
            hash_b,
            [100u8; 32],
            &[(
                [0x01; 32],
                [0x02; 32],
                501,
                true,
                9,
                &[0x0b, 0x01, 0x01],
                70,
                None,
            )],
            0,
            0,
            t0,
        );
        complete_bank_events(
            &producer,
            102,
            1020,
            101,
            hash_c,
            hash_b,
            &[(
                [0x04; 32],
                [0x05; 32],
                777,
                false,
                1,
                &[0x0c, 0x02, 0x02],
                71,
                None,
            )],
            0,
            0,
            false,
            t0 + 10_000,
        );
        assert_eq!(
            producer
                .control_snapshot()
                .expect("ctrl stalled")
                .latest_generation,
            1
        );

        // Deliver B's receipt before deadline (ticking at +10s still Ready).
        producer
            .tick_deadlines_at(t0 + 10_000_000_000)
            .expect("tick 10s");
        assert_eq!(
            producer.control_snapshot().expect("ctrl 10s").state,
            Some(ControlState::Ready)
        );
        producer
            .on_reconstructed(b_receipt)
            .expect("deliver B receipt");
        producer.flush().expect("flush B+C publish");

        let snap = producer.control_snapshot().expect("ctrl done");
        assert_eq!(snap.state, Some(ControlState::Ready));
        assert_eq!(snap.latest_generation, 3);

        let gen2 = read_generation_page(&producer, epoch, 2);
        assert_eq!(gen2.bank().slot, 101);
        assert_eq!(
            gen2.completion().parent_publication_id,
            gen1.publication().publication_id
        );
        let g2_k1 = gen2
            .accounts()
            .iter()
            .find(|a| a.record.key == [0x01; 32])
            .expect("k1 in gen2");
        assert_eq!(g2_k1.record.lamports, 501);
        assert_eq!(g2_k1.data, &[0x0b, 0x01, 0x01]);

        let gen3 = read_generation_page(&producer, epoch, 3);
        assert_eq!(gen3.bank().slot, 102);
        assert_eq!(
            gen3.completion().parent_publication_id,
            gen2.publication().publication_id
        );
        let g3_k1 = gen3
            .accounts()
            .iter()
            .find(|a| a.record.key == [0x01; 32])
            .expect("k1 inherited in gen3");
        assert_eq!(g3_k1.record.lamports, 501);
        assert_eq!(g3_k1.data, &[0x0b, 0x01, 0x01]);
        let g3_k4 = gen3
            .accounts()
            .iter()
            .find(|a| a.record.key == [0x04; 32])
            .expect("k4 written in gen3");
        assert_eq!(g3_k4.record.lamports, 777);
        assert_eq!(g3_k4.data, &[0x0c, 0x02, 0x02]);
    }
}

#[test]
fn off_chain_pending_does_not_block_eligible_child() {
    // Branch A: L=101 pending does NOT block eligible direct child C=102(parent 100) from
    // publishing immediately (without Rooted/Confirmed); then verifiable Confirmed skip evidence
    // retires L before its deadline and epoch stays Ready past L+15s.
    {
        let td = TestDir::new("e4-offchain-then-confirmed");
        let producer = start_producer(
            &td,
            112,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());

        let t0 = now_ns() + 50_000;
        producer
            .on_created_bank(101, 1010, Some(100), t0)
            .expect("cb L 101");
        producer.flush().expect("flush L");

        // C=(102, 1020) directly on H=100 publishes gen 2 while L=101 is still pending.
        complete_bank_events(
            &producer,
            102,
            1020,
            100,
            [0x22; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            t0 + 10_000,
        );
        let snap2 = producer.control_snapshot().expect("ctrl 2");
        assert_eq!(snap2.state, Some(ControlState::Ready));
        assert_eq!(snap2.latest_generation, 2);

        // `parent != head` MUST NOT have retired L without Confirmed/Rooted proof!
        let st_l_mid = producer
            .query_bank_status((101, 1010))
            .expect("q L mid")
            .expect("ep");
        assert!(!st_l_mid.target_retired && !st_l_mid.target_completed);
        assert_eq!(st_l_mid.pending_count, 1);

        // Deliver verifiable Confirmed skip edge (100 -> 102) before deadline -> retires L.
        producer
            .on_confirmed(102, 1020, Some(100), t0 + 20_000)
            .expect("confirm 102");
        producer.flush().expect("flush confirm");

        let st_l_done = producer
            .query_bank_status((101, 1010))
            .expect("q L done")
            .expect("ep");
        assert!(st_l_done.target_retired && !st_l_done.target_completed);
        assert_eq!(st_l_done.pending_count, 0);

        producer
            .tick_deadlines_at(t0 + 15_000_000_000)
            .expect("tick 15s");
        assert_eq!(
            producer.control_snapshot().expect("ctrl after").state,
            Some(ControlState::Ready)
        );
    }

    // Branch B (Control without exclusion proof): C=102 publishes gen 2, NO Confirmed/Rooted
    // ever arrives -> L=101 stays pending (`parent != head` is NOT proof) and times out at 15s.
    {
        let td = TestDir::new("e4-control-no-proof-timeout");
        let producer = start_producer(
            &td,
            113,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("ep");

        let t0 = now_ns() + 50_000;
        producer
            .on_created_bank(101, 1010, Some(100), t0)
            .expect("cb L 101");
        complete_bank_events(
            &producer,
            102,
            1020,
            100,
            [0x22; 32],
            [100u8; 32],
            &[],
            0,
            0,
            false,
            t0 + 10_000,
        );
        assert_eq!(
            producer
                .control_snapshot()
                .expect("ctrl 2")
                .latest_generation,
            2
        );

        let st_l = producer
            .query_bank_status((101, 1010))
            .expect("q L")
            .expect("ep");
        assert!(!st_l.target_retired);

        producer
            .tick_deadlines_at(t0 + 15_000_000_000)
            .expect("tick 15s");
        assert!(ep.is_revoked());
        assert_eq!(ep.fatal_reason(), Some(Invalidation::CompletionTimeout));
        let ctx = ep.fatal_bank_context().expect("d1 context");
        assert_eq!(ctx.slot, 101);
        assert_eq!(ctx.bank_id, 1010);
        assert_eq!(ctx.head, Some((102, 1020)));
    }
}

#[test]
fn v18_update_bank_status_dead_revokes_publication() {
    use agave_geyser_plugin_interface::geyser_plugin_interface::SlotStatus as GeyserSlotStatus;

    let td = TestDir::new("v18-dead-bank-status");
    let grpc_sock = td.root.join("grpc-dead.sock");
    let cfg_path = td.root.join("plugin-dead.json");
    let cfg_json = serde_json::json!({
        "libpath": "/unused.so",
        "grpc": {
            "address": format!("unix://{}", grpc_sock.display()),
            "channel_capacity": "128"
        },
        "publication": {
            "enabled": true,
            "control_socket": td.sock_path.to_string_lossy(),
            "data_root": td.data_root().to_string_lossy(),
            "consumer_uid": current_euid(),
            "node_binding": {
                "genesis_hash": bs58::encode([0x09; 32]).into_string(),
                "validator_identity": bs58::encode([0x0a; 32]).into_string(),
                "validator_git": "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
                "build_manifest_hash": "0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d",
                "deployment_binding_hash": "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f"
            }
        }
    });
    fs::write(
        &cfg_path,
        serde_json::to_vec(&cfg_json).expect("serialize plugin config"),
    )
    .expect("write plugin config");

    let mut plugin = Plugin::default();
    plugin
        .on_load(cfg_path.to_str().expect("utf8 cfg path"), false)
        .expect("load plugin");

    let producer = plugin.publication().expect("publication enabled");
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
    let ep = producer.active_epoch().expect("active epoch");
    assert!(!ep.is_revoked());

    // In v18, SlotStatus::Dead is delivered through update_bank_status (not update_slot_status).
    plugin
        .update_bank_status(
            100,
            Some(99),
            &GeyserSlotStatus::Dead("v18 dead fork".to_owned()),
            100,
        )
        .expect("update_bank_status Dead succeeds");
    producer.flush().expect("flush");

    assert!(
        ep.is_revoked(),
        "v18 Dead via update_bank_status must revoke affected epoch"
    );
    assert_eq!(ep.fatal_reason(), Some(Invalidation::DeadFork));

    plugin.on_unload();
}

#[rstest::rstest]
#[case::omitted(false)]
#[case::explicit_false(true)]
fn v18_publication_disabled_leaves_producer_none_and_callbacks_unchanged(
    #[case] include_disabled_section: bool,
) {
    use agave_geyser_plugin_interface::geyser_plugin_interface::SlotStatus as GeyserSlotStatus;

    let td = TestDir::new(if include_disabled_section {
        "v18-pub-off-explicit"
    } else {
        "v18-pub-off-omitted"
    });
    let grpc_sock = td.root.join("grpc-off.sock");
    let cfg_path = td.root.join("plugin-off.json");
    let mut cfg_obj = serde_json::json!({
        "libpath": "/unused.so",
        "grpc": {
            "address": format!("unix://{}", grpc_sock.display()),
            "channel_capacity": "128"
        }
    });
    if include_disabled_section {
        cfg_obj["publication"] = serde_json::json!({
            "enabled": false,
            "control_socket": td.sock_path.to_string_lossy(),
            "data_root": td.data_root().to_string_lossy(),
            "consumer_uid": current_euid(),
            "node_binding": {
                "genesis_hash": bs58::encode([0x09; 32]).into_string(),
                "validator_identity": bs58::encode([0x0a; 32]).into_string(),
                "validator_git": "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
                "build_manifest_hash": "0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d",
                "deployment_binding_hash": "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f"
            }
        });
    }
    fs::write(
        &cfg_path,
        serde_json::to_vec(&cfg_obj).expect("serialize plugin config"),
    )
    .expect("write plugin config");

    let mut plugin = Plugin::default();
    plugin
        .on_load(cfg_path.to_str().expect("utf8 cfg path"), false)
        .expect("load plugin");
    assert!(
        plugin.publication().is_none(),
        "publication producer must not start when disabled"
    );
    assert!(
        !td.sock_path.exists(),
        "disabled publication must not bind control socket"
    );

    // Exercise v18 callbacks with publication disabled.
    plugin
        .update_slot_status(10, Some(9), &GeyserSlotStatus::FirstShredReceived)
        .expect("update_slot_status");
    plugin
        .update_bank_status(10, Some(9), &GeyserSlotStatus::CreatedBank, 10)
        .expect("update_bank_status CreatedBank");
    let key = [0x01; 32];
    let owner = [0x02; 32];
    let data = [1u8, 2, 3];
    let info = ReplicaAccountInfoV3 {
        pubkey: &key,
        lamports: 100,
        owner: &owner,
        executable: false,
        rent_epoch: 0,
        data: &data,
        write_version: 1,
        txn: None,
    };
    plugin
        .update_account_for_bank(ReplicaAccountInfoVersions::V0_0_3(&info), 10, 10)
        .expect("update_account_for_bank");
    plugin
        .update_bank_status(10, Some(9), &GeyserSlotStatus::Processed, 10)
        .expect("update_bank_status Processed");
    plugin
        .update_bank_status(11, Some(10), &GeyserSlotStatus::Dead("dead".to_owned()), 11)
        .expect("update_bank_status Dead");

    plugin.on_unload();
}

#[cfg(feature = "lsb-test-hooks")]
#[derive(Debug, Clone, Copy)]
enum P001DescendantCase {
    DeadChild,
    DeadAncestor,
    ClearedChild,
    UnrelatedSlotRetry,
}

#[cfg(feature = "lsb-test-hooks")]
#[rstest::rstest]
#[case::dead_child(P001DescendantCase::DeadChild)]
#[case::dead_ancestor(P001DescendantCase::DeadAncestor)]
#[case::cleared_child(P001DescendantCase::ClearedChild)]
#[case::unrelated_slot_retry(P001DescendantCase::UnrelatedSlotRetry)]
fn rw2_p0_01_descendant_revocation_during_pre_release_barrier(#[case] case: P001DescendantCase) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let tag = format!("rw2-p0-01-desc-{case:?}");
    let td = TestDir::new(&tag);
    let producer = start_producer(
        &td,
        130,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
    let ep = producer.active_epoch().expect("active epoch");
    let src_digest = producer.registry().source_digest();

    let (entered_tx, entered_rx) = crossbeam_channel::bounded::<(u64, bool)>(4);
    let (resume_tx, resume_rx) = crossbeam_channel::bounded::<()>(4);
    let hook_hits = Arc::new(AtomicUsize::new(0));
    let hook_hits_cl = Arc::clone(&hook_hits);

    producer.set_pre_release_hook_for_test(Some(Arc::new(move |gen_num, is_bootstrap| {
        let hit = hook_hits_cl.fetch_add(1, Ordering::SeqCst);
        if hit == 0 {
            entered_tx
                .send((gen_num, is_bootstrap))
                .expect("send entered");
            resume_rx.recv().expect("recv resume");
        }
    })));

    // Enqueue all events for descendant bank (101, 101) without calling flush() on this thread.
    let t0 = now_ns() + 30_000;
    let receipt = feed_bank_events_without_receipt(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            55,
            true,
            9,
            &[0xaa, 0xbb, 0xcc],
            21,
            None,
        )],
        0,
        0,
        t0,
    );
    producer
        .on_reconstructed(receipt)
        .expect("on_reconstructed 101");

    // Wait deterministically until worker is paused AFTER verify_shared + file write and BEFORE
    // the final Release-store of generation 2.
    let (paused_gen, is_bootstrap) = entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker must hit pre-release barrier for gen 2");
    assert_eq!(paused_gen, 2);
    assert!(!is_bootstrap);

    // Inject the revocation while the worker is paused before Release (must be non-blocking).
    match case {
        P001DescendantCase::DeadChild => {
            producer.on_dead_slot(101).expect("inject Dead(101)");
        }
        P001DescendantCase::DeadAncestor => {
            producer.on_dead_slot(100).expect("inject Dead(100)");
        }
        P001DescendantCase::ClearedChild => {
            producer
                .on_cleared_bank(101, 101)
                .expect("inject Cleared(101, 101)");
        }
        P001DescendantCase::UnrelatedSlotRetry => {
            producer
                .on_dead_slot(200)
                .expect("inject unrelated Dead(200)");
        }
    }

    // Generation 2 is NOT published yet and pin_generation(2) must fail.
    assert!(
        ep.pin_generation(77, &src_digest, 2, &[0u8; 32]).is_err(),
        "gen 2 must not be pinnable before Release"
    );

    // Release the worker and wait for full drain.
    resume_tx.send(()).expect("release pre-release barrier");
    producer.flush().expect("flush after barrier");

    let snap = producer.control_snapshot().expect("ctrl snapshot");
    match case {
        P001DescendantCase::DeadAncestor => {
            assert_eq!(
                snap.latest_generation, 1,
                "Dead(100): gen 2 must NEVER be published after ancestor revocation during encoding"
            );
            assert!(
                !ep.generation_path(2).exists(),
                "Dead(100): prepared gen-2 file must be unlinked"
            );
            assert!(
                ep.pin_generation(77, &src_digest, 2, &[0u8; 32]).is_err(),
                "Dead(100): pin_generation(2) must fail"
            );
            assert_eq!(snap.state, Some(ControlState::Invalid));
            assert_eq!(snap.fatal_code, Invalidation::DeadFork.code());
            assert_eq!(hook_hits.load(Ordering::SeqCst), 1);
        }
        P001DescendantCase::DeadChild | P001DescendantCase::ClearedChild => {
            assert_eq!(
                snap.latest_generation, 1,
                "{case:?}: gen 2 must NEVER be published"
            );
            assert!(
                !ep.generation_path(2).exists(),
                "{case:?}: prepared gen-2 file must be unlinked"
            );
            assert!(
                ep.pin_generation(77, &src_digest, 2, &[0u8; 32]).is_err(),
                "{case:?}: pin_generation(2) must fail"
            );
            // Existing BankManager semantics for an unpublished future child bank (slot > head.0,
            // no pending descendants): retire the bank and keep the epoch Ready at gen 1.
            assert_eq!(
                snap.state,
                Some(ControlState::Ready),
                "{case:?}: revoking unpublished future child 101 must keep epoch Ready at gen 1"
            );
            assert_eq!(snap.fatal_code, 0);
            let st = producer
                .query_bank_status((101, 101))
                .expect("query 101")
                .expect("epoch");
            assert!(st.target_retired && !st.target_completed);
            assert_eq!(hook_hits.load(Ordering::SeqCst), 1);
        }
        P001DescendantCase::UnrelatedSlotRetry => {
            assert_eq!(
                snap.state,
                Some(ControlState::Ready),
                "unrelated-slot revocation during encoding must NOT invalidate epoch"
            );
            assert_eq!(snap.fatal_code, 0);
            assert_eq!(
                snap.latest_generation, 2,
                "gen 2 must publish after retrying past unrelated-slot revocation"
            );
            assert_eq!(
                hook_hits.load(Ordering::SeqCst),
                2,
                "expected first attempt rejected + second attempt published"
            );
            let pin = ep
                .pin_generation(77, &src_digest, 2, &[0u8; 32])
                .expect("pin gen 2 after retry");
            assert_eq!(pin.generation, 2);
            ep.release_pin(77, pin.pin_id).expect("release pin");
            let page = read_generation_page(&producer, ep.coverage_epoch, 2);
            assert_eq!(page.bank().slot, 101);
        }
    }
}

#[cfg(feature = "lsb-test-hooks")]
#[derive(Debug, Clone, Copy)]
enum P001BootstrapCase {
    DeadAnchor,
    DeadAncestor,
    ClearedAnchor,
    UnrelatedClearedRetry,
}

#[cfg(feature = "lsb-test-hooks")]
#[rstest::rstest]
#[case::dead_anchor(P001BootstrapCase::DeadAnchor)]
#[case::dead_ancestor(P001BootstrapCase::DeadAncestor)]
#[case::cleared_anchor(P001BootstrapCase::ClearedAnchor)]
#[case::unrelated_cleared_retry(P001BootstrapCase::UnrelatedClearedRetry)]
fn rw2_p0_01_bootstrap_revocation_during_pre_release_barrier(#[case] case: P001BootstrapCase) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let tag = format!("rw2-p0-01-boot-{case:?}");
    let td = TestDir::new(&tag);
    let producer = start_producer(
        &td,
        131,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    producer.observe_callback(97);
    let manifest = standard_manifest();
    let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
    let ep = producer.active_epoch().expect("active epoch");
    let src_digest = producer.registry().source_digest();
    let t0 = now_ns();

    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            42,
            true,
            9,
            &[0x00, 0x01, 0xfe],
            11,
            None,
        )],
        0,
        0,
        true,
        t0 + 10_000,
    );
    complete_bank_events(
        &producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 20_000,
    );
    if matches!(case, P001BootstrapCase::UnrelatedClearedRetry) {
        // An unrelated unpublished pending bank at slot 150 to clear during BootstrapRoot build.
        producer
            .on_created_bank(150, 1500, Some(100), t0 + 25_000)
            .expect("created 150");
        producer.flush().expect("flush 150");
    }

    // Put batch 2 at slot 100 so (100, 100) is an explicit baseline anchor.
    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        98,
        98,
        98,
        0,
        &manifest[0..1],
        &[Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd]))],
    );
    let b1 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        1,
        99,
        99,
        98,
        1,
        &manifest[1..2],
        &[None],
    );
    let b2 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        2,
        100,
        100,
        98,
        2,
        &manifest[2..3],
        &[Some((SYSVAR_OWNER, 1, false, 0, clock_data(100)))],
    );
    producer.submit_baseline(b0).expect("submit b0");
    producer.submit_baseline(b1).expect("submit b1");
    producer.submit_baseline(b2).expect("submit b2");

    let (entered_tx, entered_rx) = crossbeam_channel::bounded::<(u64, bool)>(4);
    let (resume_tx, resume_rx) = crossbeam_channel::bounded::<()>(4);
    let hook_hits = Arc::new(AtomicUsize::new(0));
    let hook_hits_cl = Arc::clone(&hook_hits);

    producer.set_pre_release_hook_for_test(Some(Arc::new(move |gen_num, is_bootstrap| {
        let hit = hook_hits_cl.fetch_add(1, Ordering::SeqCst);
        if hit == 0 {
            entered_tx
                .send((gen_num, is_bootstrap))
                .expect("send entered");
            resume_rx.recv().expect("recv resume");
        }
    })));

    let prod_bg = Arc::clone(&producer);
    let finish_handle = std::thread::spawn(move || prod_bg.finish_baseline());

    let (paused_gen, is_bootstrap) = entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker must hit pre-release barrier for BootstrapRoot gen 1");
    assert_eq!(paused_gen, 1);
    assert!(is_bootstrap);

    match case {
        P001BootstrapCase::DeadAnchor => {
            producer.on_dead_slot(100).expect("inject Dead(100)");
        }
        P001BootstrapCase::DeadAncestor => {
            producer.on_dead_slot(98).expect("inject Dead(98)");
        }
        P001BootstrapCase::ClearedAnchor => {
            producer
                .on_cleared_bank(100, 100)
                .expect("inject Cleared(100, 100)");
        }
        P001BootstrapCase::UnrelatedClearedRetry => {
            producer
                .on_cleared_bank(150, 1500)
                .expect("inject unrelated Cleared(150, 1500)");
        }
    }

    assert!(
        ep.pin_generation(78, &src_digest, 1, &[0u8; 32]).is_err(),
        "gen 1 must not be pinnable before Release"
    );

    resume_tx.send(()).expect("release barrier");
    let finish_res = finish_handle.join().expect("join finish_baseline");
    producer.flush().expect("flush after bootstrap barrier");

    let snap = producer.control_snapshot().expect("ctrl snapshot");
    match case {
        P001BootstrapCase::DeadAnchor | P001BootstrapCase::DeadAncestor => {
            assert!(finish_res.is_err(), "{case:?}: finish_baseline must fail");
            assert_eq!(
                snap.latest_generation, 0,
                "{case:?}: gen 1 must NEVER publish"
            );
            assert!(
                !ep.generation_path(1).exists(),
                "{case:?}: gen-1 file must be unlinked"
            );
            assert!(ep.pin_generation(78, &src_digest, 1, &[0u8; 32]).is_err());
            assert_eq!(snap.state, Some(ControlState::Invalid));
            assert_eq!(snap.fatal_code, Invalidation::DeadFork.code());
            assert_eq!(hook_hits.load(Ordering::SeqCst), 1);
        }
        P001BootstrapCase::ClearedAnchor => {
            assert!(
                finish_res.is_err(),
                "ClearedAnchor: finish_baseline must fail"
            );
            assert_eq!(
                snap.latest_generation, 0,
                "ClearedAnchor: gen 1 must NEVER publish"
            );
            assert!(
                !ep.generation_path(1).exists(),
                "ClearedAnchor: gen-1 file must be unlinked"
            );
            assert!(ep.pin_generation(78, &src_digest, 1, &[0u8; 32]).is_err());
            assert_eq!(snap.state, Some(ControlState::Invalid));
            assert_eq!(snap.fatal_code, Invalidation::ClearedBank.code());
            assert_eq!(hook_hits.load(Ordering::SeqCst), 1);
        }
        P001BootstrapCase::UnrelatedClearedRetry => {
            let id = finish_res.expect("unrelated cleared must retry and succeed");
            assert_eq!(id.generation, 1);
            assert_eq!(snap.state, Some(ControlState::Ready));
            assert_eq!(snap.fatal_code, 0);
            assert_eq!(snap.latest_generation, 1);
            assert_eq!(hook_hits.load(Ordering::SeqCst), 2);
            let pin = ep
                .pin_generation(78, &src_digest, 1, &[0u8; 32])
                .expect("pin gen 1 after retry");
            assert_eq!(pin.generation, 1);
            ep.release_pin(78, pin.pin_id).expect("release pin");
            let st_150 = producer
                .query_bank_status((150, 1500))
                .expect("query 150")
                .expect("epoch");
            assert!(st_150.target_retired);
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum P002ArrivalOrder {
    /// Confirmed(None) arrives AFTER W's BlockMeta and Processed (W completed).
    AfterBlockMetaAndProcessed,
    /// Confirmed(None) arrives BEFORE W's Processed and BlockMeta (Processed -> BlockMeta).
    BeforeProcessedThenBlockMeta,
    /// Confirmed(None) arrives BEFORE W's BlockMeta and Processed (BlockMeta -> Processed).
    BeforeBlockMetaThenProcessed,
}

#[rstest::rstest]
#[case::confirmed_after(P002ArrivalOrder::AfterBlockMetaAndProcessed)]
#[case::confirmed_before_proc_then_meta(P002ArrivalOrder::BeforeProcessedThenBlockMeta)]
#[case::confirmed_before_meta_then_proc(P002ArrivalOrder::BeforeBlockMetaThenProcessed)]
fn rw2_p0_02_confirmed_none_validates_parent_from_blockmeta_and_retires_skipped_loser(
    #[case] order: P002ArrivalOrder,
) {
    let tag = format!("rw2-p0-02-none-{order:?}");
    let td = TestDir::new(&tag);
    let producer = start_producer(
        &td,
        132,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
    let ep = producer.active_epoch().expect("ep");
    let t0 = now_ns() + 50_000;

    // Skipped loser L=(101, 1010) (missing receipt) and its descendant D=(103, 1030).
    let hash_l = [0x11; 32];
    let _ = feed_bank_events_without_receipt(
        &producer,
        101,
        1010,
        100,
        hash_l,
        [100u8; 32],
        &[],
        0,
        0,
        t0,
    );
    complete_bank_events(
        &producer,
        103,
        1030,
        101,
        [0x33; 32],
        hash_l,
        &[],
        0,
        0,
        false,
        t0 + 5_000,
    );

    let w_meta = BankMeta {
        slot: 102,
        bank_id: 1020,
        parent_slot: 100,
        last_blockhash: [0x22; 32],
        parent_last_blockhash: [100u8; 32],
        executed_transaction_count: 0,
        entries_count: 0,
        callback_mono_ns: t0 + 10_300,
    };

    match order {
        P002ArrivalOrder::AfterBlockMetaAndProcessed => {
            complete_bank_events(
                &producer,
                102,
                1020,
                100,
                [0x22; 32],
                [100u8; 32],
                &[],
                0,
                0,
                false,
                t0 + 10_000,
            );
            // Before Confirmed, L and D are still pending.
            let pre = producer
                .query_bank_status((101, 1010))
                .expect("q pre")
                .expect("ep");
            assert!(!pre.target_retired && pre.pending_count == 2);

            // Real Agave 4.5.2 Confirmed shape: parent_slot = None.
            producer
                .on_confirmed(102, 1020, None, t0 + 15_000)
                .expect("confirmed W None");
            producer.flush().expect("flush confirmed W None");
        }
        P002ArrivalOrder::BeforeProcessedThenBlockMeta => {
            // Confirmed(None) arrives first -> missing BlockMeta, must stay pending.
            producer
                .on_confirmed(102, 1020, None, t0 + 8_000)
                .expect("early confirmed W None");
            producer
                .on_created_bank(102, 1020, Some(100), t0 + 9_000)
                .expect("cb W");
            producer
                .on_processed(102, 1020, Some(100), t0 + 9_500)
                .expect("proc W");
            producer.flush().expect("flush before blockmeta");

            // Still missing BlockMeta -> L and D MUST NOT be retired yet!
            let mid = producer
                .query_bank_status((101, 1010))
                .expect("q mid")
                .expect("ep");
            assert!(
                !mid.target_retired,
                "Confirmed(None) + Processed without BlockMeta must stay pending"
            );

            // Now BlockMeta arrives -> revalidation derives parent=100 and retires L + D!
            feed_four_sysvars(&producer, 102, 1020, t0 + 10_010);
            producer.close_accounts(w_meta).expect("close W");
            producer.flush().expect("flush blockmeta W");
        }
        P002ArrivalOrder::BeforeBlockMetaThenProcessed => {
            producer
                .on_confirmed(102, 1020, None, t0 + 8_000)
                .expect("early confirmed W None");
            producer
                .on_created_bank(102, 1020, Some(100), t0 + 9_000)
                .expect("cb W");
            feed_four_sysvars(&producer, 102, 1020, t0 + 10_010);
            producer.close_accounts(w_meta).expect("close W");
            producer.flush().expect("flush blockmeta W");

            // Late Processed arrives with matching parent -> stays valid & Ready.
            producer
                .on_processed(102, 1020, Some(100), t0 + 11_000)
                .expect("late proc W");
            producer.flush().expect("flush late proc W");
        }
    }

    // L and D must be retired and never published.
    let st_l = producer
        .query_bank_status((101, 1010))
        .expect("q L")
        .expect("ep");
    let st_d = producer
        .query_bank_status((103, 1030))
        .expect("q D")
        .expect("ep");
    assert!(
        st_l.target_retired && !st_l.target_completed,
        "L must retire"
    );
    assert!(
        st_d.target_retired && !st_d.target_completed,
        "D must retire"
    );

    // Finish W if not yet completed, so W publishes as gen 2 (never L!).
    if !matches!(order, P002ArrivalOrder::AfterBlockMetaAndProcessed) {
        producer
            .on_reconstructed(ReconstructionReceipt {
                slot: 102,
                bank_id: 1020,
                parent_slot: 100,
                sysvar_mask: 0x0f,
                footer_required: false,
                footer_present: false,
                tx_count: 0,
                entry_count: 0,
                blockmeta_digest: hash_block_meta_fields(
                    102,
                    1020,
                    100,
                    [0x22; 32],
                    [100u8; 32],
                    0,
                    0,
                ),
                footer_digest: [0u8; 32],
            })
            .expect("receipt W");
        producer.flush().expect("flush W complete");
    }

    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(snap.state, Some(ControlState::Ready));
    assert_eq!(snap.fatal_code, 0);
    assert_eq!(snap.latest_generation, 2);
    let page2 = read_generation_page(&producer, ep.coverage_epoch, 2);
    assert_eq!(page2.bank().slot, 102);

    // Past L's 15s deadline: no CompletionTimeout!
    producer
        .tick_deadlines_at(t0 + 15_000_000_000)
        .expect("tick past L deadline");
    let snap_after = producer.control_snapshot().expect("ctrl after");
    assert_eq!(snap_after.state, Some(ControlState::Ready));
    assert_eq!(snap_after.fatal_code, 0);
}

#[test]
fn rw2_p0_02_confirmed_none_missing_blockmeta_stays_pending_and_contradictory_fails() {
    // Subcase A: Confirmed(None) with CreatedBank + Processed but NO BlockMeta must stay pending.
    {
        let td = TestDir::new("rw2-p0-02-none-no-meta");
        let producer = start_producer(
            &td,
            133,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let t0 = now_ns() + 50_000;

        producer
            .on_created_bank(101, 1010, Some(100), t0)
            .expect("cb L");
        producer
            .on_created_bank(102, 1020, Some(100), t0 + 100)
            .expect("cb W");
        producer
            .on_processed(102, 1020, Some(100), t0 + 200)
            .expect("proc W");
        producer
            .on_confirmed(102, 1020, None, t0 + 300)
            .expect("confirmed W None");
        producer.flush().expect("flush");

        let st_l = producer
            .query_bank_status((101, 1010))
            .expect("q L")
            .expect("ep");
        assert!(
            !st_l.target_retired,
            "Confirmed(None) without BlockMeta must never retire L from slot numbers alone"
        );
        assert_eq!(st_l.pending_count, 2);

        producer
            .tick_deadlines_at(t0 + 15_000_000_000)
            .expect("tick 15s");
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::CompletionTimeout.code());
    }

    // Subcase B: Confirmed(None) with contradictory CreatedBank vs BlockMeta parent_slot fails SourceConflict.
    {
        let td = TestDir::new("rw2-p0-02-none-contradict-parent");
        let producer = start_producer(
            &td,
            134,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("ep");
        let t0 = now_ns() + 50_000;

        producer
            .on_created_bank(101, 1010, Some(100), t0)
            .expect("cb L");
        producer
            .on_created_bank(102, 1020, Some(101), t0 + 100)
            .expect("cb W parent=101");
        producer
            .on_confirmed(102, 1020, None, t0 + 200)
            .expect("confirmed W None");
        producer
            .close_accounts(BankMeta {
                slot: 102,
                bank_id: 1020,
                parent_slot: 100, // contradicts CreatedBank parent=101
                last_blockhash: [0x22; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 300,
            })
            .expect("contradictory blockmeta");
        producer.flush().expect("flush");

        assert!(ep.is_revoked());
        assert_eq!(ep.fatal_reason(), Some(Invalidation::SourceConflict));
        assert_eq!(
            ep.fatal_trigger(),
            Some("confirmed_bank_parent_slot_conflict")
        );
    }

    // Subcase C: Confirmed(None) + BlockMeta(parent=100) validated, then late Processed(parent=101) contradicts -> SourceConflict.
    {
        let td = TestDir::new("rw2-p0-02-none-late-proc-contradict");
        let producer = start_producer(
            &td,
            135,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("ep");
        let t0 = now_ns() + 50_000;

        producer
            .on_confirmed(102, 1020, None, t0 + 100)
            .expect("confirmed W None");
        producer
            .close_accounts(BankMeta {
                slot: 102,
                bank_id: 1020,
                parent_slot: 100,
                last_blockhash: [0x22; 32],
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 200,
            })
            .expect("blockmeta W");
        producer.flush().expect("flush valid edge");
        assert!(!ep.is_revoked());

        producer
            .on_processed(102, 1020, Some(101), t0 + 300)
            .expect("late contradicting processed");
        producer.flush().expect("flush late proc");

        assert!(ep.is_revoked());
        assert_eq!(ep.fatal_reason(), Some(Invalidation::SourceConflict));
        assert_eq!(
            ep.fatal_trigger(),
            Some("confirmed_bank_parent_slot_conflict")
        );
    }

    // Subcase D: Confirmed(None) + BlockMeta with contradicting parent_last_blockhash fails ForkSuperseded.
    {
        let td = TestDir::new("rw2-p0-02-none-contradict-hash");
        let producer = start_producer(
            &td,
            136,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("ep");
        let t0 = now_ns() + 50_000;

        producer
            .on_confirmed(102, 1020, None, t0 + 100)
            .expect("confirmed W None");
        producer
            .close_accounts(BankMeta {
                slot: 102,
                bank_id: 1020,
                parent_slot: 100,
                last_blockhash: [0x22; 32],
                parent_last_blockhash: [0xee; 32], // contradicts published H100=[100u8; 32]
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 200,
            })
            .expect("wrong parent hash blockmeta");
        producer.flush().expect("flush");

        assert!(ep.is_revoked());
        assert_eq!(ep.fatal_reason(), Some(Invalidation::ForkSuperseded));
        assert_eq!(
            ep.fatal_trigger(),
            Some("confirmed_parent_hash_conflicts_with_published_slot")
        );
    }
}

#[test]
fn rw2_p0_02_l101_completes_before_w102_edge_provable_must_not_publish() {
    let td = TestDir::new("rw2-p0-02-l101-before-w102");
    let producer = start_producer(
        &td,
        137,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    producer.observe_callback(97);
    let manifest = standard_manifest();
    let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
    let ep = producer.active_epoch().expect("ep");
    let t0 = now_ns();

    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            42,
            true,
            9,
            &[0x00, 0x01, 0xfe],
            11,
            None,
        )],
        0,
        0,
        true,
        t0 + 10_000,
    );
    complete_bank_events(
        &producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 20_000,
    );

    // L=(101, 1010) completes BEFORE W=(102, 1020)'s Confirmed(None) edge is provable.
    complete_bank_events(
        &producer,
        101,
        1010,
        100,
        [0x11; 32],
        [100u8; 32],
        &[],
        0,
        0,
        false,
        t0 + 25_000,
    );
    let st_l_pre = producer
        .query_bank_status((101, 1010))
        .expect("q L pre")
        .expect("ep");
    assert!(st_l_pre.target_completed && !st_l_pre.target_retired);

    // W=(102, 1020) gets Confirmed(None) first (unprovable without BlockMeta), then BlockMeta
    // (still missing receipt, so W itself is not completed yet).
    producer
        .on_confirmed(102, 1020, None, t0 + 30_000)
        .expect("confirmed W None");
    let receipt_w = feed_bank_events_without_receipt(
        &producer,
        102,
        1020,
        100,
        [0x22; 32],
        [100u8; 32],
        &[],
        0,
        0,
        t0 + 31_000,
    );
    producer.flush().expect("flush proven W edge");

    let st_l_post = producer
        .query_bank_status((101, 1010))
        .expect("q L post")
        .expect("ep");
    assert!(
        st_l_post.target_retired && !st_l_post.target_completed,
        "L101 must be retired once W102's Confirmed(None) edge is proven via BlockMeta"
    );

    // Submit baselines and finish BootstrapRoot at H100 (gen 1) -> L101 must NOT publish as gen 2!
    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        98,
        98,
        98,
        0,
        &manifest[0..1],
        &[Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd]))],
    );
    let b1 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        1,
        99,
        99,
        98,
        1,
        &manifest[1..2],
        &[None],
    );
    let b2 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        2,
        99,
        99,
        98,
        2,
        &manifest[2..3],
        &[Some((SYSVAR_OWNER, 1, false, 0, clock_data(99)))],
    );
    producer.submit_baseline(b0).expect("b0");
    producer.submit_baseline(b1).expect("b1");
    producer.submit_baseline(b2).expect("b2");
    let id1 = producer.finish_baseline().expect("finish bootstrap gen 1");
    assert_eq!(id1.generation, 1);
    producer.flush().expect("flush after bootstrap");

    let snap1 = producer.control_snapshot().expect("ctrl 1");
    assert_eq!(snap1.state, Some(ControlState::Ready));
    assert_eq!(
        snap1.latest_generation, 1,
        "L101 must never be published after W102's Confirmed edge is proven"
    );

    // When W102 receives its receipt, W102 publishes as gen 2.
    producer.on_reconstructed(receipt_w).expect("receipt W");
    producer.flush().expect("flush W gen 2");
    let snap2 = producer.control_snapshot().expect("ctrl 2");
    assert_eq!(snap2.state, Some(ControlState::Ready));
    assert_eq!(snap2.latest_generation, 2);
    assert_eq!(
        read_generation_page(&producer, ep.coverage_epoch, 2)
            .bank()
            .slot,
        102
    );
}

#[test]
fn rw2_p1_01_cleared_keeps_ambiguous_child_for_late_replacement_and_times_out_if_unresolved() {
    // Subcase A: Cleared(101, 501) before replacement (101, 601) arrives must NOT retire an
    // ambiguous pending child (102, 602) that only has CreatedBank(parent=101); once replacement
    // (101, 601) arrives late, both (101, 601) and (102, 602) complete and publish cleanly.
    {
        let td = TestDir::new("rw2-p1-01-cleared-late-replacement");
        let producer = start_producer(
            &td,
            138,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("ep");
        let t0 = now_ns() + 50_000;

        let hash_501 = [0x51; 32];
        let hash_601 = [0x61; 32];
        let hash_602 = [0x62; 32];

        // Cleared candidate (101, 501) with hash_501 + its hash-proven child (102, 502).
        producer
            .on_created_bank(101, 501, Some(100), t0)
            .expect("cb 501");
        producer
            .close_accounts(BankMeta {
                slot: 101,
                bank_id: 501,
                parent_slot: 100,
                last_blockhash: hash_501,
                parent_last_blockhash: [100u8; 32],
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 10,
            })
            .expect("meta 501");
        producer
            .on_created_bank(102, 502, Some(101), t0 + 20)
            .expect("cb 502");
        producer
            .close_accounts(BankMeta {
                slot: 102,
                bank_id: 502,
                parent_slot: 101,
                last_blockhash: [0x52; 32],
                parent_last_blockhash: hash_501,
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 30,
            })
            .expect("meta 502");

        // Ambiguous pending child (102, 602): only CreatedBank(parent=101), NO BlockMeta yet.
        // Its real parent (101, 601) has NOT been observed yet!
        producer
            .on_created_bank(102, 602, Some(101), t0 + 40)
            .expect("cb 602");
        producer.flush().expect("flush before clear");

        // Clear (101, 501) while NO other bank at slot 101 is observed yet.
        producer.on_cleared_bank(101, 501).expect("clear 501");
        producer.flush().expect("flush clear");

        let st_501 = producer
            .query_bank_status((101, 501))
            .expect("q 501")
            .expect("ep");
        let st_502 = producer
            .query_bank_status((102, 502))
            .expect("q 502")
            .expect("ep");
        let st_602 = producer
            .query_bank_status((102, 602))
            .expect("q 602")
            .expect("ep");
        assert!(st_501.target_retired, "cleared bank 501 must retire");
        assert!(st_502.target_retired, "hash-proven child 502 must retire");
        assert!(
            !st_602.target_retired,
            "ambiguous child 602 without parent hash must NOT be retired before replacement arrives"
        );
        assert_eq!(st_602.pending_count, 1);

        // Now replacement (101, 601) arrives late and completes -> publishes as gen 2!
        complete_bank_events(
            &producer,
            101,
            601,
            100,
            hash_601,
            [100u8; 32],
            &[],
            0,
            0,
            false,
            t0 + 100,
        );
        // Now (102, 602) receives its remaining events referencing replacement hash_601 -> gen 3!
        feed_four_sysvars(&producer, 102, 602, t0 + 200);
        producer
            .close_accounts(BankMeta {
                slot: 102,
                bank_id: 602,
                parent_slot: 101,
                last_blockhash: hash_602,
                parent_last_blockhash: hash_601,
                executed_transaction_count: 0,
                entries_count: 0,
                callback_mono_ns: t0 + 210,
            })
            .expect("meta 602");
        producer
            .on_processed(102, 602, Some(101), t0 + 220)
            .expect("proc 602");
        producer
            .on_reconstructed(ReconstructionReceipt {
                slot: 102,
                bank_id: 602,
                parent_slot: 101,
                sysvar_mask: 0x0f,
                footer_required: false,
                footer_present: false,
                tx_count: 0,
                entry_count: 0,
                blockmeta_digest: hash_block_meta_fields(102, 602, 101, hash_602, hash_601, 0, 0),
                footer_digest: [0u8; 32],
            })
            .expect("receipt 602");
        producer.flush().expect("flush 602");

        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Ready));
        assert_eq!(snap.fatal_code, 0);
        assert_eq!(snap.latest_generation, 3);
        let gen2 = read_generation_page(&producer, ep.coverage_epoch, 2);
        let gen3 = read_generation_page(&producer, ep.coverage_epoch, 3);
        assert_eq!((gen2.bank().slot, gen2.bank().bank_id), (101, 601));
        assert_eq!((gen3.bank().slot, gen3.bank().bank_id), (102, 602));
        assert_eq!(gen3.bank().parent_bank_id, 601);
    }

    // Subcase B: Ambiguous child without replacement hits normal 15s CompletionTimeout.
    {
        let td = TestDir::new("rw2-p1-01-cleared-ambiguous-timeout");
        let producer = start_producer(
            &td,
            139,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let t0 = now_ns() + 50_000;

        producer
            .on_created_bank(101, 501, Some(100), t0)
            .expect("cb 501");
        producer
            .on_created_bank(102, 502, Some(101), t0 + 10)
            .expect("cb 502");
        producer.flush().expect("flush");

        producer.on_cleared_bank(101, 501).expect("clear 501");
        producer.flush().expect("flush clear");

        let st_502 = producer
            .query_bank_status((102, 502))
            .expect("q 502")
            .expect("ep");
        assert!(!st_502.target_retired && st_502.pending_count == 1);

        producer
            .tick_deadlines_at(t0 + 10 + 15_000_000_000)
            .expect("tick 15s");
        let snap = producer.control_snapshot().expect("ctrl");
        assert_eq!(snap.state, Some(ControlState::Invalid));
        assert_eq!(snap.fatal_code, Invalidation::CompletionTimeout.code());
    }
}

#[test]
fn rw2_p1_01_confirmed_to_rooted_then_contradictory_blockmeta_fails_closed() {
    // Case A: Confirmed(Some(100)) -> Rooted(None) promotes parent_slot=Some(100) into RootRecord,
    // then contradictory BlockMeta(parent_slot=101) arrives -> must fail closed (SourceConflict).
    for (tag, rooted_parent) in [
        ("rooted-explicit-parent", Some(100u64)),
        ("rooted-none-inherits-confirmed", None),
    ] {
        let td = TestDir::new(&format!("rw2-p1-01-conf-root-meta-{tag}"));
        let producer = start_producer(
            &td,
            140,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("ep");
        let t0 = now_ns() + 50_000;

        producer
            .on_confirmed(102, 1020, Some(100), t0)
            .expect("confirmed 102 parent=100");
        producer
            .on_rooted(102, 1020, rooted_parent, t0 + 100)
            .expect("rooted 102");
        producer.flush().expect("flush rooted");
        assert!(!ep.is_revoked());

        // Now deliver contradictory BlockMeta claiming parent_slot = 101 directly after
        // Confirmed -> Rooted promotion -> must fail closed deterministically with SourceConflict.
        let _ = producer.close_accounts(BankMeta {
            slot: 102,
            bank_id: 1020,
            parent_slot: 101,
            last_blockhash: [0x22; 32],
            parent_last_blockhash: [0x11; 32],
            executed_transaction_count: 0,
            entries_count: 0,
            callback_mono_ns: t0 + 220,
        });
        producer.flush().expect("flush contradictory blockmeta");

        assert!(
            ep.is_revoked(),
            "{tag}: Confirmed -> Rooted -> contradictory BlockMeta must fail closed"
        );
        assert_eq!(ep.fatal_reason(), Some(Invalidation::SourceConflict));
        assert_eq!(
            ep.fatal_trigger(),
            Some("rooted_parent_slot_mismatch_with_blockmeta")
        );
        assert_eq!(
            producer.control_snapshot().expect("ctrl").latest_generation,
            1
        );
    }
}

#[test]
fn rw2_p1_10_on_load_failure_cleans_up_socket_and_allows_retry_on_same_path() {
    let td = TestDir::new("rw2-p1-10-onload-fail");
    // Occupy an ephemeral localhost TCP port so GrpcService::create fails AFTER
    // PublicationProducer::start has already bound `td.sock_path` and spawned threads.
    let occupant = std::net::TcpListener::bind("127.0.0.1:0").expect("bind occupant tcp listener");
    let occupied_addr = occupant.local_addr().expect("occupant local_addr");

    let cfg_path = td.root.join("plugin-p1-10.json");
    let cfg_json = serde_json::json!({
        "libpath": "/unused.so",
        "grpc": {
            "address": occupied_addr.to_string(),
            "channel_capacity": "128"
        },
        "publication": {
            "enabled": true,
            "control_socket": td.sock_path.to_string_lossy(),
            "data_root": td.data_root().to_string_lossy(),
            "consumer_uid": current_euid(),
            "node_binding": {
                "genesis_hash": bs58::encode([0x09; 32]).into_string(),
                "validator_identity": bs58::encode([0x0a; 32]).into_string(),
                "validator_git": "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
                "build_manifest_hash": "0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d",
                "deployment_binding_hash": "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f"
            }
        }
    });
    fs::write(
        &cfg_path,
        serde_json::to_vec(&cfg_json).expect("serialize plugin config"),
    )
    .expect("write plugin config");
    let cfg_str = cfg_path.to_str().expect("utf8 cfg path");

    // 1. First on_load must fail because gRPC listen address is occupied.
    let mut plugin = Plugin::default();
    let err = plugin
        .on_load(cfg_str, false)
        .expect_err("on_load must fail when gRPC listen address is already occupied");
    assert!(
        plugin.publication().is_none(),
        "failed on_load must leave PluginInner uninstalled (err={err:?})"
    );
    assert!(
        !td.sock_path.exists(),
        "startup RAII guard must shut down producer and remove control socket on on_load failure"
    );

    // 2. Free the occupied address; a second on_load on the exact same control socket path must succeed.
    drop(occupant);
    plugin
        .on_load(cfg_str, false)
        .expect("second on_load on same socket path must succeed once gRPC address is freed");
    assert!(
        td.sock_path.exists(),
        "successful second on_load must bind control socket"
    );
    assert!(plugin.publication().is_some());

    // Verify the newly started IPC server responds cleanly to Hello.
    let mut client = IpcControlClient::connect(&td.sock_path, std::time::Duration::from_secs(2))
        .expect("connect ipc client");
    let (src, _limits) = client.hello().expect("ipc hello");
    assert_eq!(src.genesis_hash, [0x09; 32]);
    drop(client);

    plugin.on_unload();
    assert!(
        !td.sock_path.exists(),
        "on_unload must clean up control socket"
    );
}

#[test]
fn rw2_p1_10_dropping_producer_without_shutdown_breaks_ipc_cycle_and_cleans_socket() {
    let td = TestDir::new("rw2-p1-10-drop-cycle");
    let producer = start_producer(
        &td,
        141,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        true,
    );
    assert!(td.sock_path.exists());

    // Exercise an IPC client connection (and leave it open/idle) before dropping producer.
    let mut client = IpcControlClient::connect(&td.sock_path, std::time::Duration::from_secs(2))
        .expect("connect ipc");
    let (_src, _limits) = client.hello().expect("ipc hello");

    let weak = Arc::downgrade(&producer);
    drop(producer);

    assert!(
        weak.upgrade().is_none(),
        "dropping last Arc<PublicationProducer> must drop producer (no IPC reference cycle)"
    );
    assert!(
        !td.sock_path.exists(),
        "Drop of PublicationProducer must join IPC server and remove control socket"
    );
    drop(client);
}

#[rstest::rstest]
fn rw3_scratch_bootstrap_root_above_128mib_succeeds_and_above_derived_cap_fails() {
    // 1. BootstrapRoot with live_copies_bytes > 128 MiB (~140 MiB) and < derived hard-limit cap
    //    (421,005,312 B) must now succeed under Limits::hard_limits() + ExtraBudgetCaps::hard_caps().
    {
        let td = TestDir::new("rw3-scratch-above-128m-ok");
        let producer = start_producer(
            &td,
            142,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let acct_len: usize = 5 * 1024 * 1024; // 5 MiB x 4 = 20 MiB raw -> ~47 MiB file -> ~140 MiB live scratch
        let mut manifest = vec![ManifestEntry {
            key: CLOCK_SYSVAR_KEY,
            roles: 1,
            max_data_len: 64,
            presence_policy: PresencePolicy::MustPresent,
            source_class: SourceClass::ProgramAndRuntime,
        }];
        for idx in 0u8..4 {
            manifest.push(ManifestEntry {
                key: [0x10 + idx; 32],
                roles: 1,
                max_data_len: acct_len as u64,
                presence_policy: PresencePolicy::MustPresent,
                source_class: SourceClass::AmmState,
            });
        }
        sorted_manifest(&mut manifest);

        producer.observe_callback(97);
        let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
        let t0 = now_ns();
        complete_bank_events(
            &producer,
            98,
            98,
            97,
            [98u8; 32],
            [97u8; 32],
            &[],
            0,
            0,
            true,
            t0,
        );
        complete_bank_events(
            &producer,
            99,
            99,
            98,
            [99u8; 32],
            [98u8; 32],
            &[],
            0,
            0,
            true,
            t0 + 5_000,
        );

        let payload = vec![0x3cu8; acct_len];
        for (i, entry) in manifest.iter().enumerate() {
            let val = if entry.key == CLOCK_SYSVAR_KEY {
                Some((SYSVAR_OWNER, 1, false, 0, clock_data(99)))
            } else {
                Some(([0x22; 32], 500, false, 1, payload.clone()))
            };
            let batch = make_rpc_baseline_batch(
                ack.coverage.ack_digest,
                i as u64,
                99,
                99,
                98,
                i as u32,
                std::slice::from_ref(entry),
                &[val],
            );
            producer
                .submit_baseline(batch)
                .expect("submit baseline batch");
        }

        let active = producer.active_epoch().expect("active epoch");
        assert_eq!(
            active.budgets.publisher_scratch_bytes.limit(),
            yellowstone_grpc_geyser::publication::budget::derived_publisher_scratch_bytes(
                Limits::hard_limits().publication_file_bytes,
                Limits::hard_limits().manifest_keys,
            )
        );
        assert_eq!(active.budgets.publisher_scratch_bytes.limit(), 421_005_312);
        producer
            .finish_baseline()
            .expect("BootstrapRoot with ~140 MiB live scratch must succeed under derived cap");
        assert_eq!(
            producer.control_snapshot().expect("ctrl").latest_generation,
            1
        );
        assert_eq!(
            active.budgets.publisher_scratch_bytes.used(),
            0,
            "scratch budget must refund cleanly after BootstrapRoot"
        );
    }

    // 2. BootstrapRoot whose live_copies_bytes exceeds the per-epoch derived cap must still fail
    //    closed with ResourceLimit and first-cause trigger `bootstrap_scratch_budget_exhausted`.
    {
        let td = TestDir::new("rw3-scratch-above-derived-fail");
        let mut small_limits = Limits::hard_limits();
        small_limits.publication_file_bytes = 4 * 1024 * 1024; // 4 MiB -> derived cap = 29,365,248 B
        small_limits.manifest_keys = 8;

        let producer = start_producer(
            &td,
            143,
            Limits::hard_limits(),
            ExtraBudgetCaps::hard_caps(),
            ProducerTimingConfig::default(),
            false,
        );
        let acct_len: usize = 3 * 1024 * 1024; // 3 MiB x 2 = 6 MiB raw -> ~14 MiB file -> ~42 MiB live > 29.36 MiB
        let mut manifest = vec![
            ManifestEntry {
                key: CLOCK_SYSVAR_KEY,
                roles: 1,
                max_data_len: 64,
                presence_policy: PresencePolicy::MustPresent,
                source_class: SourceClass::ProgramAndRuntime,
            },
            ManifestEntry {
                key: [0x20; 32],
                roles: 1,
                max_data_len: acct_len as u64,
                presence_policy: PresencePolicy::MustPresent,
                source_class: SourceClass::AmmState,
            },
            ManifestEntry {
                key: [0x21; 32],
                roles: 1,
                max_data_len: acct_len as u64,
                presence_policy: PresencePolicy::MustPresent,
                source_class: SourceClass::AmmState,
            },
        ];
        sorted_manifest(&mut manifest);

        producer.observe_callback(97);
        let ack = register_epoch(&producer, manifest.clone(), 0, small_limits);
        let t0 = now_ns();
        complete_bank_events(
            &producer,
            98,
            98,
            97,
            [98u8; 32],
            [97u8; 32],
            &[],
            0,
            0,
            true,
            t0,
        );
        complete_bank_events(
            &producer,
            99,
            99,
            98,
            [99u8; 32],
            [98u8; 32],
            &[],
            0,
            0,
            true,
            t0 + 5_000,
        );

        let payload = vec![0x4du8; acct_len];
        for (i, entry) in manifest.iter().enumerate() {
            let val = if entry.key == CLOCK_SYSVAR_KEY {
                Some((SYSVAR_OWNER, 1, false, 0, clock_data(99)))
            } else {
                Some(([0x22; 32], 500, false, 1, payload.clone()))
            };
            let batch = make_rpc_baseline_batch(
                ack.coverage.ack_digest,
                i as u64,
                99,
                99,
                98,
                i as u32,
                std::slice::from_ref(entry),
                &[val],
            );
            producer
                .submit_baseline(batch)
                .expect("single 3 MiB batch decode scratch fits 29.36 MiB derived cap");
        }

        let active = producer.active_epoch().expect("active epoch");
        assert_eq!(
            active.budgets.publisher_scratch_bytes.limit(),
            yellowstone_grpc_geyser::publication::budget::derived_publisher_scratch_bytes(
                small_limits.publication_file_bytes,
                small_limits.manifest_keys,
            )
        );
        assert_eq!(active.budgets.publisher_scratch_bytes.limit(), 29_365_248);
        let err = producer
            .finish_baseline()
            .expect_err("BootstrapRoot exceeding derived scratch cap must fail closed");
        assert!(matches!(
            err,
            PublicationError::ResourceLimit { .. }
                | PublicationError::Revoked {
                    reason: Invalidation::ResourceLimit,
                    ..
                }
        ));
        assert_eq!(active.fatal_reason(), Some(Invalidation::ResourceLimit));
        assert_eq!(
            active.fatal_trigger(),
            Some("bootstrap_scratch_budget_exhausted")
        );
        assert_eq!(
            producer.control_snapshot().expect("ctrl").fatal_code,
            Invalidation::ResourceLimit.code()
        );
    }
}

#[cfg(feature = "lsb-test-hooks")]
#[rstest::rstest]
#[case::dead_child(P001DescendantCase::DeadChild)]
#[case::dead_ancestor(P001DescendantCase::DeadAncestor)]
#[case::cleared_child(P001DescendantCase::ClearedChild)]
#[case::unrelated_slot_retry(P001DescendantCase::UnrelatedSlotRetry)]
fn rev_rw3_final_commit_revocation_descendant(#[case] case: P001DescendantCase) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let tag = format!("rev-rw3-n0-01-desc-{case:?}");
    let td = TestDir::new(&tag);
    let producer = start_producer(
        &td,
        144,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
    let ep = producer.active_epoch().expect("active epoch");
    let src_digest = producer.registry().source_digest();

    let (entered_tx, entered_rx) = crossbeam_channel::bounded::<(u64, bool)>(4);
    let (resume_tx, resume_rx) = crossbeam_channel::bounded::<()>(4);
    let hook_hits = Arc::new(AtomicUsize::new(0));
    let hook_hits_cl = Arc::clone(&hook_hits);

    // Deterministic barrier AFTER check_publish_preconditions's final two atomic reads and
    // BEFORE the single commit-point CAS + control.publish_generation (pins.lock() is held).
    producer.set_post_check_pre_commit_hook_for_test(Some(Arc::new(move |gen_num, is_bootstrap| {
        let hit = hook_hits_cl.fetch_add(1, Ordering::SeqCst);
        if hit == 0 {
            entered_tx
                .send((gen_num, is_bootstrap))
                .expect("send entered");
            resume_rx.recv().expect("recv resume");
        }
    })));

    let t0 = now_ns() + 30_000;
    let receipt = feed_bank_events_without_receipt(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            55,
            true,
            9,
            &[0xaa, 0xbb, 0xcc],
            21,
            None,
        )],
        0,
        0,
        t0,
    );
    producer
        .on_reconstructed(receipt)
        .expect("on_reconstructed 101");

    let (paused_gen, is_bootstrap) = entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker must hit post-check pre-commit barrier for gen 2");
    assert_eq!(paused_gen, 2);
    assert!(!is_bootstrap);

    // Control region must NOT have exposed gen 2 yet.
    assert_eq!(
        producer
            .control_snapshot()
            .expect("ctrl")
            .latest_generation,
        1
    );

    // Inject revocation while worker holds `pins.lock()` — proves callback is non-blocking.
    match case {
        P001DescendantCase::DeadChild => {
            producer.on_dead_slot(101).expect("inject Dead(101)");
        }
        P001DescendantCase::DeadAncestor => {
            producer.on_dead_slot(100).expect("inject Dead(100)");
        }
        P001DescendantCase::ClearedChild => {
            producer
                .on_cleared_bank(101, 101)
                .expect("inject Cleared(101, 101)");
        }
        P001DescendantCase::UnrelatedSlotRetry => {
            producer
                .on_dead_slot(200)
                .expect("inject unrelated Dead(200)");
        }
    }

    // Spawn a racing Pin attempt while worker holds `pins.lock()`.
    let ep_pin = Arc::clone(&ep);
    let pin_handle = std::thread::spawn(move || ep_pin.pin_generation(77, &src_digest, 2, &[0u8; 32]));

    resume_tx
        .send(())
        .expect("release post-check pre-commit barrier");
    let racing_pin_res = pin_handle.join().expect("join racing pin");
    producer.flush().expect("flush after barrier");

    let snap = producer.control_snapshot().expect("ctrl snapshot");
    match case {
        P001DescendantCase::DeadAncestor => {
            assert!(
                racing_pin_res.is_err(),
                "Dead(100): racing pin_generation(2) must never succeed"
            );
            assert_eq!(
                snap.latest_generation, 1,
                "Dead(100): gen 2 must NEVER be published when revocation lands after final check"
            );
            assert!(!ep.generation_path(2).exists());
            assert!(ep.pin_generation(77, &src_digest, 2, &[0u8; 32]).is_err());
            assert_eq!(snap.state, Some(ControlState::Invalid));
            assert_eq!(snap.fatal_code, Invalidation::DeadFork.code());
            assert_eq!(hook_hits.load(Ordering::SeqCst), 1);
        }
        P001DescendantCase::DeadChild | P001DescendantCase::ClearedChild => {
            assert!(
                racing_pin_res.is_err(),
                "{case:?}: racing pin_generation(2) must never succeed"
            );
            assert_eq!(
                snap.latest_generation, 1,
                "{case:?}: gen 2 must NEVER be published when revocation lands after final check"
            );
            assert!(!ep.generation_path(2).exists());
            assert!(ep.pin_generation(77, &src_digest, 2, &[0u8; 32]).is_err());
            assert_eq!(snap.state, Some(ControlState::Ready));
            assert_eq!(snap.fatal_code, 0);
            let st = producer
                .query_bank_status((101, 101))
                .expect("query 101")
                .expect("epoch");
            assert!(st.target_retired && !st.target_completed);
            assert_eq!(hook_hits.load(Ordering::SeqCst), 1);
        }
        P001DescendantCase::UnrelatedSlotRetry => {
            assert_eq!(snap.state, Some(ControlState::Ready));
            assert_eq!(snap.fatal_code, 0);
            assert_eq!(snap.latest_generation, 2);
            assert_eq!(hook_hits.load(Ordering::SeqCst), 2);
            if let Ok(pin) = racing_pin_res {
                ep.release_pin(77, pin.pin_id).expect("release racing pin");
            }
            let pin = ep
                .pin_generation(77, &src_digest, 2, &[0u8; 32])
                .expect("pin gen 2 after retry");
            assert_eq!(pin.generation, 2);
            ep.release_pin(77, pin.pin_id).expect("release pin");
        }
    }
}

#[cfg(feature = "lsb-test-hooks")]
#[rstest::rstest]
#[case::dead_anchor(P001BootstrapCase::DeadAnchor)]
#[case::dead_ancestor(P001BootstrapCase::DeadAncestor)]
#[case::cleared_anchor(P001BootstrapCase::ClearedAnchor)]
#[case::unrelated_cleared_retry(P001BootstrapCase::UnrelatedClearedRetry)]
fn rev_rw3_final_commit_revocation_bootstrap(#[case] case: P001BootstrapCase) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let tag = format!("rev-rw3-n0-01-boot-{case:?}");
    let td = TestDir::new(&tag);
    let producer = start_producer(
        &td,
        145,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    producer.observe_callback(97);
    let manifest = standard_manifest();
    let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
    let ep = producer.active_epoch().expect("active epoch");
    let src_digest = producer.registry().source_digest();
    let t0 = now_ns();

    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            42,
            true,
            9,
            &[0x00, 0x01, 0xfe],
            11,
            None,
        )],
        0,
        0,
        true,
        t0 + 10_000,
    );
    complete_bank_events(
        &producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 20_000,
    );
    if matches!(case, P001BootstrapCase::UnrelatedClearedRetry) {
        producer
            .on_created_bank(150, 1500, Some(100), t0 + 25_000)
            .expect("created 150");
        producer.flush().expect("flush 150");
    }

    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        98,
        98,
        98,
        0,
        &manifest[0..1],
        &[Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd]))],
    );
    let b1 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        1,
        99,
        99,
        98,
        1,
        &manifest[1..2],
        &[None],
    );
    let b2 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        2,
        100,
        100,
        98,
        2,
        &manifest[2..3],
        &[Some((SYSVAR_OWNER, 1, false, 0, clock_data(100)))],
    );
    producer.submit_baseline(b0).expect("submit b0");
    producer.submit_baseline(b1).expect("submit b1");
    producer.submit_baseline(b2).expect("submit b2");

    let (entered_tx, entered_rx) = crossbeam_channel::bounded::<(u64, bool)>(4);
    let (resume_tx, resume_rx) = crossbeam_channel::bounded::<()>(4);
    let hook_hits = Arc::new(AtomicUsize::new(0));
    let hook_hits_cl = Arc::clone(&hook_hits);

    producer.set_post_check_pre_commit_hook_for_test(Some(Arc::new(move |gen_num, is_bootstrap| {
        let hit = hook_hits_cl.fetch_add(1, Ordering::SeqCst);
        if hit == 0 {
            entered_tx
                .send((gen_num, is_bootstrap))
                .expect("send entered");
            resume_rx.recv().expect("recv resume");
        }
    })));

    let prod_bg = Arc::clone(&producer);
    let finish_handle = std::thread::spawn(move || prod_bg.finish_baseline());

    let (paused_gen, is_bootstrap) = entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker must hit post-check pre-commit barrier for BootstrapRoot gen 1");
    assert_eq!(paused_gen, 1);
    assert!(is_bootstrap);

    // Before commit CAS: latest_generation must be 0 and Ready must not be set.
    let mid_snap = producer.control_snapshot().expect("mid ctrl");
    assert_eq!(mid_snap.latest_generation, 0);
    assert_eq!(mid_snap.state, Some(ControlState::CatchingUp));
    assert!(!ep.is_ready());
    assert!(!ep.is_owner_ready_approved());

    match case {
        P001BootstrapCase::DeadAnchor => {
            producer.on_dead_slot(100).expect("inject Dead(100)");
        }
        P001BootstrapCase::DeadAncestor => {
            producer.on_dead_slot(98).expect("inject Dead(98)");
        }
        P001BootstrapCase::ClearedAnchor => {
            producer
                .on_cleared_bank(100, 100)
                .expect("inject Cleared(100, 100)");
        }
        P001BootstrapCase::UnrelatedClearedRetry => {
            producer
                .on_cleared_bank(150, 1500)
                .expect("inject unrelated Cleared(150, 1500)");
        }
    }

    let ep_pin = Arc::clone(&ep);
    let pin_handle = std::thread::spawn(move || ep_pin.pin_generation(78, &src_digest, 1, &[0u8; 32]));

    resume_tx.send(()).expect("release barrier");
    let finish_res = finish_handle.join().expect("join finish_baseline");
    let racing_pin_res = pin_handle.join().expect("join racing pin");
    producer.flush().expect("flush after bootstrap barrier");

    let snap = producer.control_snapshot().expect("ctrl snapshot");
    match case {
        P001BootstrapCase::DeadAnchor | P001BootstrapCase::DeadAncestor => {
            assert!(finish_res.is_err(), "{case:?}: finish_baseline must fail");
            assert!(racing_pin_res.is_err(), "{case:?}: racing pin must fail");
            assert_eq!(snap.latest_generation, 0, "{case:?}: gen 1 must NEVER publish");
            assert!(!ep.is_ready(), "{case:?}: Ready must NEVER be exposed");
            assert!(!ep.is_owner_ready_approved());
            assert!(!ep.generation_path(1).exists());
            assert!(ep.pin_generation(78, &src_digest, 1, &[0u8; 32]).is_err());
            assert_eq!(snap.state, Some(ControlState::Invalid));
            assert_eq!(snap.fatal_code, Invalidation::DeadFork.code());
            assert_eq!(hook_hits.load(Ordering::SeqCst), 1);
        }
        P001BootstrapCase::ClearedAnchor => {
            assert!(finish_res.is_err(), "ClearedAnchor: finish_baseline must fail");
            assert!(racing_pin_res.is_err(), "ClearedAnchor: racing pin must fail");
            assert_eq!(snap.latest_generation, 0, "ClearedAnchor: gen 1 must NEVER publish");
            assert!(!ep.is_ready(), "ClearedAnchor: Ready must NEVER be exposed");
            assert!(!ep.is_owner_ready_approved());
            assert!(!ep.generation_path(1).exists());
            assert!(ep.pin_generation(78, &src_digest, 1, &[0u8; 32]).is_err());
            assert_eq!(snap.state, Some(ControlState::Invalid));
            assert_eq!(snap.fatal_code, Invalidation::ClearedBank.code());
            assert_eq!(hook_hits.load(Ordering::SeqCst), 1);
        }
        P001BootstrapCase::UnrelatedClearedRetry => {
            let id = finish_res.expect("unrelated cleared must retry and succeed");
            assert_eq!(id.generation, 1);
            assert_eq!(snap.state, Some(ControlState::Ready));
            assert_eq!(snap.fatal_code, 0);
            assert_eq!(snap.latest_generation, 1);
            assert_eq!(hook_hits.load(Ordering::SeqCst), 2);
            if let Ok(pin) = racing_pin_res {
                ep.release_pin(78, pin.pin_id).expect("release racing pin");
            }
            let pin = ep
                .pin_generation(78, &src_digest, 1, &[0u8; 32])
                .expect("pin gen 1 after retry");
            assert_eq!(pin.generation, 1);
            ep.release_pin(78, pin.pin_id).expect("release pin");
        }
    }
}

#[cfg(feature = "lsb-test-hooks")]
#[rstest::rstest]
#[case::descendant(false)]
#[case::bootstrap(true)]
fn rev_rw3_final_commit_revocation_during_committing_unpinnable(#[case] is_bootstrap_case: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let tag = format!("rev-rw3-n0-01-during-commit-{is_bootstrap_case}");
    let td = TestDir::new(&tag);
    let producer = start_producer(
        &td,
        146,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let src_digest = producer.registry().source_digest();
    let (entered_tx, entered_rx) = crossbeam_channel::bounded::<(u64, bool)>(4);
    let (resume_tx, resume_rx) = crossbeam_channel::bounded::<()>(4);
    let hook_hits = Arc::new(AtomicUsize::new(0));
    let hook_hits_cl = Arc::clone(&hook_hits);

    let (ep, target_gen, finish_handle) = if is_bootstrap_case {
        producer.observe_callback(97);
        let manifest = standard_manifest();
        let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
        let ep = producer.active_epoch().expect("active epoch");
        let t0 = now_ns();
        complete_bank_events(
            &producer,
            98,
            98,
            97,
            [98u8; 32],
            [97u8; 32],
            &[],
            0,
            0,
            true,
            t0,
        );
        complete_bank_events(
            &producer,
            99,
            99,
            98,
            [99u8; 32],
            [98u8; 32],
            &[],
            0,
            0,
            true,
            t0 + 10_000,
        );
        let b0 = make_rpc_baseline_batch(
            ack.coverage.ack_digest,
            0,
            99,
            99,
            98,
            0,
            &manifest,
            &[
                Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd])),
                None,
                Some((SYSVAR_OWNER, 1, false, 0, clock_data(99))),
            ],
        );
        producer.submit_baseline(b0).expect("submit b0");

        producer.set_during_commit_hook_for_test(Some(Arc::new(move |gen_num, is_boot| {
            if hook_hits_cl.fetch_add(1, Ordering::SeqCst) == 0 {
                entered_tx.send((gen_num, is_boot)).expect("send entered");
                resume_rx.recv().expect("recv resume");
            }
        })));
        let prod_bg = Arc::clone(&producer);
        let handle = std::thread::spawn(move || prod_bg.finish_baseline());
        (ep, 1u64, Some(handle))
    } else {
        let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
        let ep = producer.active_epoch().expect("active epoch");
        producer.set_during_commit_hook_for_test(Some(Arc::new(move |gen_num, is_boot| {
            if hook_hits_cl.fetch_add(1, Ordering::SeqCst) == 0 {
                entered_tx.send((gen_num, is_boot)).expect("send entered");
                resume_rx.recv().expect("recv resume");
            }
        })));
        let t0 = now_ns() + 30_000;
        let receipt = feed_bank_events_without_receipt(
            &producer,
            101,
            101,
            100,
            [101u8; 32],
            [100u8; 32],
            &[(
                [0x01; 32],
                [0x02; 32],
                55,
                true,
                9,
                &[0xaa, 0xbb, 0xcc],
                21,
                None,
            )],
            0,
            0,
            t0,
        );
        producer
            .on_reconstructed(receipt)
            .expect("on_reconstructed 101");
        (ep, 2u64, None)
    };

    let (paused_gen, is_boot) = entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker must enter COMMITTING hook");
    assert_eq!(paused_gen, target_gen);
    assert_eq!(is_boot, is_bootstrap_case);

    // Inject revocation while COMMITTING is set and `pins.lock()` is held.
    producer
        .on_dead_slot(if is_bootstrap_case { 99 } else { 101 })
        .expect("non-blocking revocation during COMMITTING");

    // Racing reader tries to Pin the generation whose `latest_generation` was just stored.
    let ep_pin = Arc::clone(&ep);
    let pin_handle =
        std::thread::spawn(move || ep_pin.pin_generation(79, &src_digest, target_gen, &[0u8; 32]));

    resume_tx.send(()).expect("release COMMITTING barrier");
    if let Some(h) = finish_handle {
        assert!(
            h.join().expect("join finish").is_err(),
            "bootstrap revoked during COMMITTING must fail"
        );
    }
    let pin_res = pin_handle.join().expect("join racing pin");
    assert!(
        matches!(pin_res, Err(PublicationError::Revoked { .. })),
        "racing Pin must be rejected with Revoked when revocation lands during COMMITTING, got {pin_res:?}"
    );
    producer.flush().expect("flush");
    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(snap.state, Some(ControlState::Invalid));
    assert!(!ep.generation_path(target_gen).exists());
    assert!(ep
        .pin_generation(79, &src_digest, target_gen, &[0u8; 32])
        .is_err());
}

#[cfg(feature = "lsb-test-hooks")]
#[rstest::rstest]
fn rev_rw3_continuous_revocation_progress() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use yellowstone_grpc_geyser::publication::producer::MAX_REVOCATION_PUBLISH_RETRIES;

    let td = TestDir::new("rev-rw3-continuous-revocation-progress");
    let producer = start_producer(
        &td,
        147,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    producer.observe_callback(97);
    let manifest = standard_manifest();
    let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
    let ep = producer.active_epoch().expect("active epoch");
    let src_digest = producer.registry().source_digest();
    let t0 = now_ns();

    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 10_000,
    );
    complete_bank_events(
        &producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 20_000,
    );
    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        100,
        100,
        98,
        0,
        &manifest,
        &[
            Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd])),
            None,
            Some((SYSVAR_OWNER, 1, false, 0, clock_data(100))),
        ],
    );
    producer.submit_baseline(b0).expect("submit b0");

    // Part 1: Continuous unrelated revocations during BootstrapRoot must hit retry bound and
    // return non-fatal NotReady without livelocking.
    let storm_active = Arc::new(AtomicBool::new(true));
    let storm_hits = Arc::new(AtomicUsize::new(0));
    let prod_hook = Arc::clone(&producer);
    let storm_active_cl = Arc::clone(&storm_active);
    let storm_hits_cl = Arc::clone(&storm_hits);
    producer.set_post_check_pre_commit_hook_for_test(Some(Arc::new(move |_gen, _is_boot| {
        if storm_active_cl.load(Ordering::Acquire) {
            let n = storm_hits_cl.fetch_add(1, Ordering::SeqCst) as u64;
            let _ = prod_hook.on_cleared_bank(200 + n, 2000 + n);
        }
    })));

    let err = producer
        .finish_baseline()
        .expect_err("continuous revocation storm must hit bounded retry and return NotReady");
    assert!(
        matches!(err, PublicationError::NotReady { .. }),
        "expected non-fatal NotReady on retry bound, got {err:?}"
    );
    assert_eq!(
        storm_hits.load(Ordering::SeqCst),
        MAX_REVOCATION_PUBLISH_RETRIES,
        "bootstrap must stop at exactly MAX_REVOCATION_PUBLISH_RETRIES attempts"
    );
    assert!(!ep.is_revoked(), "bounded retry must remain non-fatal");
    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        0
    );

    // Stop the storm: subsequent finish_baseline makes forward progress and publishes gen 1.
    storm_active.store(false, Ordering::Release);
    let boot_id = producer
        .finish_baseline()
        .expect("finish_baseline must succeed once storm stops");
    assert_eq!(boot_id.generation, 1);

    // Part 2: Continuous unrelated revocations during Descendant publish must yield back to the
    // worker command loop within MAX_REVOCATION_PUBLISH_RETRIES (no livelock, worker responsive).
    storm_hits.store(0, Ordering::SeqCst);
    storm_active.store(true, Ordering::Release);
    let receipt = feed_bank_events_without_receipt(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[(
            [0x01; 32],
            [0x02; 32],
            55,
            true,
            9,
            &[0xaa, 0xbb, 0xcc],
            21,
            None,
        )],
        0,
        0,
        t0 + 40_000,
    );
    producer
        .on_reconstructed(receipt)
        .expect("on_reconstructed 101");

    // Flush returns promptly instead of livelocking under the continuous revocation storm.
    producer
        .flush()
        .expect("worker must yield cleanly to command loop under continuous revocations");
    let desc_hits = storm_hits.load(Ordering::SeqCst);
    assert!(
        (MAX_REVOCATION_PUBLISH_RETRIES..=MAX_REVOCATION_PUBLISH_RETRIES * 3).contains(&desc_hits),
        "descendant retry must be bounded per turn (observed {desc_hits})"
    );
    assert!(!ep.is_revoked(), "epoch must stay Ready");
    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        1
    );

    // Worker remains responsive to commands while storm is active; stopping the storm lets gen 2 publish.
    storm_active.store(false, Ordering::Release);
    producer.flush().expect("flush after storm stops");
    assert_eq!(
        producer.control_snapshot().expect("ctrl").latest_generation,
        2
    );
    let pin = ep
        .pin_generation(80, &src_digest, 2, &[0u8; 32])
        .expect("pin gen 2 after storm subsides");
    ep.release_pin(80, pin.pin_id).expect("release pin");
}

#[derive(Debug, Clone, Copy)]
enum N002HigherSiblingCase {
    X103CompletesFirst,
    X103NeverCompletesWithBlockMeta,
    X103NeverCompletesCreatedOnly,
    X103ArrivesAfterW102,
    W102PromotedToRooted,
    W102DirectRootedNoConfirmed,
    ReverseOrderX103PendingBeforeW102,
    ReverseOrderX103PublishedBeforeW102ForkSuperseded,
    ContradictorySecondConfirmedChildForkUnproven,
}

#[rstest::rstest]
#[case::x103_completes_first(N002HigherSiblingCase::X103CompletesFirst)]
#[case::x103_never_completes_blockmeta(N002HigherSiblingCase::X103NeverCompletesWithBlockMeta)]
#[case::x103_never_completes_created_only(N002HigherSiblingCase::X103NeverCompletesCreatedOnly)]
#[case::x103_arrives_after_w102(N002HigherSiblingCase::X103ArrivesAfterW102)]
#[case::w102_promoted_to_rooted(N002HigherSiblingCase::W102PromotedToRooted)]
#[case::w102_direct_rooted(N002HigherSiblingCase::W102DirectRootedNoConfirmed)]
#[case::reverse_x103_pending(N002HigherSiblingCase::ReverseOrderX103PendingBeforeW102)]
#[case::reverse_x103_published_superseded(
    N002HigherSiblingCase::ReverseOrderX103PublishedBeforeW102ForkSuperseded
)]
#[case::contradictory_two_confirmed_children(
    N002HigherSiblingCase::ContradictorySecondConfirmedChildForkUnproven
)]
fn rev_rw3_confirmed_excludes_higher_sibling(#[case] case: N002HigherSiblingCase) {
    let tag = format!("rev-rw3-n0-02-{case:?}");
    let td = TestDir::new(&tag);
    let timing = ProducerTimingConfig {
        completion_deadline_ns: 15_000_000_000,
        fence_drain_deadline_ns: 1_000_000_000,
        ..ProducerTimingConfig::default()
    };
    let producer = start_producer(
        &td,
        148,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        timing,
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
    let ep = producer.active_epoch().expect("active epoch");
    let t0 = now_ns() + 30_000;

    match case {
        N002HigherSiblingCase::X103CompletesFirst => {
            // W102 gets Confirmed(None) + BlockMeta proving H100->W102, but still lacks receipt.
            producer
                .on_confirmed(102, 1020, None, t0)
                .expect("confirmed W102");
            let receipt_w = feed_bank_events_without_receipt(
                &producer,
                102,
                1020,
                100,
                [0x22; 32],
                [100u8; 32],
                &[],
                0,
                0,
                t0 + 1_000,
            );
            producer.flush().expect("flush W102 edge");

            // Higher-slot sibling X103 (same parent H100) completes FIRST.
            complete_bank_events(
                &producer,
                103,
                1030,
                100,
                [0x33; 32],
                [100u8; 32],
                &[(
                    [0x01; 32],
                    [0x02; 32],
                    88,
                    true,
                    9,
                    &[0xde, 0xad],
                    31,
                    None,
                )],
                0,
                0,
                false,
                t0 + 2_000,
            );
            producer.flush().expect("flush X103");

            // X103 must NEVER be published and must be retired.
            let snap = producer.control_snapshot().expect("ctrl");
            assert_eq!(snap.state, Some(ControlState::Ready));
            assert_eq!(
                snap.latest_generation, 1,
                "higher-slot sibling X103 must NEVER be published when H100->W102 is Confirmed"
            );
            let st_x = producer
                .query_bank_status((103, 1030))
                .expect("query X103")
                .expect("ep");
            assert!(st_x.target_retired && !st_x.target_completed);

            // W102 completes later and publishes cleanly as gen 2.
            producer
                .on_reconstructed(receipt_w)
                .expect("reconstructed W102");
            producer.flush().expect("flush W102 publish");
            let snap2 = producer.control_snapshot().expect("ctrl2");
            assert_eq!(snap2.state, Some(ControlState::Ready));
            assert_eq!(snap2.latest_generation, 2);
            let page2 = read_generation_page(&producer, ep.coverage_epoch, 2);
            assert_eq!(page2.bank().slot, 102);
            assert_eq!(page2.bank().bank_id, 1020);
        }

        N002HigherSiblingCase::X103NeverCompletesWithBlockMeta
        | N002HigherSiblingCase::X103NeverCompletesCreatedOnly => {
            producer
                .on_confirmed(102, 1020, None, t0)
                .expect("confirmed W102");
            let receipt_w = feed_bank_events_without_receipt(
                &producer,
                102,
                1020,
                100,
                [0x22; 32],
                [100u8; 32],
                &[],
                0,
                0,
                t0 + 1_000,
            );
            producer.flush().expect("flush W102 edge");

            if matches!(case, N002HigherSiblingCase::X103NeverCompletesWithBlockMeta) {
                let _unused_receipt_x = feed_bank_events_without_receipt(
                    &producer,
                    103,
                    1030,
                    100,
                    [0x33; 32],
                    [100u8; 32],
                    &[],
                    0,
                    0,
                    t0 + 2_000,
                );
            } else {
                producer
                    .on_created_bank(103, 1030, Some(100), t0 + 2_000)
                    .expect("created X103");
            }
            producer.flush().expect("flush incomplete X103");

            // X103 must be retired immediately (not left pending to time out).
            let st_x = producer
                .query_bank_status((103, 1030))
                .expect("query X103")
                .expect("ep");
            assert!(st_x.target_retired && !st_x.target_completed);

            // Finish W102 so only X103 could have timed out.
            producer
                .on_reconstructed(receipt_w)
                .expect("reconstructed W102");
            producer.flush().expect("flush W102");
            assert_eq!(
                producer.control_snapshot().expect("ctrl").latest_generation,
                2
            );

            // Advance clock past the 15s deadline -> NO CompletionTimeout!
            producer
                .tick_deadlines_at(t0 + 20_000_000_000)
                .expect("tick past 15s deadline");
            let snap = producer.control_snapshot().expect("ctrl after deadline");
            assert_eq!(
                snap.state,
                Some(ControlState::Ready),
                "excluded pending X103 must be retired and must NOT trigger CompletionTimeout"
            );
            assert_eq!(snap.fatal_code, 0);
        }

        N002HigherSiblingCase::X103ArrivesAfterW102 => {
            // W102 completes, gets Confirmed(None), and publishes as gen 2 first.
            producer
                .on_confirmed(102, 1020, None, t0)
                .expect("confirmed W102");
            complete_bank_events(
                &producer,
                102,
                1020,
                100,
                [0x22; 32],
                [100u8; 32],
                &[],
                0,
                0,
                false,
                t0 + 1_000,
            );
            producer.flush().expect("flush W102");
            assert_eq!(
                producer.control_snapshot().expect("ctrl").latest_generation,
                2
            );

            // Late higher-slot sibling X103 arrives after W102.
            complete_bank_events(
                &producer,
                103,
                1030,
                100,
                [0x33; 32],
                [100u8; 32],
                &[],
                0,
                0,
                false,
                t0 + 5_000,
            );
            producer.flush().expect("flush late X103");

            let st_x = producer
                .query_bank_status((103, 1030))
                .expect("query X103")
                .expect("ep");
            assert!(st_x.target_retired && !st_x.target_completed);
            producer
                .tick_deadlines_at(t0 + 20_000_000_000)
                .expect("tick past deadline");
            let snap = producer.control_snapshot().expect("ctrl after X103");
            assert_eq!(snap.state, Some(ControlState::Ready));
            assert_eq!(snap.latest_generation, 2);
            assert_eq!(snap.fatal_code, 0);
        }

        N002HigherSiblingCase::W102PromotedToRooted
        | N002HigherSiblingCase::W102DirectRootedNoConfirmed => {
            if matches!(case, N002HigherSiblingCase::W102PromotedToRooted) {
                producer
                    .on_confirmed(102, 1020, None, t0)
                    .expect("confirmed W102");
            }
            let receipt_w = feed_bank_events_without_receipt(
                &producer,
                102,
                1020,
                100,
                [0x22; 32],
                [100u8; 32],
                &[],
                0,
                0,
                t0 + 1_000,
            );
            producer
                .on_rooted(102, 1020, Some(100), t0 + 2_000)
                .expect("rooted W102");
            producer.flush().expect("flush rooted W102");

            // Higher-slot sibling X103 completes while W102 is Rooted (still missing receipt).
            complete_bank_events(
                &producer,
                103,
                1030,
                100,
                [0x33; 32],
                [100u8; 32],
                &[],
                0,
                0,
                false,
                t0 + 3_000,
            );
            producer.flush().expect("flush X103 under rooted W102");

            let snap = producer.control_snapshot().expect("ctrl");
            assert_eq!(snap.state, Some(ControlState::Ready));
            assert_eq!(
                snap.latest_generation, 1,
                "X103 must NEVER publish when W102 is Rooted on H100->W102"
            );
            let st_x = producer
                .query_bank_status((103, 1030))
                .expect("query X103")
                .expect("ep");
            assert!(st_x.target_retired && !st_x.target_completed);

            // Finish W102 -> publishes as gen 2 cleanly and survives past 15s deadline.
            producer
                .on_reconstructed(receipt_w)
                .expect("reconstructed W102");
            producer.flush().expect("flush W102");
            producer
                .tick_deadlines_at(t0 + 20_000_000_000)
                .expect("tick past deadline");
            let snap2 = producer.control_snapshot().expect("ctrl2");
            assert_eq!(snap2.state, Some(ControlState::Ready));
            assert_eq!(snap2.latest_generation, 2);
            let page2 = read_generation_page(&producer, ep.coverage_epoch, 2);
            assert_eq!(page2.bank().slot, 102);
        }

        N002HigherSiblingCase::ReverseOrderX103PendingBeforeW102 => {
            // X103 arrives first (pending, missing receipt) BEFORE W102 is seen at all.
            let _unused_receipt_x = feed_bank_events_without_receipt(
                &producer,
                103,
                1030,
                100,
                [0x33; 32],
                [100u8; 32],
                &[],
                0,
                0,
                t0,
            );
            producer.flush().expect("flush pending X103");
            let st_x_pre = producer
                .query_bank_status((103, 1030))
                .expect("query X103 pre")
                .expect("ep");
            assert!(!st_x_pre.target_retired && !st_x_pre.target_completed);

            // W102 arrives later with Confirmed(None) + BlockMeta (still missing receipt).
            producer
                .on_confirmed(102, 1020, None, t0 + 2_000)
                .expect("confirmed W102");
            let receipt_w = feed_bank_events_without_receipt(
                &producer,
                102,
                1020,
                100,
                [0x22; 32],
                [100u8; 32],
                &[],
                0,
                0,
                t0 + 3_000,
            );
            producer.flush().expect("flush W102 edge");

            // Pending X103 must now be retired immediately.
            let st_x_post = producer
                .query_bank_status((103, 1030))
                .expect("query X103 post")
                .expect("ep");
            assert!(st_x_post.target_retired && !st_x_post.target_completed);

            // Complete W102 -> publishes as gen 2, and past-deadline tick does NOT timeout on X103.
            producer
                .on_reconstructed(receipt_w)
                .expect("reconstructed W102");
            producer.flush().expect("flush W102");
            producer
                .tick_deadlines_at(t0 + 20_000_000_000)
                .expect("tick past deadline");
            let snap = producer.control_snapshot().expect("ctrl");
            assert_eq!(snap.state, Some(ControlState::Ready));
            assert_eq!(snap.latest_generation, 2);
            let page2 = read_generation_page(&producer, ep.coverage_epoch, 2);
            assert_eq!(page2.bank().slot, 102);
        }

        N002HigherSiblingCase::ReverseOrderX103PublishedBeforeW102ForkSuperseded => {
            // X103 arrives, completes, and publishes as gen 2 BEFORE W102 is Confirmed.
            complete_bank_events(
                &producer,
                103,
                1030,
                100,
                [0x33; 32],
                [100u8; 32],
                &[],
                0,
                0,
                false,
                t0,
            );
            producer.flush().expect("flush X103 publish");
            assert_eq!(
                producer.control_snapshot().expect("ctrl").latest_generation,
                2
            );

            // Now W102 arrives with Confirmed(None) + BlockMeta proving H100->W102:
            // already-published sibling X103 must trigger ForkSuperseded.
            producer
                .on_confirmed(102, 1020, None, t0 + 2_000)
                .expect("confirmed W102");
            let _receipt_w = feed_bank_events_without_receipt(
                &producer,
                102,
                1020,
                100,
                [0x22; 32],
                [100u8; 32],
                &[],
                0,
                0,
                t0 + 3_000,
            );
            producer.flush().expect("flush W102 conflict");

            let snap = producer.control_snapshot().expect("ctrl");
            assert_eq!(snap.state, Some(ControlState::Invalid));
            assert_eq!(snap.fatal_code, Invalidation::ForkSuperseded.code());
        }

        N002HigherSiblingCase::ContradictorySecondConfirmedChildForkUnproven => {
            // W102 proves authoritative edge H100->W102.
            producer
                .on_confirmed(102, 1020, None, t0)
                .expect("confirmed W102");
            let _receipt_w = feed_bank_events_without_receipt(
                &producer,
                102,
                1020,
                100,
                [0x22; 32],
                [100u8; 32],
                &[],
                0,
                0,
                t0 + 1_000,
            );
            producer.flush().expect("flush W102");
            assert_eq!(
                producer.control_snapshot().expect("ctrl").state,
                Some(ControlState::Ready)
            );

            // A second different Confirmed child X103 for the exact same parent H100 -> ForkUnproven.
            producer
                .on_confirmed(103, 1030, None, t0 + 2_000)
                .expect("confirmed X103");
            let _receipt_x = feed_bank_events_without_receipt(
                &producer,
                103,
                1030,
                100,
                [0x33; 32],
                [100u8; 32],
                &[],
                0,
                0,
                t0 + 3_000,
            );
            producer.flush().expect("flush contradictory X103");

            let snap = producer.control_snapshot().expect("ctrl");
            assert_eq!(snap.state, Some(ControlState::Invalid));
            assert_eq!(snap.fatal_code, Invalidation::ForkUnproven.code());
        }
    }
}

#[cfg(feature = "lsb-test-hooks")]
#[rstest::rstest]
#[case::set_nonblocking(
    yellowstone_grpc_geyser::publication::protocol::IpcStartupFaultForTest::FailSetNonblocking
)]
#[case::accept_thread_spawn(
    yellowstone_grpc_geyser::publication::protocol::IpcStartupFaultForTest::FailAcceptThreadSpawn
)]
fn rev_rw3_socket_cleanup_after_bind(
    #[case] fault: yellowstone_grpc_geyser::publication::protocol::IpcStartupFaultForTest,
) {
    use yellowstone_grpc_geyser::publication::protocol::inject_ipc_startup_fault_for_test;

    let tag = format!("rev-rw3-n1-09-{fault:?}");
    let td = TestDir::new(&tag);

    let make_cfg = |seed: u8| PublicationRegistryConfig {
        data_root: td.data_root(),
        consumer_uid: current_euid(),
        source: make_source(seed),
        configured_limits: Limits::hard_limits(),
        extra_caps: ExtraBudgetCaps::hard_caps(),
    };

    // 1. Inject post-bind startup failure; producer start must fail AND remove the bound socket.
    inject_ipc_startup_fault_for_test(&td.sock_path, fault);
    let err = PublicationProducer::start(
        make_cfg(149),
        Some(td.sock_path.clone()),
        ProducerTimingConfig::default(),
    )
    .expect_err("injected post-bind startup fault must fail start()");
    assert!(
        matches!(err, PublicationError::Io(_)),
        "expected Io error for {fault:?}, got {err:?}"
    );
    assert!(
        !td.sock_path.exists(),
        "post-bind startup fault ({fault:?}) must not leave control socket behind"
    );

    // 2. Starting again on the exact same control socket path must succeed cleanly.
    let producer = PublicationProducer::start(
        make_cfg(150),
        Some(td.sock_path.clone()),
        ProducerTimingConfig::default(),
    )
    .expect("retry start() on same socket path must succeed after cleanup");
    assert!(td.sock_path.exists());

    let mut client = IpcControlClient::connect(&td.sock_path, std::time::Duration::from_secs(2))
        .expect("connect ipc client after restart");
    let (src, _limits) = client.hello().expect("ipc hello after restart");
    assert_eq!(src.genesis_hash, make_source(150).genesis_hash);
    drop(client);

    producer.shutdown();
    assert!(!td.sock_path.exists());
}

#[cfg(feature = "lsb-test-hooks")]
#[rstest::rstest]
fn rev_rw3_socket_cleanup_after_bind_preserves_replaced_inode() {
    use yellowstone_grpc_geyser::publication::protocol::{
        inject_ipc_startup_fault_for_test, IpcStartupFaultForTest,
    };

    let td = TestDir::new("rev-rw3-n1-09-inode-protect");
    let cfg = PublicationRegistryConfig {
        data_root: td.data_root(),
        consumer_uid: current_euid(),
        source: make_source(151),
        configured_limits: Limits::hard_limits(),
        extra_caps: ExtraBudgetCaps::hard_caps(),
    };

    inject_ipc_startup_fault_for_test(
        &td.sock_path,
        IpcStartupFaultForTest::ReplacePathAndFailSetNonblocking,
    );
    let err = PublicationProducer::start(
        cfg,
        Some(td.sock_path.clone()),
        ProducerTimingConfig::default(),
    )
    .expect_err("injected fault must fail start()");
    assert!(matches!(err, PublicationError::Io(_)));

    // Guard must NOT unlink a path whose inode/type no longer matches the socket we bound.
    assert!(
        td.sock_path.exists(),
        "cleanup guard must preserve path when inode/type changed after bind"
    );
    let contents = fs::read(&td.sock_path).expect("read replaced sentinel");
    assert_eq!(contents, b"different-inode-sentinel");
}

#[rstest::rstest]
fn rev_rw3_scratch_long_path_and_event_peak_long_path_fails_closed() {
    // N1-10: A legal BootstrapRoot file (fits within publication_file_bytes = 20 MiB) whose
    // normalization path repeatedly overwrites one large account (1.6 MiB x 10 hops) exceeds
    // the 3x derived scratch policy (~107.5 MiB live > 79,696,896 B derived cap) and must fail
    // closed with a typed ResourceLimit revocation and zero leaked scratch.
    let td = TestDir::new("rev-rw3-n1-10-long-path");
    let mut limits = Limits::hard_limits();
    limits.publication_file_bytes = 20 * 1024 * 1024;
    limits.manifest_keys = 8;

    let producer = start_producer(
        &td,
        152,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let acct_len: usize = 1_677_721; // ~1.6 MiB
    let big_key = [0x31; 32];
    let mut manifest = vec![
        ManifestEntry {
            key: CLOCK_SYSVAR_KEY,
            roles: 1,
            max_data_len: 64,
            presence_policy: PresencePolicy::MustPresent,
            source_class: SourceClass::ProgramAndRuntime,
        },
        ManifestEntry {
            key: big_key,
            roles: 1,
            max_data_len: acct_len as u64,
            presence_policy: PresencePolicy::MustPresent,
            source_class: SourceClass::AmmState,
        },
    ];
    sorted_manifest(&mut manifest);

    producer.observe_callback(97);
    let ack = register_epoch(&producer, manifest.clone(), 0, limits);
    let active = producer.active_epoch().expect("active epoch");
    assert_eq!(
        active.budgets.publisher_scratch_bytes.limit(),
        79_696_896,
        "expected derived scratch cap for 20 MiB publication_file_bytes + 8 keys"
    );

    let t0 = now_ns();
    // Anchor bank 98 (baseline context slot B=98).
    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    // 10-hop normalization path (slots 99..=108), each overwriting `big_key` with 1.6 MiB.
    for hop in 0u64..10 {
        let slot = 99 + hop;
        let parent_slot = slot - 1;
        let payload = vec![0x50u8.wrapping_add(hop as u8); acct_len];
        complete_bank_events(
            &producer,
            slot,
            slot,
            parent_slot,
            [slot as u8; 32],
            [parent_slot as u8; 32],
            &[(
                big_key,
                [0x22; 32],
                1_000 + hop,
                false,
                1,
                &payload,
                100 + hop,
                None,
            )],
            0,
            0,
            true,
            t0 + (hop + 1) * 5_000,
        );
    }

    let base_payload = vec![0x41u8; acct_len];
    for (i, entry) in manifest.iter().enumerate() {
        let val = if entry.key == CLOCK_SYSVAR_KEY {
            Some((SYSVAR_OWNER, 1, false, 0, clock_data(98)))
        } else {
            Some(([0x22; 32], 999, false, 1, base_payload.clone()))
        };
        let batch = make_rpc_baseline_batch(
            ack.coverage.ack_digest,
            i as u64,
            98,
            98,
            98,
            i as u32,
            std::slice::from_ref(entry),
            &[val],
        );
        producer
            .submit_baseline(batch)
            .expect("submit baseline batch at B=98");
    }

    let err = producer
        .finish_baseline()
        .expect_err("long path overwriting 1.6 MiB x 10 must fail closed under 3x scratch policy");
    assert!(
        matches!(
            err,
            PublicationError::ResourceLimit { .. }
                | PublicationError::Revoked {
                    reason: Invalidation::ResourceLimit,
                    ..
                }
        ),
        "expected typed ResourceLimit error, got {err:?}"
    );
    assert_eq!(active.fatal_reason(), Some(Invalidation::ResourceLimit));
    assert_eq!(
        active.fatal_trigger(),
        Some("bootstrap_scratch_budget_exhausted")
    );
    assert_eq!(
        active.budgets.publisher_scratch_bytes.used(),
        0,
        "scratch budget must be completely refunded after fail-closed rejection"
    );
}

#[cfg(feature = "lsb-test-hooks")]
#[rstest::rstest]
fn rev_rw3_scratch_long_path_and_event_peak_bootstrap_ticket_held_until_file_complete() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    // N1-10: BootstrapRoot scratch ticket must remain held in NormalizedBootstrap across file
    // write, ACL grant, and publish_verified_with_timing, and refund only AFTER the encoded file
    // and ValidatedPage are dropped.
    let td = TestDir::new("rev-rw3-n1-10-ticket-lifetime");
    let producer = start_producer(
        &td,
        153,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    producer.observe_callback(97);
    let manifest = standard_manifest();
    let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
    let ep = producer.active_epoch().expect("active epoch");
    let t0 = now_ns();

    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 5_000,
    );
    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        99,
        99,
        98,
        0,
        &manifest,
        &[
            Some(([0x02; 32], 41, true, 9, vec![0x00, 0x01, 0xfd])),
            None,
            Some((SYSVAR_OWNER, 1, false, 0, clock_data(99))),
        ],
    );
    producer.submit_baseline(b0).expect("submit b0");

    let observed_scratch_at_file_done = Arc::new(AtomicU64::new(0));
    let observed_file_exists = Arc::new(AtomicBool::new(false));
    let ep_hook = Arc::clone(&ep);
    let scratch_cl = Arc::clone(&observed_scratch_at_file_done);
    let exists_cl = Arc::clone(&observed_file_exists);
    producer.set_pre_release_hook_for_test(Some(Arc::new(move |gen_num, is_boot| {
        if is_boot && gen_num == 1 {
            exists_cl.store(ep_hook.generation_path(1).exists(), Ordering::SeqCst);
            scratch_cl.store(
                ep_hook.budgets.publisher_scratch_bytes.used(),
                Ordering::SeqCst,
            );
        }
    })));

    let id = producer
        .finish_baseline()
        .expect("BootstrapRoot publish must succeed");
    assert_eq!(id.generation, 1);
    assert!(
        observed_file_exists.load(Ordering::SeqCst),
        "pre_release_hook runs after generation file is written to disk"
    );
    assert!(
        observed_scratch_at_file_done.load(Ordering::SeqCst) > 0,
        "BootstrapRoot scratch ticket must stay held until file write and publish complete (observed 0 = early refund)"
    );
    assert_eq!(
        ep.budgets.publisher_scratch_bytes.used(),
        0,
        "BootstrapRoot scratch ticket must refund to 0 once publish_verified drops prepared page"
    );
}

#[rstest::rstest]
fn rev_rw3_scratch_long_path_and_event_peak_duplicate_callbacks_share_payload_at_seal() {
    // N1-10: Same-version duplicate callbacks share retained Arc payloads and must NOT clone
    // the payload per duplicate callback at bank seal. With a tight 8 MiB scratch override, 20
    // identical 1 MiB callbacks (20 MiB if cloned per event) must seal and publish cleanly.
    let td = TestDir::new("rev-rw3-n1-10-dup-callbacks");
    let mut extra_caps = ExtraBudgetCaps::hard_caps();
    extra_caps.publisher_scratch_bytes = 8 * 1024 * 1024; // 8 MiB << 20 * 1 MiB
    let producer = start_producer(
        &td,
        154,
        Limits::hard_limits(),
        extra_caps,
        ProducerTimingConfig::default(),
        false,
    );
    let acct_len: usize = 1024 * 1024; // 1 MiB
    let target_key = [0x41; 32];
    let mut manifest = vec![
        ManifestEntry {
            key: CLOCK_SYSVAR_KEY,
            roles: 1,
            max_data_len: 64,
            presence_policy: PresencePolicy::MustPresent,
            source_class: SourceClass::ProgramAndRuntime,
        },
        ManifestEntry {
            key: target_key,
            roles: 1,
            max_data_len: acct_len as u64,
            presence_policy: PresencePolicy::AllowProvenAbsent,
            source_class: SourceClass::AmmState,
        },
    ];
    sorted_manifest(&mut manifest);

    producer.observe_callback(97);
    let ack = register_epoch(&producer, manifest.clone(), 0, Limits::hard_limits());
    let ep = producer.active_epoch().expect("active epoch");
    assert_eq!(ep.budgets.publisher_scratch_bytes.limit(), 8 * 1024 * 1024);

    let t0 = now_ns();
    complete_bank_events(
        &producer,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t0,
    );
    complete_bank_events(
        &producer,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[],
        0,
        0,
        true,
        t0 + 5_000,
    );
    let base_vals: Vec<_> = manifest
        .iter()
        .map(|entry| {
            if entry.key == CLOCK_SYSVAR_KEY {
                Some((SYSVAR_OWNER, 1, false, 0, clock_data(99)))
            } else {
                None
            }
        })
        .collect();
    let b0 = make_rpc_baseline_batch(
        ack.coverage.ack_digest,
        0,
        99,
        99,
        98,
        0,
        &manifest,
        &base_vals,
    );
    producer.submit_baseline(b0).expect("submit b0");
    let boot_id = producer
        .finish_baseline()
        .expect("bootstrap with absent 1 MiB key fits 8 MiB scratch");
    assert_eq!(boot_id.generation, 1);

    // Feed 20 identical same-version duplicate callbacks of a 1 MiB account in bank 100.
    let payload = vec![0x7au8; acct_len];
    let dup_specs: Vec<ExtraAccountSpec<'_>> = (0..20)
        .map(|_| {
            (
                target_key,
                [0x22; 32],
                500u64,
                false,
                1u64,
                payload.as_slice(),
                777u64,
                None,
            )
        })
        .collect();
    complete_bank_events(
        &producer,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &dup_specs,
        0,
        0,
        false,
        t0 + 20_000,
    );
    producer.flush().expect("flush bank 100");

    let snap = producer.control_snapshot().expect("ctrl");
    assert_eq!(
        snap.state,
        Some(ControlState::Ready),
        "20 same-version duplicate 1 MiB callbacks must seal without cloning per duplicate (fatal={:?})",
        ep.fatal_trigger()
    );
    assert_eq!(snap.latest_generation, 2);
    let page2 = read_generation_page(&producer, ep.coverage_epoch, 2);
    assert_eq!(page2.completion().duplicate_account_callbacks, 19);
    assert_eq!(ep.budgets.publisher_scratch_bytes.used(), 0);
}

#[cfg(feature = "lsb-test-hooks")]
#[rstest::rstest]
fn rev_rw4_descendant_unchanged_account_mismatch_rejected_fail_closed() {
    // N1-01: Replacing an unchanged non-Clock account in PublishedHeadState.accounts with a
    // different valid BudgetedAccountEncoding while keeping head.parent_binding bound to gen 1
    // must be rejected by the plugin Descendant path before any generation file is written or
    // published (fail-closed).
    let td = TestDir::new("rev-rw4-n1-01-unchanged-mismatch");
    let producer = start_producer(
        &td,
        155,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let (_ack, _manifest) = bootstrap_ready_at_slot_100(&producer, Limits::hard_limits());
    let ep = producer.active_epoch().expect("active epoch");

    let page1 = read_generation_page(&producer, ep.coverage_epoch, 1);
    let binding_charge = page1
        .parent_binding()
        .expect("gen 1 parent binding")
        .metadata_bytes_charge();
    assert!(
        ep.budgets.metadata_index_bytes.used() >= binding_charge,
        "PublishedHeadState must charge parent_binding to metadata_index_bytes"
    );

    // Mutate only the cached account certificate for [0x01; 32] (present from bank 99) without
    // modifying head.parent_binding.
    producer
        .replace_published_head_account_for_test([0x01; 32], 999_999, vec![0xaa, 0xbb, 0xcc])
        .expect("replace cached head account for test");

    // Feed a complete Descendant at slot 101 that leaves [0x01; 32] unchanged (only Clock writes).
    complete_bank_events(
        &producer,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[],
        0,
        0,
        false,
        now_ns() + 40_000,
    );
    producer.flush().expect("flush mismatched descendant");

    let snap = producer.control_snapshot().expect("ctrl snapshot");
    assert_eq!(snap.state, Some(ControlState::Invalid));
    assert_eq!(
        snap.latest_generation, 1,
        "mismatched unchanged Descendant must never publish generation 2"
    );
    assert!(
        !ep.generation_path(2).exists(),
        "generation 2 file must not be written when verify_shared rejects parent mismatch"
    );
    assert_eq!(ep.fatal_reason(), Some(Invalidation::SourceConflict));
    assert_eq!(ep.fatal_trigger(), Some("descendant_verified_publication"));
    assert_eq!(ep.budgets.publisher_scratch_bytes.used(), 0);

    producer.shutdown();
    assert_eq!(
        ep.budgets.metadata_index_bytes.used(),
        0,
        "parent_binding metadata ticket must refund to 0 on shutdown"
    );
}

#[rstest::rstest]
fn rev_rw4_parent_binding_metadata_budget_and_exhaustion_fail_closed() {
    // N1-01: Verify parent_binding is charged to metadata_index_bytes across BootstrapRoot and
    // Descendant swaps without leaks, refunded on drop, and that exhausting metadata_index_bytes
    // on either BootstrapRoot or simultaneous old+new Descendant binding fails closed BEFORE
    // publishing any generation.
    const NUM_KEYS: usize = 256;
    let mut manifest = Vec::with_capacity(NUM_KEYS);
    manifest.push(ManifestEntry {
        key: CLOCK_SYSVAR_KEY,
        roles: 1,
        max_data_len: 64,
        presence_policy: PresencePolicy::MustPresent,
        source_class: SourceClass::ProgramAndRuntime,
    });
    for i in 1..NUM_KEYS {
        let mut key = [0u8; 32];
        key[0] = 0x55;
        key[1..5].copy_from_slice(&(i as u32).to_le_bytes());
        manifest.push(ManifestEntry {
            key,
            roles: 1,
            max_data_len: 64,
            presence_policy: PresencePolicy::AllowProvenAbsent,
            source_class: SourceClass::AmmState,
        });
    }
    sorted_manifest(&mut manifest);

    // 1. Baseline measurement & multi-generation steady-state refund check.
    let td1 = TestDir::new("rev-rw4-n1-01-budget-steady");
    let p1 = start_producer(
        &td1,
        156,
        Limits::hard_limits(),
        ExtraBudgetCaps::hard_caps(),
        ProducerTimingConfig::default(),
        false,
    );
    let _ack1 = bootstrap_ready_at_slot_100_for_manifest(&p1, &manifest, 16, Limits::hard_limits());
    let ep1 = p1.active_epoch().expect("ep1");
    let page1 = read_generation_page(&p1, ep1.coverage_epoch, 1);
    let binding_charge = page1
        .parent_binding()
        .expect("page1 parent binding")
        .metadata_bytes_charge();
    let used_after_boot = ep1.budgets.metadata_index_bytes.used();
    assert!(
        used_after_boot >= binding_charge,
        "metadata_index_bytes ({used_after_boot}) must include parent_binding ({binding_charge})"
    );

    let t0 = now_ns() + 50_000;
    complete_bank_events(
        &p1,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[],
        0,
        0,
        false,
        t0 + 5_000,
    );
    p1.flush().expect("flush p1 gen 2");
    assert_eq!(
        p1.control_snapshot().expect("p1 snap gen 2").latest_generation,
        2
    );
    let used_after_gen2 = ep1.budgets.metadata_index_bytes.used();
    let per_desc_bank_delta = used_after_gen2.saturating_sub(used_after_boot);
    assert!(
        per_desc_bank_delta < binding_charge,
        "old parent_binding must be refunded on Descendant swap: delta ({per_desc_bank_delta}) must be strictly less than one binding_charge ({binding_charge}) (boot={used_after_boot}, gen2={used_after_gen2})"
    );

    complete_bank_events(
        &p1,
        102,
        102,
        101,
        [102u8; 32],
        [101u8; 32],
        &[],
        0,
        0,
        false,
        t0 + 10_000,
    );
    p1.flush().expect("flush p1 gen 3");
    assert_eq!(
        p1.control_snapshot().expect("p1 snap gen 3").latest_generation,
        3
    );
    let used_after_gen3 = ep1.budgets.metadata_index_bytes.used();
    assert!(
        used_after_gen3.saturating_sub(used_after_gen2) < binding_charge,
        "second Descendant swap must also refund previous parent_binding (gen2={used_after_gen2}, gen3={used_after_gen3}, binding={binding_charge})"
    );
    p1.shutdown();
    assert_eq!(ep1.budgets.metadata_index_bytes.used(), 0);

    // 2. Descendant simultaneous old+new parent_binding exhaustion fails closed before publish.
    let td2 = TestDir::new("rev-rw4-n1-01-budget-desc-exhaust");
    let mut caps2 = ExtraBudgetCaps::hard_caps();
    caps2.metadata_index_bytes = used_after_boot + per_desc_bank_delta + binding_charge / 2;
    let p2 = start_producer(
        &td2,
        157,
        Limits::hard_limits(),
        caps2,
        ProducerTimingConfig::default(),
        false,
    );
    let _ack2 = bootstrap_ready_at_slot_100_for_manifest(&p2, &manifest, 16, Limits::hard_limits());
    let ep2 = p2.active_epoch().expect("ep2");
    assert_eq!(
        p2.control_snapshot().expect("p2 boot snap").latest_generation,
        1
    );
    complete_bank_events(
        &p2,
        101,
        101,
        100,
        [101u8; 32],
        [100u8; 32],
        &[],
        0,
        0,
        false,
        now_ns() + 80_000,
    );
    p2.flush().expect("flush p2 descendant");
    let snap2 = p2.control_snapshot().expect("p2 desc snap");
    assert_eq!(snap2.state, Some(ControlState::Invalid));
    assert_eq!(
        snap2.latest_generation, 1,
        "Descendant parent_binding budget exhaustion must fail closed before publish"
    );
    assert!(!ep2.generation_path(2).exists());
    assert_eq!(ep2.fatal_reason(), Some(Invalidation::ResourceLimit));
    assert_eq!(
        ep2.fatal_trigger(),
        Some("descendant_parent_binding_metadata_budget_exhausted")
    );
    assert_eq!(ep2.budgets.publisher_scratch_bytes.used(), 0);
    p2.shutdown();
    assert_eq!(ep2.budgets.metadata_index_bytes.used(), 0);

    // 3. BootstrapRoot parent_binding exhaustion fails closed before publish.
    let td3 = TestDir::new("rev-rw4-n1-01-budget-boot-exhaust");
    let mut caps3 = ExtraBudgetCaps::hard_caps();
    caps3.metadata_index_bytes = used_after_boot - binding_charge / 2;
    let p3 = start_producer(
        &td3,
        158,
        Limits::hard_limits(),
        caps3,
        ProducerTimingConfig::default(),
        false,
    );
    p3.observe_callback(97);
    let ack3 = register_epoch(&p3, manifest.clone(), 0, Limits::hard_limits());
    let ep3 = p3.active_epoch().expect("ep3");
    let t3 = now_ns() + 100_000;
    complete_bank_events(
        &p3,
        98,
        98,
        97,
        [98u8; 32],
        [97u8; 32],
        &[],
        0,
        0,
        true,
        t3,
    );
    complete_bank_events(
        &p3,
        99,
        99,
        98,
        [99u8; 32],
        [98u8; 32],
        &[],
        0,
        0,
        true,
        t3 + 5_000,
    );
    complete_bank_events(
        &p3,
        100,
        100,
        99,
        [100u8; 32],
        [99u8; 32],
        &[],
        0,
        0,
        true,
        t3 + 10_000,
    );
    let base_vals: Vec<_> = manifest
        .iter()
        .map(|entry| {
            if entry.key == CLOCK_SYSVAR_KEY {
                Some((SYSVAR_OWNER, 1, false, 0, clock_data(98)))
            } else {
                Some(([0x02; 32], 100, false, 0, vec![0x11; 16]))
            }
        })
        .collect();
    let b0 = make_rpc_baseline_batch(
        ack3.coverage.ack_digest,
        0,
        98,
        98,
        98,
        0,
        &manifest,
        &base_vals,
    );
    p3.submit_baseline(b0).expect("submit b0");
    let err = p3
        .finish_baseline()
        .expect_err("BootstrapRoot parent_binding budget exhaustion must fail closed");
    assert!(
        matches!(
            err,
            PublicationError::Revoked {
                reason: Invalidation::ResourceLimit,
                ..
            } | PublicationError::ResourceLimit { .. }
        ),
        "expected ResourceLimit error, got {err:?}"
    );
    let snap3 = p3.control_snapshot().expect("p3 snap");
    assert_eq!(snap3.state, Some(ControlState::Invalid));
    assert_eq!(snap3.latest_generation, 0);
    assert!(!ep3.generation_path(1).exists());
    assert_eq!(ep3.fatal_reason(), Some(Invalidation::ResourceLimit));
    assert_eq!(
        ep3.fatal_trigger(),
        Some("bootstrap_parent_binding_metadata_budget_exhausted")
    );
    assert_eq!(ep3.budgets.publisher_scratch_bytes.used(), 0);
    p3.shutdown();
    assert_eq!(ep3.budgets.metadata_index_bytes.used(), 0);
}
