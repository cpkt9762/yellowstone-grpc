//! Lock-free revocation WARN suppression, first-cause logging, and 60s summary tracker (I2 / P2-02).
//!
//! Guarantees:
//! - Exactly one WARN line is emitted per revocation transition, with `reason` and `trigger`
//!   decided together by the same single first-cause winner as `control.shm`'s `fatal_code`.
//! - Counters live inside a per-epoch [`RevocationEpisode`] allocated once when the epoch is
//!   created and published lock-free via [`arc_swap::ArcSwapOption`]:
//!   - No counter is ever zeroed on revocation initialisation, so callbacks racing between
//!     `mark_revoking()` and `activate_episode()` are counted on that exact episode without loss.
//!   - Recovery swaps in a fresh episode for the new epoch, so late `Revoked` callbacks from the
//!     old epoch are suppressed as stale without polluting the next episode's counters.
//! - Callback hot path performs only lock-free `ArcSwapOption::load`, atomic increments, and a
//!   relaxed timestamp compare (zero locks, zero blocking, zero heap allocations).
//! - At most one summary WARN line is emitted every 60 seconds while revoked, plus one INFO line
//!   on recovery or reload/shutdown.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use arc_swap::ArcSwapOption;
use solana_shm_accounts::publication::control::format_source_dir_name;
use solana_shm_accounts::publication::{Invalidation, PublicationError};

/// Minimum interval between revoked-state summary log lines (60 seconds).
pub const REVOCATION_SUMMARY_INTERVAL_NS: u64 = 60_000_000_000;

/// Callback categories tracked in suppressed revocation summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum CallbackErrorKind {
    Account = 0,
    BankStatus = 1,
    DeadSlot = 2,
    ClearedBank = 3,
    Transaction = 4,
    Entry = 5,
    BlockMeta = 6,
    BlockFooter = 7,
    Clock = 8,
}

pub const CALLBACK_ERROR_KIND_COUNT: usize = 9;

impl CallbackErrorKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::BankStatus => "bank_status",
            Self::DeadSlot => "dead_slot",
            Self::ClearedBank => "cleared_bank",
            Self::Transaction => "transaction",
            Self::Entry => "entry",
            Self::BlockMeta => "block_meta",
            Self::BlockFooter => "block_footer",
            Self::Clock => "clock",
        }
    }
}

/// Parent completion evaluation state captured on bank-level deadline/fence revocation (D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentCompletionState {
    /// BlockMeta has not arrived yet, so `(parent_slot, parent_last_blockhash)` cannot be checked.
    NotEvaluated,
    /// `parent_slot <= activation_slot_exclusive`; no in-epoch completed parent is required.
    BeforeOrAtActivation,
    /// A unique completed parent matching `(parent_slot, parent_last_blockhash)` exists.
    Completed,
    /// No completed parent matching `(parent_slot, parent_last_blockhash)` exists yet.
    Missing,
    /// Multiple completed parents match `(parent_slot, parent_last_blockhash)`.
    Ambiguous,
}

impl ParentCompletionState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotEvaluated => "not_evaluated",
            Self::BeforeOrAtActivation => "before_or_at_activation",
            Self::Completed => "completed",
            Self::Missing => "missing",
            Self::Ambiguous => "ambiguous",
        }
    }

    #[must_use]
    pub const fn is_unmet(self) -> bool {
        matches!(self, Self::Missing | Self::Ambiguous)
    }
}

/// Compact fixed-size diagnostic snapshot captured on the cold per-bank deadline/fence failure
/// path and attached atomically to the winning first-cause revocation (D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BankFailureContext {
    pub slot: u64,
    pub bank_id: u64,
    pub parent_slot: Option<u64>,
    pub parent_last_blockhash: Option<[u8; 32]>,
    pub pending_age_ms: u64,
    pub created_seen: bool,
    pub processed_seen: bool,
    pub blockmeta_seen: bool,
    pub receipt_seen: bool,
    pub gate_present: bool,
    pub gate_closed: bool,
    pub gate_drained: bool,
    pub active_guards: usize,
    pub counts_ok: bool,
    pub admitted_accounts: u64,
    pub retained_accounts: u64,
    pub observed_tx: u64,
    pub expected_tx: Option<u64>,
    pub observed_entries: u64,
    pub expected_entries: Option<u64>,
    pub ls_sysvar_mask: u8,
    pub receipt_sysvar_mask: Option<u8>,
    pub footer_required: bool,
    pub footer_seen: bool,
    pub receipt_footer_present: Option<bool>,
    pub parent_completed: ParentCompletionState,
    pub head: Option<(u64, u64)>,
    pub pending_count: usize,
}

