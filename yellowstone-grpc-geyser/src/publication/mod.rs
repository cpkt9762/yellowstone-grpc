//! LS-B processed frozen-bank publication producer (§2.2).

pub(crate) mod access;
pub mod ancestry;
pub mod bank;
pub mod baseline;
pub mod budget;
pub mod ingress;
pub mod producer;
pub mod protocol;
pub mod registry;
pub mod revocation_log;

pub use ingress::{AccountIngress, BankMeta, BorrowedAccount, OwnedAccount, ReconstructionReceipt};
pub use producer::{
    BankTrackerStatus, CompletedBankSummary, ProducerTimingConfig, PublicationProducer,
    PublicationTimingRecord,
};
pub use protocol::{BankAnchorAck, BaselineBatch, IpcControlClient, ReadyAck};
pub use registry::{
    ActiveEpoch, PublicationRegistry, PublicationRegistryConfig, RegisterManifest, RegistrationAck,
};
pub use revocation_log::{BankFailureContext, ParentCompletionState};

#[cfg(not(target_os = "linux"))]
use std::sync::LazyLock;

use solana_shm_accounts::publication::control::monotonic_now_ns;
use solana_shm_accounts::publication::identity::SourceRecord;
use solana_shm_accounts::publication::layout::{
    FORMAT_MAJOR, FORMAT_MINOR, SOURCE_FLAG_RUNTIME_PROFILE_PRESENT,
};
use solana_shm_accounts::publication::PublicationError;

use crate::config::{ConfigPublication, ConfigPublicationNodeBinding};
use crate::publication::budget::ExtraBudgetCaps;

#[cfg(not(target_os = "linux"))]
static PROCESS_FALLBACK_BOOT_ID: LazyLock<[u8; 16]> =
    LazyLock::new(|| *uuid::Uuid::new_v4().as_bytes());

/// Builds a validated [`PublicationRegistryConfig`] from plugin JSON config.
///
/// Generates a fresh random `source_uuid` on every load/reload (§2.1 / §2.1.3).
pub fn registry_config_from_plugin(
    cfg: &ConfigPublication,
) -> Result<PublicationRegistryConfig, PublicationError> {
    let configured_limits = match &cfg.limits {
        Some(lim) => lim.resolve()?,
        None => solana_shm_accounts::publication::Limits::hard_limits(),
    };
    let source = build_source_record(&cfg.node_binding)?;
    Ok(PublicationRegistryConfig {
        data_root: cfg.data_root.clone(),
        consumer_uid: cfg.consumer_uid,
        source,
        configured_limits,
        extra_caps: ExtraBudgetCaps::hard_caps(),
    })
}

/// Constructs a validated `Source256` from the reviewed `node_binding` configuration.
pub fn build_source_record(
    binding: &ConfigPublicationNodeBinding,
) -> Result<SourceRecord, PublicationError> {
    let genesis_hash = decode_bs58_32(&binding.genesis_hash, "genesis_hash")?;
    let validator_identity = decode_bs58_32(&binding.validator_identity, "validator_identity")?;
    let validator_git = decode_hex_exact::<20>(&binding.validator_git, "validator_git")?;
    let plugin_git = decode_hex_exact::<20>(env!("ORDER_GIT_SHA"), "plugin_git")?;
    let build_manifest_hash =
        decode_hex_exact::<32>(&binding.build_manifest_hash, "build_manifest_hash")?;
    let deployment_binding_hash =
        decode_hex_exact::<32>(&binding.deployment_binding_hash, "deployment_binding_hash")?;

    let (flags, runtime_profile_hash) = match &binding.runtime_profile_hash {
        Some(hex_str) if !hex_str.is_empty() => {
            let hash = decode_hex_exact::<32>(hex_str, "runtime_profile_hash")?;
            if hash == [0u8; 32] {
                (0u32, [0u8; 32])
            } else {
                (SOURCE_FLAG_RUNTIME_PROFILE_PRESENT, hash)
            }
        }
        _ => (0u32, [0u8; 32]),
    };

    let os_boot_id = resolve_os_boot_id(binding.os_boot_id.as_deref())?;
    let source_uuid = *uuid::Uuid::new_v4().as_bytes();
    let source_start_mono_ns = monotonic_now_ns()?;

    Ok(SourceRecord {
        major: FORMAT_MAJOR,
        minor: FORMAT_MINOR,
        flags,
        source_uuid,
        os_boot_id,
        genesis_hash,
        validator_identity,
        validator_git,
        plugin_git,
        build_manifest_hash,
        runtime_profile_hash,
        deployment_binding_hash,
        source_start_mono_ns,
    })
}

