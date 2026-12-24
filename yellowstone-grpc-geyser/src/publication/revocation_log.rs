//! Lock-free revocation WARN suppression, first-cause logging, and 60s summary tracker (I2).
//!
//! Guarantees:
//! - Exactly one WARN line is emitted per revocation transition, including `source`, `epoch`,
//!   `revocation_epoch`, `reason`, and the first-cause `trigger` check name.
//! - Subsequent per-callback errors while revoked perform only atomic counter increments and a
//!   relaxed timestamp load on the fast path (zero locks, zero blocking, zero heap allocations).
//! - At most one summary WARN line is emitted every 60 seconds while revoked, reporting suppressed
//!   counts broken down by callback kind.
//! - Exactly one INFO line is emitted when the source recovers (new epoch registered) or on
//!   plugin reload/shutdown while revoked, flushing any remaining suppressed counts.

use std::sync::atomic::{AtomicU64, Ordering};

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
    /// Revoked callback error suppressed and counted without emitting a log line.
    Suppressed,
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

/// Source-scoped, lock-free revocation logging and callback WARN suppression tracker.
#[derive(Debug)]
pub struct RevocationLogTracker {
    source_uuid: [u8; 16],
    revoked_epoch: AtomicU64,
    revoked_reason_code: AtomicU64,
    last_summary_mono_ns: AtomicU64,
    suppressed: [AtomicU64; CALLBACK_ERROR_KIND_COUNT],
    episode_suppressed_total: AtomicU64,
}