impl fmt::Display for BankFailureContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "slot={} bank_id=", self.slot)?;
        write!(f, "{}", self.bank_id)?;
        match self.parent_slot {
            Some(p) => write!(f, " parent_slot={p}")?,
            None => write!(f, " parent_slot=none")?,
        }
        match self.parent_last_blockhash {
            Some(h) => write!(f, " parent_hash={}", bs58::encode(h).into_string())?,
            None => write!(f, " parent_hash=none")?,
        }
        write!(f, " pending_age_ms={} unmet=[", self.pending_age_ms)?;
        let mut first = true;
        let mut push_unmet = |label: &str| -> fmt::Result {
            if !first {
                write!(f, ",")?;
            }
            first = false;
            write!(f, "{label}")
        };
        if !self.created_seen {
            push_unmet("created")?;
        }
        if !self.processed_seen {
            push_unmet("processed")?;
        }
        if !self.blockmeta_seen {
            push_unmet("blockmeta")?;
        }
        if !self.receipt_seen {
            push_unmet("receipt")?;
        }
        if !self.gate_drained {
            push_unmet("gate_drained")?;
        }
        if !self.counts_ok {
            push_unmet("counts")?;
        }
        if self.parent_completed.is_unmet() {
            push_unmet("parent_completed")?;
        }
        write!(
            f,
            "] created={} processed={} blockmeta={} receipt={} gate_present={} gate_closed={} gate_drained={} active_guards={} counts_ok={} accounts={}/{} tx={}/",
            self.created_seen,
            self.processed_seen,
            self.blockmeta_seen,
            self.receipt_seen,
            self.gate_present,
            self.gate_closed,
            self.gate_drained,
            self.active_guards,
            self.counts_ok,
            self.retained_accounts,
            self.admitted_accounts,
            self.observed_tx,
        )?;
        match self.expected_tx {
            Some(exp) => write!(f, "{exp}")?,
            None => write!(f, "none")?,
        }
        write!(f, " entries={}/", self.observed_entries)?;
        match self.expected_entries {
            Some(exp) => write!(f, "{exp}")?,
            None => write!(f, "none")?,
        }
        write!(f, " sysvars=0x{:02x}/", self.ls_sysvar_mask)?;
        match self.receipt_sysvar_mask {
            Some(m) => write!(f, "0x{m:02x}")?,
            None => write!(f, "none")?,
        }
        write!(
            f,
            " footer_req={} footer_seen={} receipt_footer=",
            self.footer_required, self.footer_seen
        )?;
        match self.receipt_footer_present {
            Some(p) => write!(f, "{p}")?,
            None => write!(f, "none")?,
        }
        write!(f, " parent_completed={}", self.parent_completed.as_str())?;
        match self.head {
            Some((hs, hb)) => write!(f, " head=({hs},{hb})")?,
            None => write!(f, " head=none")?,
        }
        write!(f, " pending_count={}", self.pending_count)
    }
}

/// Formats the one-time `ls-b publication revoked` WARN line payload, including optional
/// bank-level failure context when present (D1).
#[must_use]
pub fn format_revoked_warn_line(
    source_uuid: &[u8; 16],
    coverage_epoch: u64,
    revocation_epoch: u64,
    reason: Invalidation,
    trigger: &'static str,
    bank_context: Option<&BankFailureContext>,
) -> String {
    match bank_context {
        Some(ctx) => format!(
            "ls-b publication revoked: source={} epoch={} revocation_epoch={} reason={:?} trigger={} {}",
            format_source_dir_name(source_uuid),
            coverage_epoch,
            revocation_epoch,
            reason,
            trigger,
            ctx,
        ),
        None => format!(
            "ls-b publication revoked: source={} epoch={} revocation_epoch={} reason={:?} trigger={}",
            format_source_dir_name(source_uuid),
            coverage_epoch,
            revocation_epoch,
            reason,
            trigger,
        ),
    }
}

/// Snapshot of per-kind suppressed callback counts drained for a summary or recovery line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SuppressedCounts {
    pub account: u64,
    pub bank_status: u64,
    pub dead_slot: u64,
    pub cleared_bank: u64,
    pub transaction: u64,
    pub entry: u64,
    pub block_meta: u64,
    pub block_footer: u64,
    pub clock: u64,
}

impl SuppressedCounts {
    const fn from_array(counts: [u64; CALLBACK_ERROR_KIND_COUNT]) -> Self {
        Self {
            account: counts[CallbackErrorKind::Account as usize],
            bank_status: counts[CallbackErrorKind::BankStatus as usize],
            dead_slot: counts[CallbackErrorKind::DeadSlot as usize],
            cleared_bank: counts[CallbackErrorKind::ClearedBank as usize],
            transaction: counts[CallbackErrorKind::Transaction as usize],
            entry: counts[CallbackErrorKind::Entry as usize],
            block_meta: counts[CallbackErrorKind::BlockMeta as usize],
            block_footer: counts[CallbackErrorKind::BlockFooter as usize],
            clock: counts[CallbackErrorKind::Clock as usize],
        }
    }