fn resolve_os_boot_id(configured: Option<&str>) -> Result<[u8; 16], PublicationError> {
    if let Some(raw) = configured {
        let parsed = uuid::Uuid::parse_str(raw).map_err(|_| PublicationError::InvalidProtocol {
            detail: "invalid node_binding.os_boot_id UUID".to_owned(),
        })?;
        return Ok(*parsed.as_bytes());
    }
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let parsed =
            uuid::Uuid::parse_str(raw.trim()).map_err(|_| PublicationError::SourceUnhealthy {
                reason: "failed to parse Linux /proc/sys/kernel/random/boot_id",
            })?;
        Ok(*parsed.as_bytes())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(*PROCESS_FALLBACK_BOOT_ID)
    }
}

fn decode_bs58_32(input: &str, field: &'static str) -> Result<[u8; 32], PublicationError> {
    let bytes = bs58::decode(input)
        .into_vec()
        .map_err(|_| PublicationError::InvalidHeaderField { field })?;
    <[u8; 32]>::try_from(bytes.as_slice())
        .map_err(|_| PublicationError::InvalidHeaderField { field })
}

fn decode_hex_exact<const N: usize>(
    input: &str,
    field: &'static str,
) -> Result<[u8; N], PublicationError> {
    let raw = input.as_bytes();
    if raw.len() != N * 2 {
        return Err(PublicationError::InvalidHeaderField { field });
    }
    let mut out = [0u8; N];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = decode_hex_nibble(raw[i * 2], field)?;
        let lo = decode_hex_nibble(raw[i * 2 + 1], field)?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

const fn decode_hex_nibble(b: u8, field: &'static str) -> Result<u8, PublicationError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(PublicationError::InvalidHeaderField { field }),
    }
}

/// Computes `H("footer", prost_bytes)` from a `SubscribeUpdateBlockFooter` with certificates
/// stripped per spec §2.1.8 (no wrapper, no `created_at`, certificates off).
#[must_use]
pub fn hash_block_footer_proto(
    footer: &yellowstone_grpc_proto::geyser::SubscribeUpdateBlockFooter,
) -> [u8; 32] {
    use prost::Message as _;
    let stripped = yellowstone_grpc_proto::geyser::SubscribeUpdateBlockFooter {
        slot: footer.slot,
        bank_id: footer.bank_id,
        bank_hash: footer.bank_hash.clone(),
        block_producer_time_nanos: footer.block_producer_time_nanos,
        block_user_agent: footer.block_user_agent.clone(),
        block_final_cert: None,
        skip_reward_cert: None,
        notar_reward_cert: None,
    };
    let bytes = stripped.encode_to_vec();
    solana_shm_accounts::publication::identity::hash_footer(&bytes)
}

/// Decodes a base58 32-byte blockhash string from `MessageBlockMeta`.
pub fn decode_blockhash_bs58(hash_str: &str) -> Result<[u8; 32], PublicationError> {
    decode_bs58_32(hash_str, "blockhash")
}

/// Computes `H("blockmeta", ...)` matching §2.1.8 directly from `MessageBlockMeta` fields.
pub fn hash_block_meta_fields(
    slot: u64,
    bank_id: u64,
    parent_slot: u64,
    last_blockhash: [u8; 32],
    parent_last_blockhash: [u8; 32],
    executed_transaction_count: u64,
    entries_count: u64,
) -> [u8; 32] {
    let bank = solana_shm_accounts::publication::identity::BankRecord {
        slot,
        bank_id,
        parent_slot,
        parent_bank_id: 0,
        flags: 0,
        last_blockhash,
        parent_last_blockhash,
        bank_hash: [0u8; 32],
        footer_digest: [0u8; 32],
        created_seq: 0,
        processed_seq: 0,
        blockmeta_seq: 0,
        created_mono_ns: 0,
        processed_mono_ns: 0,
        blockmeta_mono_ns: 0,
    };
    solana_shm_accounts::publication::identity::hash_blockmeta(
        &bank,
        executed_transaction_count,
        entries_count,
    )
}