impl RevocationLogTracker {
    #[must_use]
    pub const fn new(source_uuid: [u8; 16]) -> Self {
        Self {
            source_uuid,
            revoked_epoch: AtomicU64::new(0),
            revoked_reason_code: AtomicU64::new(0),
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

    /// Records a first-time revocation transition for `coverage_epoch` and emits the one-time
    /// first-cause WARN line containing source, epoch, revocation_epoch, reason, and trigger.
    pub fn on_epoch_revoked(
        &self,
        coverage_epoch: u64,
        revocation_epoch: u64,
        reason: Invalidation,
        trigger: &'static str,
        now_mono_ns: u64,
    ) {
        // Flush any unemitted counts from an earlier revoked epoch before starting a new episode.
        let prev_epoch = self.revoked_epoch.load(Ordering::Acquire);
        if prev_epoch != 0 && prev_epoch != coverage_epoch {
            let _ = self.on_shutdown_or_reload_inner("superseded_revoked_epoch");
        }

        for counter in &self.suppressed {
            counter.store(0, Ordering::Release);
        }
        self.episode_suppressed_total.store(0, Ordering::Release);
        self.revoked_reason_code
            .store(reason.code(), Ordering::Release);
        self.last_summary_mono_ns
            .store(now_mono_ns, Ordering::Release);
        self.revoked_epoch.store(coverage_epoch, Ordering::Release);

        log::warn!(
            "ls-b publication revoked: source={} epoch={} revocation_epoch={} reason={:?} trigger={}",
            format_source_dir_name(&self.source_uuid),
            coverage_epoch,
            revocation_epoch,
            reason,
            trigger,
        );
    }

    /// Reports a callback error on the hot path with zero locks and zero per-callback allocations.
    pub fn report_callback_error(
        &self,
        kind: CallbackErrorKind,
        err: &PublicationError,
        now_mono_ns: u64,
    ) -> CallbackLogOutcome {
        let revoked_ep = self.revoked_epoch.load(Ordering::Acquire);
        let is_revoked_err = matches!(err, PublicationError::Revoked { .. });
        if !is_revoked_err && revoked_ep == 0 {
            log::warn!(
                "ls-b publication {} intake failed: source={} err={err}",
                kind.as_str(),
                format_source_dir_name(&self.source_uuid),
            );
            return CallbackLogOutcome::LoggedNonRevoked;
        }

        // Lock-free atomic count increment (zero blocking, zero allocation).
        self.suppressed[kind as usize].fetch_add(1, Ordering::Relaxed);
        self.episode_suppressed_total
            .fetch_add(1, Ordering::Relaxed);

        if let Some((epoch, reason, window, episode_total)) =
            self.try_claim_summary_window(now_mono_ns)
        {
            self.log_summary_line(epoch, reason, window, episode_total);
            return CallbackLogOutcome::EmittedSummary {
                epoch,
                reason,
                window,
                episode_total,
            };
        }

        CallbackLogOutcome::Suppressed
    }

    /// Periodic worker-side check so suppressed counts flush at the 60s cadence even if callbacks
    /// become sparse while revoked. Shares the exact same CAS timestamp gate as callback reports.
    pub fn maybe_emit_periodic_summary(&self, now_mono_ns: u64) -> Option<SuppressedCounts> {
        let (epoch, reason, window, episode_total) = self.try_claim_summary_window(now_mono_ns)?;
        self.log_summary_line(epoch, reason, window, episode_total);
        Some(window)
    }

    /// Emits one recovery INFO line when a new coverage epoch is registered after revocation.
    pub fn on_recovered(&self, new_epoch: u64) -> Option<RevocationFlushSummary> {
        let prev_epoch = self.revoked_epoch.swap(0, Ordering::AcqRel);
        if prev_epoch == 0 {
            return None;
        }
        let reason = Invalidation::from_code(self.revoked_reason_code.swap(0, Ordering::AcqRel));
        self.last_summary_mono_ns.store(0, Ordering::Release);
        let remaining = self.drain_window_counts();
        let episode_total = self.episode_suppressed_total.swap(0, Ordering::AcqRel);
        log::info!(
            "ls-b publication recovered: source={} prev_epoch={} new_epoch={} prev_reason={:?} suppressed_since_last_summary={} suppressed_total={} by_kind=(account={}, bank_status={}, dead_slot={}, cleared_bank={}, tx={}, entry={}, block_meta={}, block_footer={}, clock={})",
            format_source_dir_name(&self.source_uuid),
            prev_epoch,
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
        Some(RevocationFlushSummary {
            epoch: prev_epoch,
            reason,
            remaining,
            episode_total,
        })
    }

    /// Emits one reload/shutdown INFO line if the producer is unloading while revoked.
    pub fn on_shutdown_or_reload(&self) -> Option<RevocationFlushSummary> {
        self.on_shutdown_or_reload_inner("reload_or_shutdown")
    }

    fn on_shutdown_or_reload_inner(&self, phase: &'static str) -> Option<RevocationFlushSummary> {
        let prev_epoch = self.revoked_epoch.swap(0, Ordering::AcqRel);
        if prev_epoch == 0 {
            return None;
        }
        let reason = Invalidation::from_code(self.revoked_reason_code.swap(0, Ordering::AcqRel));
        self.last_summary_mono_ns.store(0, Ordering::Release);
        let remaining = self.drain_window_counts();
        let episode_total = self.episode_suppressed_total.swap(0, Ordering::AcqRel);
        log::info!(
            "ls-b publication {} while revoked: source={} epoch={} reason={:?} suppressed_since_last_summary={} suppressed_total={} by_kind=(account={}, bank_status={}, dead_slot={}, cleared_bank={}, tx={}, entry={}, block_meta={}, block_footer={}, clock={})",
            phase,
            format_source_dir_name(&self.source_uuid),
            prev_epoch,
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
        Some(RevocationFlushSummary {
            epoch: prev_epoch,
            reason,
            remaining,
            episode_total,
        })
    }

    /// Returns current suppressed total for the active revoked episode (lock-free diagnostic).
    #[must_use]
    pub fn episode_suppressed_total(&self) -> u64 {
        self.episode_suppressed_total.load(Ordering::Relaxed)
    }

    /// Returns currently tracked revoked epoch (`0` when not in revoked suppression).
    #[must_use]
    pub fn revoked_epoch(&self) -> u64 {
        self.revoked_epoch.load(Ordering::Acquire)
    }

    fn try_claim_summary_window(
        &self,
        now_mono_ns: u64,
    ) -> Option<(u64, Option<Invalidation>, SuppressedCounts, u64)> {
        if now_mono_ns == 0 {
            return None;
        }
        let epoch = self.revoked_epoch.load(Ordering::Acquire);
        if epoch == 0 {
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
        let reason = Invalidation::from_code(self.revoked_reason_code.load(Ordering::Acquire));
        let episode_total = self.episode_suppressed_total.load(Ordering::Relaxed);
        Some((epoch, reason, window, episode_total))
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
        epoch: u64,
        reason: Option<Invalidation>,
        window: SuppressedCounts,
        episode_total: u64,
    ) {
        log::warn!(
            "ls-b publication revoked summary: source={} epoch={} reason={:?} suppressed_window={} suppressed_total={} by_kind=(account={}, bank_status={}, dead_slot={}, cleared_bank={}, tx={}, entry={}, block_meta={}, block_footer={}, clock={})",
            format_source_dir_name(&self.source_uuid),
            epoch,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppresses_per_callback_warns_emits_at_most_once_per_60s_and_flushes_on_recovery() {
        let tracker = RevocationLogTracker::new([0xab; 16]);
        let t0: u64 = 1_000_000_000;
        tracker.on_epoch_revoked(
            1,
            2,
            Invalidation::SourceConflict,
            "bootstrap_verified_publication",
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

        // Recovery flushes remaining counts and clears revoked state.
        let flushed = tracker.on_recovered(2).expect("recovery summary");
        assert_eq!(flushed.epoch, 1);
        assert_eq!(flushed.reason, Some(Invalidation::SourceConflict));
        assert_eq!(flushed.remaining.clock, 1);
        assert_eq!(flushed.remaining.total(), 1);
        assert_eq!(flushed.episode_total, 1003);
        assert_eq!(tracker.revoked_epoch(), 0);
        assert_eq!(tracker.on_recovered(3), None);
    }

    #[test]
    fn shutdown_or_reload_while_revoked_flushes_once() {
        let tracker = RevocationLogTracker::new([0xcd; 16]);
        let t0: u64 = 5_000_000_000;
        tracker.on_epoch_revoked(3, 2, Invalidation::DeadFork, "dead_slot_affects_chain", t0);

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
}