    #[must_use]
    pub const fn total(self) -> u64 {
        self.account
            .saturating_add(self.bank_status)
            .saturating_add(self.dead_slot)
            .saturating_add(self.cleared_bank)
            .saturating_add(self.transaction)
            .saturating_add(self.entry)
            .saturating_add(self.block_meta)
            .saturating_add(self.block_footer)
            .saturating_add(self.clock)
    }
}

/// Outcome of a callback error report (used for deterministic testing and log routing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackLogOutcome {
    /// Non-revoked unexpected error logged directly.
    LoggedNonRevoked,
    /// Revoked callback error suppressed and counted on the active revoked episode.
    Suppressed,
    /// Late `Revoked` error from a previously recovered epoch suppressed without touching the
    /// current healthy epoch's counters (P2-02).
    SuppressedStaleAfterRecovery,
    /// Revoked callback error triggered the at-most-once-per-60s summary line.
    EmittedSummary {
        epoch: u64,
        reason: Option<Invalidation>,
        window: SuppressedCounts,
        episode_total: u64,
    },
}

/// Summary flushed when leaving revoked state via recovery or reload/shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevocationFlushSummary {
    pub epoch: u64,
    pub reason: Option<Invalidation>,
    pub remaining: SuppressedCounts,
    pub episode_total: u64,
}

/// Per-epoch lock-free counter and summary state (P2-02).
///
/// Allocated once when an [`crate::publication::ActiveEpoch`] is created with all counters at 0.
/// Counters are never reset in-place on revocation initialisation, eliminating lost counts when
/// callbacks race with revocation startup and preventing cross-episode bleed across recovery.
#[derive(Debug)]
pub struct RevocationEpisode {
    source_uuid: [u8; 16],
    coverage_epoch: u64,
    /// Set to `true` BEFORE `control.invalidate` so racing callbacks immediately identify that
    /// this epoch is revoking and attribute counts to this episode.
    revoking: AtomicBool,
    /// Set to `true` once recovery or reload/shutdown has closed and flushed this episode.
    closed: AtomicBool,
    reason_code: AtomicU64,
    last_summary_mono_ns: AtomicU64,
    suppressed: [AtomicU64; CALLBACK_ERROR_KIND_COUNT],
    episode_suppressed_total: AtomicU64,
}

impl RevocationEpisode {
    #[must_use]
    pub const fn new(source_uuid: [u8; 16], coverage_epoch: u64) -> Self {
        Self {
            source_uuid,
            coverage_epoch,
            revoking: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            reason_code: AtomicU64::new(0),
            last_summary_mono_ns: AtomicU64::new(0),
            suppressed: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            episode_suppressed_total: AtomicU64::new(0),
        }
    }

    /// Marks this episode as entering revocation BEFORE `control.shm` is flipped to `Invalid`.
    pub fn mark_revoking(&self) {
        self.revoking.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn is_revoking(&self) -> bool {
        self.revoking.load(Ordering::Acquire)
    }

    #[must_use]
    pub const fn coverage_epoch(&self) -> u64 {
        self.coverage_epoch
    }

    #[must_use]
    pub fn episode_suppressed_total(&self) -> u64 {
        self.episode_suppressed_total.load(Ordering::Relaxed)
    }

    fn record_suppressed(&self, kind: CallbackErrorKind) {
        self.suppressed[kind as usize].fetch_add(1, Ordering::Relaxed);
        self.episode_suppressed_total
            .fetch_add(1, Ordering::Relaxed);
    }

    fn try_claim_summary_window(
        &self,
        now_mono_ns: u64,
    ) -> Option<(u64, Option<Invalidation>, SuppressedCounts, u64)> {
        if now_mono_ns == 0 || self.closed.load(Ordering::Acquire) {
            return None;
        }
        let last_ns = self.last_summary_mono_ns.load(Ordering::Relaxed);
        if last_ns == 0 {
            let _ = self.last_summary_mono_ns.compare_exchange(
                0,
                now_mono_ns,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            return None;
        }
        if now_mono_ns.saturating_sub(last_ns) < REVOCATION_SUMMARY_INTERVAL_NS {
            return None;
        }
        if self
            .last_summary_mono_ns
            .compare_exchange(last_ns, now_mono_ns, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let window = self.drain_window_counts();
        if window.total() == 0 {
            return None;
        }
        let reason = Invalidation::from_code(self.reason_code.load(Ordering::Acquire));
        let episode_total = self.episode_suppressed_total.load(Ordering::Relaxed);
        Some((self.coverage_epoch, reason, window, episode_total))
    }

    fn drain_window_counts(&self) -> SuppressedCounts {
        let mut out = [0u64; CALLBACK_ERROR_KIND_COUNT];
        for (slot, counter) in out.iter_mut().zip(self.suppressed.iter()) {
            *slot = counter.swap(0, Ordering::AcqRel);
        }
        SuppressedCounts::from_array(out)
    }

    fn log_summary_line(
        &self,
        reason: Option<Invalidation>,
        window: SuppressedCounts,
        episode_total: u64,
    ) {
        log::warn!(
            "ls-b publication revoked summary: source={} epoch={} reason={:?} suppressed_window={} suppressed_total={} by_kind=(account={}, bank_status={}, dead_slot={}, cleared_bank={}, tx={}, entry={}, block_meta={}, block_footer={}, clock={})",
            format_source_dir_name(&self.source_uuid),
            self.coverage_epoch,
            reason,
            window.total(),
            episode_total,
            window.account,
            window.bank_status,
            window.dead_slot,
            window.cleared_bank,
            window.transaction,
            window.entry,
            window.block_meta,
            window.block_footer,
            window.clock,
        );
    }
}

/// Source-scoped, lock-free revocation logging and callback WARN suppression tracker.
#[derive(Debug)]
pub struct RevocationLogTracker {
    source_uuid: [u8; 16],
    /// Pre-allocated episode of the currently installed epoch (set on registration).
    current_epoch_episode: ArcSwapOption<RevocationEpisode>,
    /// Activated revoked episode (set on first-cause revocation transition; cleared on recovery/shutdown).
    current_revoked: ArcSwapOption<RevocationEpisode>,
}

impl RevocationLogTracker {
    #[must_use]
    pub fn new(source_uuid: [u8; 16]) -> Self {
        Self {
            source_uuid,
            current_epoch_episode: ArcSwapOption::empty(),
            current_revoked: ArcSwapOption::empty(),
        }
    }

    /// Registers a brand-new healthy epoch's pre-zeroed [`RevocationEpisode`] and emits one
    /// recovery INFO line if an earlier episode was revoked (P2-02).
    pub fn install_epoch_episode(
        &self,
        new_episode: Arc<RevocationEpisode>,
    ) -> Option<RevocationFlushSummary> {
        let new_epoch = new_episode.coverage_epoch();
        // Install the new healthy episode FIRST, then swap out and flush any prior revoked
        // episode so late callbacks from the old epoch can never land in `new_episode`.
        self.current_epoch_episode.store(Some(new_episode));
        let prev = self.current_revoked.swap(None)?;
        Some(Self::flush_episode(
            &prev,
            FlushPhase::Recovered { new_epoch },
        ))
    }

    /// Activates `episode` on the single winning first-cause revocation transition and emits the
    /// one-time WARN line containing `source`, `epoch`, `revocation_epoch`, `reason`, and `trigger`.
    ///
    /// Never zeroes `episode`'s counters so any callbacks that raced between `mark_revoking()` and
    /// `activate_episode()` are preserved intact (P2-02).
    pub fn activate_episode(
        &self,
        episode: Arc<RevocationEpisode>,
        revocation_epoch: u64,
        reason: Invalidation,
        trigger: &'static str,
        now_mono_ns: u64,
    ) {
        self.activate_episode_with_context(
            episode,
            revocation_epoch,
            reason,
            trigger,
            None,
            now_mono_ns,
        );
    }

    /// Activates `episode` on the single winning first-cause revocation transition, optionally
    /// attaching per-bank failure context to the one-time `ls-b publication revoked` WARN line (D1).
    pub fn activate_episode_with_context(
        &self,
        episode: Arc<RevocationEpisode>,
        revocation_epoch: u64,
        reason: Invalidation,
        trigger: &'static str,
        bank_context: Option<BankFailureContext>,
        now_mono_ns: u64,
    ) {
        episode.mark_revoking();
        episode.reason_code.store(reason.code(), Ordering::Release);
        if now_mono_ns != 0 {
            let _ = episode.last_summary_mono_ns.compare_exchange(
                0,
                now_mono_ns,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }

        let coverage_epoch = episode.coverage_epoch();
        let prev = self.current_revoked.swap(Some(episode));
        if let Some(prev_ep) = prev {
            if prev_ep.coverage_epoch() != coverage_epoch {
                let _ = Self::flush_episode(
                    &prev_ep,
                    FlushPhase::ShutdownOrReload("superseded_revoked_epoch"),
                );
            }
        }

        match bank_context {
            Some(ctx) => {
                log::warn!(
                    "ls-b publication revoked: source={} epoch={} revocation_epoch={} reason={:?} trigger={} {}",
                    format_source_dir_name(&self.source_uuid),
                    coverage_epoch,
                    revocation_epoch,
                    reason,
                    trigger,
                    ctx,
                );
            }
            None => {
                log::warn!(
                    "ls-b publication revoked: source={} epoch={} revocation_epoch={} reason={:?} trigger={}",
                    format_source_dir_name(&self.source_uuid),
                    coverage_epoch,
                    revocation_epoch,
                    reason,
                    trigger,
                );
            }
        }
    }

    /// Reports a callback error on the hot path with zero locks and zero per-callback allocations.
    pub fn report_callback_error(
        &self,
        kind: CallbackErrorKind,
        err: &PublicationError,
        now_mono_ns: u64,
    ) -> CallbackLogOutcome {
        let cur_revoked = self.current_revoked.load();
        if let Some(ep) = cur_revoked.as_ref() {
            ep.record_suppressed(kind);
            if let Some((epoch, reason, window, episode_total)) =
                ep.try_claim_summary_window(now_mono_ns)
            {
                ep.log_summary_line(reason, window, episode_total);
                return CallbackLogOutcome::EmittedSummary {
                    epoch,
                    reason,
                    window,
                    episode_total,
                };
            }
            return CallbackLogOutcome::Suppressed;
        }

        if matches!(err, PublicationError::Revoked { .. }) {
            // Either the current epoch is mid-initialisation (`mark_revoking()` already set before
            // `control.invalidate`, `activate_episode()` not yet finished) OR this is a late
            // `Revoked` error from a previously recovered epoch.
            let cur_epoch = self.current_epoch_episode.load();
            if let Some(ep) = cur_epoch.as_ref() {
                if ep.is_revoking() && !ep.closed.load(Ordering::Acquire) {
                    ep.record_suppressed(kind);
                    if let Some((epoch, reason, window, episode_total)) =
                        ep.try_claim_summary_window(now_mono_ns)
                    {
                        ep.log_summary_line(reason, window, episode_total);
                        return CallbackLogOutcome::EmittedSummary {
                            epoch,
                            reason,
                            window,
                            episode_total,
                        };
                    }
                    return CallbackLogOutcome::Suppressed;
                }
            }
            // Stale `Revoked` error from an older recovered epoch: suppress without touching the
            // new healthy epoch's counters!
            return CallbackLogOutcome::SuppressedStaleAfterRecovery;
        }

        log::warn!(
            "ls-b publication {} intake failed: source={} err={err}",
            kind.as_str(),
            format_source_dir_name(&self.source_uuid),
        );
        CallbackLogOutcome::LoggedNonRevoked
    }

    /// Periodic worker-side check so suppressed counts flush at the 60s cadence even if callbacks
    /// become sparse while revoked. Shares the exact same CAS timestamp gate as callback reports.
    pub fn maybe_emit_periodic_summary(&self, now_mono_ns: u64) -> Option<SuppressedCounts> {
        let cur_revoked = self.current_revoked.load();
        let ep = cur_revoked.as_ref()?;
        let (_epoch, reason, window, episode_total) = ep.try_claim_summary_window(now_mono_ns)?;
        ep.log_summary_line(reason, window, episode_total);
        Some(window)
    }

    /// Emits one reload/shutdown INFO line if the producer is unloading while revoked.
    pub fn on_shutdown_or_reload(&self) -> Option<RevocationFlushSummary> {
        self.current_epoch_episode.store(None);
        let prev = self.current_revoked.swap(None)?;
        Some(Self::flush_episode(
            &prev,
            FlushPhase::ShutdownOrReload("reload_or_shutdown"),
        ))
    }

    /// Returns current suppressed total for the active revoked episode (lock-free diagnostic).
    #[must_use]
    pub fn episode_suppressed_total(&self) -> u64 {
        let cur = self.current_revoked.load();
        cur.as_ref().map_or(0, |ep| ep.episode_suppressed_total())
    }

    /// Returns currently tracked revoked epoch (`0` when not in revoked suppression).
    #[must_use]
    pub fn revoked_epoch(&self) -> u64 {
        let cur = self.current_revoked.load();
        cur.as_ref().map_or(0, |ep| ep.coverage_epoch())
    }

    fn flush_episode(ep: &RevocationEpisode, phase: FlushPhase) -> RevocationFlushSummary {
        ep.closed.store(true, Ordering::Release);
        let reason = Invalidation::from_code(ep.reason_code.load(Ordering::Acquire));
        let remaining = ep.drain_window_counts();
        let episode_total = ep.episode_suppressed_total.load(Ordering::Acquire);
        match phase {
            FlushPhase::Recovered { new_epoch } => {
                log::info!(
                    "ls-b publication recovered: source={} prev_epoch={} new_epoch={} prev_reason={:?} suppressed_since_last_summary={} suppressed_total={} by_kind=(account={}, bank_status={}, dead_slot={}, cleared_bank={}, tx={}, entry={}, block_meta={}, block_footer={}, clock={})",
                    format_source_dir_name(&ep.source_uuid),
                    ep.coverage_epoch,
                    new_epoch,
                    reason,
                    remaining.total(),
                    episode_total,
                    remaining.account,
                    remaining.bank_status,
                    remaining.dead_slot,
                    remaining.cleared_bank,
                    remaining.transaction,
                    remaining.entry,
                    remaining.block_meta,
                    remaining.block_footer,
                    remaining.clock,
                );
            }
            FlushPhase::ShutdownOrReload(label) => {
                log::info!(
                    "ls-b publication {} while revoked: source={} epoch={} reason={:?} suppressed_since_last_summary={} suppressed_total={} by_kind=(account={}, bank_status={}, dead_slot={}, cleared_bank={}, tx={}, entry={}, block_meta={}, block_footer={}, clock={})",
                    label,
                    format_source_dir_name(&ep.source_uuid),
                    ep.coverage_epoch,
                    reason,
                    remaining.total(),
                    episode_total,
                    remaining.account,
                    remaining.bank_status,
                    remaining.dead_slot,
                    remaining.cleared_bank,
                    remaining.transaction,
                    remaining.entry,
                    remaining.block_meta,
                    remaining.block_footer,
                    remaining.clock,
                );
            }
        }
        RevocationFlushSummary {
            epoch: ep.coverage_epoch,
            reason,
            remaining,
            episode_total,
        }
    }
}

enum FlushPhase {
    Recovered { new_epoch: u64 },
    ShutdownOrReload(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppresses_per_callback_warns_emits_at_most_once_per_60s_and_flushes_on_recovery() {
        let src = [0xab; 16];
        let tracker = RevocationLogTracker::new(src);
        let ep1 = Arc::new(RevocationEpisode::new(src, 1));
        assert_eq!(tracker.install_epoch_episode(Arc::clone(&ep1)), None);

        let t0: u64 = 1_000_000_000;
        tracker.activate_episode(
            Arc::clone(&ep1),
            2,
            Invalidation::SourceConflict,
            "bootstrap_verified_completion",
            t0,
        );
        assert_eq!(tracker.revoked_epoch(), 1);

        let revoked_err = PublicationError::Revoked {
            reason: Invalidation::SourceConflict,
            revocation_epoch: 2,
        };

        // Flood of callbacks within 60s must all be suppressed.
        for i in 0..1000u64 {
            let kind = if i % 3 == 0 {
                CallbackErrorKind::Account
            } else if i % 3 == 1 {
                CallbackErrorKind::BankStatus
            } else {
                CallbackErrorKind::DeadSlot
            };
            let outcome = tracker.report_callback_error(kind, &revoked_err, t0 + i * 1_000_000);
            assert_eq!(outcome, CallbackLogOutcome::Suppressed);
        }
        assert_eq!(tracker.episode_suppressed_total(), 1000);

        // At t0 + 59.999s still suppressed.
        assert_eq!(
            tracker.report_callback_error(
                CallbackErrorKind::ClearedBank,
                &revoked_err,
                t0 + REVOCATION_SUMMARY_INTERVAL_NS - 1,
            ),
            CallbackLogOutcome::Suppressed
        );

        // At t0 + 60s exactly one summary is emitted with per-kind counts.
        let summary_t = t0 + REVOCATION_SUMMARY_INTERVAL_NS;
        let outcome =
            tracker.report_callback_error(CallbackErrorKind::Account, &revoked_err, summary_t);
        match outcome {
            CallbackLogOutcome::EmittedSummary {
                epoch,
                reason,
                window,
                episode_total,
            } => {
                assert_eq!(epoch, 1);
                assert_eq!(reason, Some(Invalidation::SourceConflict));
                assert_eq!(window.account, 335);
                assert_eq!(window.bank_status, 333);
                assert_eq!(window.dead_slot, 333);
                assert_eq!(window.cleared_bank, 1);
                assert_eq!(window.total(), 1002);
                assert_eq!(episode_total, 1002);
            }
            other => panic!("expected EmittedSummary, got {other:?}"),
        }

        // Immediate next callback at the same timestamp is suppressed again.
        assert_eq!(
            tracker.report_callback_error(CallbackErrorKind::Clock, &revoked_err, summary_t),
            CallbackLogOutcome::Suppressed
        );
        assert_eq!(
            tracker.maybe_emit_periodic_summary(summary_t + 10_000_000_000),
            None
        );

        // Recovery installs epoch 2's fresh episode, flushes remaining counts, and clears revoked.
        let ep2 = Arc::new(RevocationEpisode::new(src, 2));
        let flushed = tracker
            .install_epoch_episode(Arc::clone(&ep2))
            .expect("recovery summary");
        assert_eq!(flushed.epoch, 1);
        assert_eq!(flushed.reason, Some(Invalidation::SourceConflict));
        assert_eq!(flushed.remaining.clock, 1);
        assert_eq!(flushed.remaining.total(), 1);
        assert_eq!(flushed.episode_total, 1003);
        assert_eq!(tracker.revoked_epoch(), 0);

        let ep3 = Arc::new(RevocationEpisode::new(src, 3));
        assert_eq!(tracker.install_epoch_episode(ep3), None);
    }

    #[test]
    fn p2_02_callback_racing_initialisation_is_not_lost() {
        let src = [0x11; 16];
        let tracker = RevocationLogTracker::new(src);
        let ep1 = Arc::new(RevocationEpisode::new(src, 1));
        assert_eq!(tracker.install_epoch_episode(Arc::clone(&ep1)), None);

        // Step 1 of revocation: mark_revoking() runs before control.invalidate().
        ep1.mark_revoking();

        // Callback races BEFORE activate_episode() finishes!
        let revoked_err = PublicationError::Revoked {
            reason: Invalidation::DeadFork,
            revocation_epoch: 2,
        };
        let t0: u64 = 2_000_000_000;
        assert_eq!(
            tracker.report_callback_error(CallbackErrorKind::Account, &revoked_err, t0),
            CallbackLogOutcome::Suppressed
        );
        assert_eq!(
            tracker.report_callback_error(CallbackErrorKind::BankStatus, &revoked_err, t0 + 10),
            CallbackLogOutcome::Suppressed
        );

        // Now activate_episode() completes — MUST NOT zero out the 2 racing counts!
        tracker.activate_episode(
            Arc::clone(&ep1),
            2,
            Invalidation::DeadFork,
            "dead_slot_not_proven_unrelated_to_published",
            t0 + 20,
        );
        assert_eq!(tracker.episode_suppressed_total(), 2);

        // Recovery must report both racing callbacks intact.
        let ep2 = Arc::new(RevocationEpisode::new(src, 2));
        let flushed = tracker
            .install_epoch_episode(ep2)
            .expect("recovery summary includes racing callbacks");
        assert_eq!(flushed.remaining.account, 1);
        assert_eq!(flushed.remaining.bank_status, 1);
        assert_eq!(flushed.episode_total, 2);
    }

    #[test]
    fn p2_02_late_callback_during_recovery_does_not_bleed_into_next_episode() {
        let src = [0x22; 16];
        let tracker = RevocationLogTracker::new(src);
        let ep1 = Arc::new(RevocationEpisode::new(src, 1));
        assert_eq!(tracker.install_epoch_episode(Arc::clone(&ep1)), None);

        let t0: u64 = 3_000_000_000;
        tracker.activate_episode(
            Arc::clone(&ep1),
            2,
            Invalidation::LateData,
            "account_intake_after_fence_closed",
            t0,
        );

        let err1 = PublicationError::Revoked {
            reason: Invalidation::LateData,
            revocation_epoch: 2,
        };
        assert_eq!(
            tracker.report_callback_error(CallbackErrorKind::Account, &err1, t0 + 100),
            CallbackLogOutcome::Suppressed
        );

        // Epoch 2 registers and recovers.
        let ep2 = Arc::new(RevocationEpisode::new(src, 2));
        let flushed1 = tracker
            .install_epoch_episode(Arc::clone(&ep2))
            .expect("flush epoch 1");
        assert_eq!(flushed1.episode_total, 1);
        assert_eq!(tracker.revoked_epoch(), 0);

        // Late callback from epoch 1 arrives AFTER recovery while epoch 2 is healthy.
        assert_eq!(
            tracker.report_callback_error(CallbackErrorKind::Account, &err1, t0 + 200),
            CallbackLogOutcome::SuppressedStaleAfterRecovery
        );
        assert_eq!(ep2.episode_suppressed_total(), 0);

        // If epoch 2 later revokes, its counts MUST start cleanly at 0 (no bleed from epoch 1).
        tracker.activate_episode(
            Arc::clone(&ep2),
            2,
            Invalidation::ResourceLimit,
            "intake_bytes_budget_exhausted",
            t0 + 500,
        );
        assert_eq!(tracker.episode_suppressed_total(), 0);
        let err2 = PublicationError::Revoked {
            reason: Invalidation::ResourceLimit,
            revocation_epoch: 2,
        };
        assert_eq!(
            tracker.report_callback_error(CallbackErrorKind::DeadSlot, &err2, t0 + 600),
            CallbackLogOutcome::Suppressed
        );
        let flushed2 = tracker
            .on_shutdown_or_reload()
            .expect("flush epoch 2 on shutdown");
        assert_eq!(flushed2.epoch, 2);
        assert_eq!(flushed2.remaining.account, 0);
        assert_eq!(flushed2.remaining.dead_slot, 1);
        assert_eq!(flushed2.episode_total, 1);
    }

    #[test]
    fn shutdown_or_reload_while_revoked_flushes_once() {
        let src = [0xcd; 16];
        let tracker = RevocationLogTracker::new(src);
        let ep3 = Arc::new(RevocationEpisode::new(src, 3));
        assert_eq!(tracker.install_epoch_episode(Arc::clone(&ep3)), None);

        let t0: u64 = 5_000_000_000;
        tracker.activate_episode(
            ep3,
            2,
            Invalidation::DeadFork,
            "dead_slot_affects_chain",
            t0,
        );

        let err = PublicationError::Revoked {
            reason: Invalidation::DeadFork,
            revocation_epoch: 2,
        };
        assert_eq!(
            tracker.report_callback_error(CallbackErrorKind::Account, &err, t0 + 100),
            CallbackLogOutcome::Suppressed
        );
        assert_eq!(
            tracker.report_callback_error(CallbackErrorKind::BankStatus, &err, t0 + 200),
            CallbackLogOutcome::Suppressed
        );

        let flushed = tracker
            .on_shutdown_or_reload()
            .expect("reload/shutdown summary");
        assert_eq!(flushed.epoch, 3);
        assert_eq!(flushed.reason, Some(Invalidation::DeadFork));
        assert_eq!(flushed.remaining.account, 1);
        assert_eq!(flushed.remaining.bank_status, 1);
        assert_eq!(flushed.episode_total, 2);
        assert_eq!(tracker.on_shutdown_or_reload(), None);
    }

    #[test]
    fn d1_formats_bank_failure_context_on_revoked_warn_line() {
        let src = [0x42; 16];
        let parent_hash = [0x11; 32];
        let ctx = BankFailureContext {
            slot: 101,
            bank_id: 1010,
            parent_slot: Some(100),
            parent_last_blockhash: Some(parent_hash),
            pending_age_ms: 15_003,
            created_seen: true,
            processed_seen: true,
            blockmeta_seen: true,
            receipt_seen: false,
            gate_present: true,
            gate_closed: true,
            gate_drained: true,
            active_guards: 0,
            counts_ok: true,
            admitted_accounts: 4,
            retained_accounts: 4,
            observed_tx: 0,
            expected_tx: Some(0),
            observed_entries: 0,
            expected_entries: Some(0),
            ls_sysvar_mask: 0x0f,
            receipt_sysvar_mask: None,
            footer_required: false,
            footer_seen: false,
            receipt_footer_present: None,
            parent_completed: ParentCompletionState::Completed,
            head: Some((100, 1000)),
            pending_count: 2,
        };
        let line = format_revoked_warn_line(
            &src,
            7,
            2,
            Invalidation::CompletionTimeout,
            "bank_completion_deadline_exceeded",
            Some(&ctx),
        );
        assert!(line.contains("ls-b publication revoked:"));
        assert!(line.contains("reason=CompletionTimeout"));
        assert!(line.contains("trigger=bank_completion_deadline_exceeded"));
        assert!(line.contains("slot=101 bank_id=1010 parent_slot=100"));
        assert!(line.contains(&format!(
            "parent_hash={}",
            bs58::encode(parent_hash).into_string()
        )));
        assert!(line.contains("pending_age_ms=15003"));
        assert!(line.contains("unmet=[receipt]"));
        assert!(line.contains("parent_completed=completed"));
        assert!(line.contains("head=(100,1000)"));
        assert!(line.contains("pending_count=2"));

        let sparse_ctx = BankFailureContext {
            slot: 102,
            bank_id: 1020,
            parent_slot: Some(101),
            parent_last_blockhash: None,
            pending_age_ms: 15_000,
            created_seen: true,
            processed_seen: false,
            blockmeta_seen: false,
            receipt_seen: false,
            gate_present: false,
            gate_closed: false,
            gate_drained: false,
            active_guards: 0,
            counts_ok: false,
            admitted_accounts: 0,
            retained_accounts: 0,
            observed_tx: 0,
            expected_tx: None,
            observed_entries: 0,
            expected_entries: None,
            ls_sysvar_mask: 0,
            receipt_sysvar_mask: None,
            footer_required: false,
            footer_seen: false,
            receipt_footer_present: None,
            parent_completed: ParentCompletionState::NotEvaluated,
            head: None,
            pending_count: 1,
        };
        let sparse_line = format_revoked_warn_line(
            &src,
            7,
            2,
            Invalidation::CompletionTimeout,
            "bank_completion_deadline_exceeded",
            Some(&sparse_ctx),
        );
        assert!(sparse_line.contains("parent_hash=none"));
        assert!(sparse_line.contains("unmet=[processed,blockmeta,receipt,gate_drained,counts]"));
        assert!(sparse_line.contains("parent_completed=not_evaluated"));
        assert!(sparse_line.contains("head=none"));
    }
}
