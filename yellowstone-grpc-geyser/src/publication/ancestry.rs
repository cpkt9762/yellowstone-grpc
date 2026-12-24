//! Source-level bounded ancestry ledger for LS-B `BootstrapRoot` parent resolution (I1 / P1-01 / P2-03).
//!
//! Lives for the full lifetime of a [`crate::publication::PublicationProducer`] independent of any
//! registration or coverage epoch. Captures `Rooted` status events and completed `BlockMeta`
//! identities via a non-blocking bounded channel so `BootstrapRoot` at `F = S + 1` (whose parent
//! `F.parent_slot <= activation_slot_exclusive` predates registration) can prove its unique rooted
//! `parent_bank_id` without altering covered-slot epoch intake semantics.
//!
//! Fail-closed completeness invariants (P1-01):
//! - Any channel send failure (`Full` or `Disconnected`) records a sticky, epoch-independent loss
//!   marker in [`AncestryLossState`] that normal subsequent events cannot clear. While the queried
//!   slot is covered by any loss marker (or until the 1024-slot root window has moved strictly
//!   past the highest lost slot), [`SourceAncestryLedger::resolve_rooted_parent`] returns `None`.
//! - Capacity eviction always runs strictly BEFORE insertion (never exceeding caps transiently)
//!   and removes an entire slot atomically (both `roots` and every sibling in `blockmetas` for
//!   that slot), advancing `unprovable_capacity_floor` so partial sibling sets can never exist or
//!   prove uniqueness.
//!
//! Fixed physical memory budget (P2-03):
//! - Bounded by [`SOURCE_ANCESTRY_LEDGER_MEMORY_BUDGET_BYTES`] (2 MiB) across the pre-allocated
//!   4096-slot bounded channel, worst-case 50%-occupancy `BTreeMap` nodes for `roots` (max 1025)
//!   and `blockmetas` (max 4096), and 2-node insert split peaks (computed worst-case bound verified
//!   at compile time by `const _` assertion and by unit tests).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crossbeam_channel::{Sender, TrySendError};

/// Retention window in slots behind the newest observed `Rooted` slot.
///
/// Entries strictly older than `newest_root_slot.saturating_sub(SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW)`
/// are evicted automatically.
pub const SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW: u64 = 1024;

/// Hard upper bound on retained `roots` entries (exact inclusive width of the 1024-slot window).
pub const SOURCE_ANCESTRY_LEDGER_MAX_ROOTS: usize =
    (SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW as usize) + 1;

/// Hard upper bound on retained `blockmetas` entries across all retained slots.
///
/// Enforced strictly BEFORE insertion via whole-slot eviction so `blockmetas.len()` never exceeds
/// this cap even transiently.
pub const SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES: usize = 4096;

/// Bounded lock-free callback-to-worker channel capacity for ancestry ledger events.
///
/// Callbacks push `Copy` events via `try_send` with zero heap allocation and zero blocking.
pub const SOURCE_ANCESTRY_LEDGER_CHANNEL_CAP: usize = 4096;

/// Standalone source-level fixed physical memory ceiling for the ancestry ledger subsystem
/// (2 MiB), covering channel pre-allocation, worst-case 50%-occupancy `BTreeMap` nodes for both
/// `roots` and `blockmetas`, and transient 2-node B-tree split peaks on insert (P2-03).
pub const SOURCE_ANCESTRY_LEDGER_MEMORY_BUDGET_BYTES: u64 = 2 * 1024 * 1024;

// Rust `std::collections::BTreeMap` uses `B = 6` (`CAPACITY = 11`, worst-case non-root occupancy
// `MIN_LEN = 5`, up to `2*B = 12` child pointers plus parent/len/allocator metadata per node).
const BTREE_NODE_CAPACITY: usize = 11;
const BTREE_NODE_MIN_OCCUPANCY: usize = 5;
const BTREE_NODE_FIXED_OVERHEAD_BYTES: usize = 12 * std::mem::size_of::<usize>() + 32;
const BTREE_INSERT_SPLIT_PEAK_NODES: usize = 2;
const CHANNEL_SLOT_OVERHEAD_BYTES: usize = 64;
const CHANNEL_CONTROL_OVERHEAD_BYTES: usize = 4096;

/// Non-allocating event fed from producer callbacks into the worker-owned [`SourceAncestryLedger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AncestryLedgerEvent {
    Rooted {
        slot: u64,
        bank_id: u64,
        parent_slot: Option<u64>,
    },
    BlockMeta {
        slot: u64,
        bank_id: u64,
        blockhash: [u8; 32],
        parent_slot: u64,
        parent_blockhash: [u8; 32],
    },
}

impl AncestryLedgerEvent {
    #[must_use]
    pub(crate) const fn slot(self) -> u64 {
        match self {
            Self::Rooted { slot, .. } | Self::BlockMeta { slot, .. } => slot,
        }
    }
}

/// Sticky, epoch-independent, lock-free channel-loss marker shared between callbacks and the
/// worker-owned [`SourceAncestryLedger`].
///
/// Normal subsequent events NEVER clear a recorded loss. A `channel_closed` loss permanently
/// marks the entire ledger unprovable. A `channel_full` loss marks all slots `<= max_lost_slot`
/// permanently unprovable and taints the entire ledger until `newest_root_slot` advances strictly
/// past `max_lost_slot + SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW`.
#[derive(Debug, Default)]
pub struct AncestryLossState {
    has_loss: AtomicBool,
    channel_closed: AtomicBool,
    max_lost_slot: AtomicU64,
    dropped_events: AtomicU64,
}

impl AncestryLossState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            has_loss: AtomicBool::new(false),
            channel_closed: AtomicBool::new(false),
            max_lost_slot: AtomicU64::new(0),
            dropped_events: AtomicU64::new(0),
        }
    }

    /// Records a channel-full drop for `slot` (non-blocking, lock-free, sticky).
    pub fn record_channel_full(&self, slot: u64) {
        self.max_lost_slot.fetch_max(slot, Ordering::AcqRel);
        self.dropped_events.fetch_add(1, Ordering::Relaxed);
        self.has_loss.store(true, Ordering::Release);
    }

    /// Records a closed/disconnected channel (permanent whole-ledger taint).
    pub fn record_channel_closed(&self) {
        self.dropped_events.fetch_add(1, Ordering::Relaxed);
        self.channel_closed.store(true, Ordering::Release);
        self.has_loss.store(true, Ordering::Release);
    }

    /// Returns whether `parent_slot` is covered by any recorded channel loss given the ledger's
    /// current `newest_root_slot`.
    #[must_use]
    pub fn is_slot_tainted(&self, parent_slot: u64, newest_root_slot: Option<u64>) -> bool {
        if self.channel_closed.load(Ordering::Acquire) {
            return true;
        }
        if !self.has_loss.load(Ordering::Acquire) {
            return false;
        }
        let max_lost = self.max_lost_slot.load(Ordering::Acquire);
        if parent_slot <= max_lost {
            return true;
        }
        // Keep the entire ledger tainted until the 1024-slot root window has completely moved
        // past `max_lost`, because a dropped Rooted/BlockMeta event can affect window completeness.
        match newest_root_slot {
            Some(newest) => newest <= max_lost.saturating_add(SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW),
            None => true,
        }
    }

    #[must_use]
    pub fn has_loss(&self) -> bool {
        self.has_loss.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events.load(Ordering::Relaxed)
    }
}

/// Non-blocking callback-side helper that sends an ancestry event and records any `Full` or
/// `Disconnected` failure into the sticky [`AncestryLossState`] (P1-01).
pub(crate) fn send_ancestry_event(
    tx: &Sender<AncestryLedgerEvent>,
    loss_state: &AncestryLossState,
    event: AncestryLedgerEvent,
) {
    match tx.try_send(event) {
        Ok(()) => {}
        Err(TrySendError::Full(ev)) => loss_state.record_channel_full(ev.slot()),
        Err(TrySendError::Disconnected(_)) => loss_state.record_channel_closed(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlockMetaIdentity {
    blockhash: [u8; 32],
    parent_slot: u64,
    parent_blockhash: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootSlotRecord {
    Unique {
        bank_id: u64,
        parent_slot: Option<u64>,
    },
    Ambiguous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockMetaSlotRecord {
    Unique(BlockMetaIdentity),
    Ambiguous,
}

const fn btree_worst_case_bytes(entry_count: usize, key_bytes: usize, val_bytes: usize) -> u64 {
    let node_bytes =
        BTREE_NODE_CAPACITY * (key_bytes + val_bytes) + BTREE_NODE_FIXED_OVERHEAD_BYTES;
    let mut total_nodes = 0usize;
    if entry_count > 0 {
        // Worst-case 50%-fill leaf nodes (`MIN_LEN = 5`) plus all internal levels above them
        // (each internal node has at least `B = 6 = MIN_LEN + 1` children).
        let mut level_nodes = entry_count.div_ceil(BTREE_NODE_MIN_OCCUPANCY);
        total_nodes += level_nodes;
        while level_nodes > 1 {
            level_nodes = level_nodes.div_ceil(BTREE_NODE_MIN_OCCUPANCY + 1);
            total_nodes += level_nodes;
        }
    }
    let peak_nodes = total_nodes + BTREE_INSERT_SPLIT_PEAK_NODES;
    (peak_nodes as u64) * (node_bytes as u64)
}

/// Exact pre-allocated bounded channel bytes (`SOURCE_ANCESTRY_LEDGER_CHANNEL_CAP` slots + control).
#[must_use]
pub const fn source_ancestry_channel_prealloc_bytes() -> u64 {
    let slot_bytes = std::mem::size_of::<AncestryLedgerEvent>() + CHANNEL_SLOT_OVERHEAD_BYTES;
    (SOURCE_ANCESTRY_LEDGER_CHANNEL_CAP as u64) * (slot_bytes as u64)
        + (CHANNEL_CONTROL_OVERHEAD_BYTES as u64)
}

/// Computed worst-case physical memory bound in bytes for the full ancestry ledger subsystem
/// (pre-allocated channel + full `roots` BTreeMap at 50% fill + full `blockmetas` BTreeMap at
/// 50% fill + 2-node insert split peaks + struct overhead; P2-03).
#[must_use]
pub const fn source_ancestry_ledger_worst_case_bytes() -> u64 {
    let channel_bytes = source_ancestry_channel_prealloc_bytes();
    let roots_bytes = btree_worst_case_bytes(
        SOURCE_ANCESTRY_LEDGER_MAX_ROOTS,
        std::mem::size_of::<u64>(),
        std::mem::size_of::<RootSlotRecord>(),
    );
    let blockmetas_bytes = btree_worst_case_bytes(
        SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES,
        std::mem::size_of::<(u64, u64)>(),
        std::mem::size_of::<BlockMetaSlotRecord>(),
    );
    let structs_bytes = (std::mem::size_of::<SourceAncestryLedger>()
        + std::mem::size_of::<AncestryLossState>()) as u64;
    channel_bytes + roots_bytes + blockmetas_bytes + structs_bytes
}

const _: () = {
    assert!(
        source_ancestry_ledger_worst_case_bytes() <= SOURCE_ANCESTRY_LEDGER_MEMORY_BUDGET_BYTES
    );
};

/// Bounded, source-level ledger of observed `Rooted` banks and `BlockMeta` identities.
#[derive(Debug)]
pub struct SourceAncestryLedger {
    newest_root_slot: Option<u64>,
    /// Highest slot evicted due to capacity (rather than normal root-window expiration).
    /// Any slot `<= unprovable_capacity_floor` is permanently unprovable and cannot be
    /// partially repopulated.
    unprovable_capacity_floor: Option<u64>,
    loss_state: Arc<AncestryLossState>,
    roots: BTreeMap<u64, RootSlotRecord>,
    blockmetas: BTreeMap<(u64, u64), BlockMetaSlotRecord>,
}

impl Default for SourceAncestryLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceAncestryLedger {
    #[must_use]
    pub fn new() -> Self {
        Self::with_loss_state(Arc::new(AncestryLossState::new()))
    }

    #[must_use]
    pub const fn with_loss_state(loss_state: Arc<AncestryLossState>) -> Self {
        Self {
            newest_root_slot: None,
            unprovable_capacity_floor: None,
            loss_state,
            roots: BTreeMap::new(),
            blockmetas: BTreeMap::new(),
        }
    }

    #[must_use]
    pub const fn loss_state(&self) -> &Arc<AncestryLossState> {
        &self.loss_state
    }

    /// Conservative live byte footprint including the pre-allocated channel, current `roots` and
    /// `blockmetas` BTreeMap nodes (50%-fill worst case + insert split peak), and struct overhead.
    #[must_use]
    pub fn live_estimated_bytes_with_channel(&self) -> u64 {
        let channel_bytes = source_ancestry_channel_prealloc_bytes();
        let roots_bytes = btree_worst_case_bytes(
            self.roots.len(),
            std::mem::size_of::<u64>(),
            std::mem::size_of::<RootSlotRecord>(),
        );
        let blockmetas_bytes = btree_worst_case_bytes(
            self.blockmetas.len(),
            std::mem::size_of::<(u64, u64)>(),
            std::mem::size_of::<BlockMetaSlotRecord>(),
        );
        let structs_bytes =
            (std::mem::size_of::<Self>() + std::mem::size_of::<AncestryLossState>()) as u64;
        channel_bytes + roots_bytes + blockmetas_bytes + structs_bytes
    }

    pub(crate) fn apply_event(&mut self, event: AncestryLedgerEvent) {
        match event {
            AncestryLedgerEvent::Rooted {
                slot,
                bank_id,
                parent_slot,
            } => self.record_rooted(slot, bank_id, parent_slot),
            AncestryLedgerEvent::BlockMeta {
                slot,
                bank_id,
                blockhash,
                parent_slot,
                parent_blockhash,
            } => self.record_blockmeta(slot, bank_id, blockhash, parent_slot, parent_blockhash),
        }
    }

    /// Records a `Rooted(slot, bank_id, parent_slot)` observation.
    ///
    /// Evicts strictly BEFORE inserting any new entry so `roots.len()` never transiently exceeds
    /// [`SOURCE_ANCESTRY_LEDGER_MAX_ROOTS`]. Conflicting `Rooted` events at the same slot mark
    /// the slot ambiguous (fail closed).
    pub fn record_rooted(&mut self, slot: u64, bank_id: u64, parent_slot: Option<u64>) {
        if self.is_below_floor(slot) {
            return;
        }
        self.newest_root_slot = Some(self.newest_root_slot.map_or(slot, |cur| cur.max(slot)));
        self.prune_root_window();

        if self.is_capacity_unprovable(slot) {
            return;
        }

        if let Some(entry) = self.roots.get_mut(&slot) {
            match *entry {
                RootSlotRecord::Unique {
                    bank_id: cur_bid,
                    parent_slot: cur_parent,
                } => {
                    let parent_conflict =
                        cur_parent.is_some() && parent_slot.is_some() && cur_parent != parent_slot;
                    if cur_bid != bank_id || parent_conflict {
                        *entry = RootSlotRecord::Ambiguous;
                    } else if cur_parent.is_none() && parent_slot.is_some() {
                        *entry = RootSlotRecord::Unique {
                            bank_id: cur_bid,
                            parent_slot,
                        };
                    }
                }
                RootSlotRecord::Ambiguous => {}
            }
            return;
        }

        // P2-03: evict whole older slots strictly BEFORE insertion so cap is never exceeded.
        if !self.ensure_root_capacity_before_insert(slot) {
            return;
        }
        self.roots.insert(
            slot,
            RootSlotRecord::Unique {
                bank_id,
                parent_slot,
            },
        );
    }

    /// Records a completed `BlockMeta` identity `(slot, bank_id, blockhash, parent_slot, parent_blockhash)`.
    ///
    /// Evicts strictly BEFORE inserting any new entry so `blockmetas.len()` never transiently
    /// exceeds [`SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES`]. Conflicting `BlockMeta` payloads for the
    /// same `(slot, bank_id)` mark that entry ambiguous.
    pub fn record_blockmeta(
        &mut self,
        slot: u64,
        bank_id: u64,
        blockhash: [u8; 32],
        parent_slot: u64,
        parent_blockhash: [u8; 32],
    ) {
        if self.is_below_floor(slot) || self.is_capacity_unprovable(slot) {
            return;
        }
        let incoming = BlockMetaIdentity {
            blockhash,
            parent_slot,
            parent_blockhash,
        };
        if let Some(entry) = self.blockmetas.get_mut(&(slot, bank_id)) {
            match *entry {
                BlockMetaSlotRecord::Unique(existing) => {
                    if existing != incoming {
                        *entry = BlockMetaSlotRecord::Ambiguous;
                    }
                }
                BlockMetaSlotRecord::Ambiguous => {}
            }
            return;
        }

        // P2-03: evict whole older slots strictly BEFORE insertion so cap is never exceeded.
        if !self.ensure_blockmeta_capacity_before_insert(slot) {
            return;
        }
        self.blockmetas
            .insert((slot, bank_id), BlockMetaSlotRecord::Unique(incoming));
    }

    /// Resolves a unique rooted parent bank at `parent_slot` whose recorded `BlockMeta` blockhash
    /// equals `expected_parent_blockhash`.
    ///
    /// Returns `None` (fail closed) if:
    /// - `parent_slot` is covered by any channel loss marker in [`AncestryLossState`];
    /// - `parent_slot` is at or below `unprovable_capacity_floor` or expired out of the root window;
    /// - `parent_slot` is unrooted, missing `BlockMeta`, mismatched in blockhash, or ambiguous
    ///   (conflicting roots, conflicting `BlockMeta` for the same bank, or another bank at
    ///   `parent_slot` with the same `expected_parent_blockhash`).
    #[must_use]
    pub fn resolve_rooted_parent(
        &self,
        parent_slot: u64,
        expected_parent_blockhash: [u8; 32],
    ) -> Option<u64> {
        if self
            .loss_state
            .is_slot_tainted(parent_slot, self.newest_root_slot)
        {
            return None;
        }
        if self.is_below_floor(parent_slot) || self.is_capacity_unprovable(parent_slot) {
            return None;
        }

        let rooted_bank_id = match self.roots.get(&parent_slot)? {
            RootSlotRecord::Unique { bank_id, .. } => *bank_id,
            RootSlotRecord::Ambiguous => return None,
        };

        match self.blockmetas.get(&(parent_slot, rooted_bank_id))? {
            BlockMetaSlotRecord::Unique(meta) if meta.blockhash == expected_parent_blockhash => {}
            _ => return None,
        }

        // Fail closed if any sibling bank at `parent_slot` has an ambiguous BlockMeta or shares
        // the exact same blockhash.
        for (&(_, other_bank_id), record) in self
            .blockmetas
            .range((parent_slot, 0)..=(parent_slot, u64::MAX))
        {
            if other_bank_id == rooted_bank_id {
                continue;
            }
            match *record {
                BlockMetaSlotRecord::Ambiguous => return None,
                BlockMetaSlotRecord::Unique(other)
                    if other.blockhash == expected_parent_blockhash =>
                {
                    return None;
                }
                BlockMetaSlotRecord::Unique(_) => {}
            }
        }

        Some(rooted_bank_id)
    }

    #[must_use]
    pub const fn newest_root_slot(&self) -> Option<u64> {
        self.newest_root_slot
    }

    #[must_use]
    pub const fn unprovable_capacity_floor(&self) -> Option<u64> {
        self.unprovable_capacity_floor
    }

    #[must_use]
    pub fn rooted_len(&self) -> usize {
        self.roots.len()
    }

    #[must_use]
    pub fn blockmeta_len(&self) -> usize {
        self.blockmetas.len()
    }

    const fn is_below_floor(&self, slot: u64) -> bool {
        match self.newest_root_slot {
            Some(newest) => slot < newest.saturating_sub(SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW),
            None => false,
        }
    }

    const fn is_capacity_unprovable(&self, slot: u64) -> bool {
        match self.unprovable_capacity_floor {
            Some(floor) => slot <= floor,
            None => false,
        }
    }

    fn prune_root_window(&mut self) {
        if let Some(newest) = self.newest_root_slot {
            let floor = newest.saturating_sub(SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW);
            self.roots.retain(|&s, _| s >= floor);
            self.blockmetas.retain(|&(s, _), _| s >= floor);
        }
    }

    /// Evicts an entire slot atomically from BOTH `roots` and `blockmetas` without extra heap
    /// allocation and advances `unprovable_capacity_floor` so a partial sibling set can never
    /// survive or be repopulated (P1-01 / P2-03).
    fn evict_whole_slot_for_capacity(&mut self, slot: u64) {
        self.roots.remove(&slot);
        while let Some((&key, _)) = self.blockmetas.range((slot, 0)..=(slot, u64::MAX)).next() {
            self.blockmetas.remove(&key);
        }
        self.unprovable_capacity_floor = Some(
            self.unprovable_capacity_floor
                .map_or(slot, |cur| cur.max(slot)),
        );
    }

    fn ensure_root_capacity_before_insert(&mut self, incoming_slot: u64) -> bool {
        while self.roots.len() >= SOURCE_ANCESTRY_LEDGER_MAX_ROOTS {
            let Some(&oldest_slot) = self.roots.keys().next() else {
                break;
            };
            if oldest_slot >= incoming_slot {
                self.evict_whole_slot_for_capacity(incoming_slot);
                return false;
            }
            self.evict_whole_slot_for_capacity(oldest_slot);
        }
        !self.is_capacity_unprovable(incoming_slot)
    }

    fn ensure_blockmeta_capacity_before_insert(&mut self, incoming_slot: u64) -> bool {
        while self.blockmetas.len() >= SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES {
            let Some(&(oldest_slot, _)) = self.blockmetas.keys().next() else {
                break;
            };
            if oldest_slot >= incoming_slot {
                // Incoming slot itself cannot fit without dropping its own siblings (or is older
                // than all retained slots): evict the whole incoming slot and mark unprovable.
                self.evict_whole_slot_for_capacity(incoming_slot);
                return false;
            }
            self.evict_whole_slot_for_capacity(oldest_slot);
        }
        !self.is_capacity_unprovable(incoming_slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_unique_rooted_parent_with_matching_blockhash_in_either_order() {
        let mut ledger = SourceAncestryLedger::new();
        // BlockMeta before Rooted.
        ledger.record_blockmeta(100, 1001, [0xaa; 32], 99, [0x99; 32]);
        assert_eq!(ledger.resolve_rooted_parent(100, [0xaa; 32]), None);
        ledger.record_rooted(100, 1001, Some(99));
        assert_eq!(ledger.resolve_rooted_parent(100, [0xaa; 32]), Some(1001));
        assert_eq!(ledger.resolve_rooted_parent(100, [0xbb; 32]), None);

        // Rooted before BlockMeta.
        ledger.record_rooted(101, 2002, Some(100));
        assert_eq!(ledger.resolve_rooted_parent(101, [0xcc; 32]), None);
        ledger.record_blockmeta(101, 2002, [0xcc; 32], 100, [0xaa; 32]);
        assert_eq!(ledger.resolve_rooted_parent(101, [0xcc; 32]), Some(2002));
    }

    #[test]
    fn competing_fork_with_distinct_blockhash_does_not_block_unique_rooted_resolution() {
        let mut ledger = SourceAncestryLedger::new();
        ledger.record_blockmeta(100, 10, [0x10; 32], 99, [0x99; 32]);
        ledger.record_blockmeta(100, 11, [0x11; 32], 99, [0x99; 32]);
        ledger.record_rooted(100, 11, Some(99));

        assert_eq!(ledger.resolve_rooted_parent(100, [0x11; 32]), Some(11));
        assert_eq!(ledger.resolve_rooted_parent(100, [0x10; 32]), None);
    }

    #[test]
    fn rejects_ambiguous_roots_and_duplicate_blockhash_siblings() {
        // Conflicting Rooted banks at the same slot.
        let mut ledger = SourceAncestryLedger::new();
        ledger.record_blockmeta(200, 1, [0x01; 32], 199, [0x00; 32]);
        ledger.record_rooted(200, 1, Some(199));
        ledger.record_rooted(200, 2, Some(199));
        assert_eq!(ledger.resolve_rooted_parent(200, [0x01; 32]), None);

        // Two banks at the same slot sharing identical blockhash.
        let mut ledger2 = SourceAncestryLedger::new();
        ledger2.record_blockmeta(201, 10, [0x42; 32], 200, [0x01; 32]);
        ledger2.record_blockmeta(201, 20, [0x42; 32], 200, [0x01; 32]);
        ledger2.record_rooted(201, 10, Some(200));
        assert_eq!(ledger2.resolve_rooted_parent(201, [0x42; 32]), None);

        // Conflicting BlockMeta for the same (slot, bank_id).
        let mut ledger3 = SourceAncestryLedger::new();
        ledger3.record_blockmeta(202, 30, [0x55; 32], 201, [0x42; 32]);
        ledger3.record_blockmeta(202, 30, [0x56; 32], 201, [0x42; 32]);
        ledger3.record_rooted(202, 30, Some(201));
        assert_eq!(ledger3.resolve_rooted_parent(202, [0x55; 32]), None);
    }

    #[test]
    fn prunes_entries_older_than_slot_window_and_enforces_hard_cap() {
        let mut ledger = SourceAncestryLedger::new();
        ledger.record_blockmeta(10, 10, [0x10; 32], 9, [0x09; 32]);
        ledger.record_rooted(10, 10, Some(9));

        let newest = 10 + SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW + 5;
        ledger.record_blockmeta(newest, newest, [0x99; 32], newest - 1, [0x98; 32]);
        ledger.record_rooted(newest, newest, Some(newest - 1));

        assert_eq!(ledger.resolve_rooted_parent(10, [0x10; 32]), None);
        assert_eq!(
            ledger.resolve_rooted_parent(newest, [0x99; 32]),
            Some(newest)
        );

        // Hard entry cap even when no new root advances.
        let mut unrooted = SourceAncestryLedger::new();
        for i in 0..(SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES as u64 + 25) {
            unrooted.record_blockmeta(10_000 + i, i, [1u8; 32], 9_999 + i, [0u8; 32]);
            assert!(unrooted.blockmeta_len() <= SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES);
        }
        assert_eq!(unrooted.blockmeta_len(), SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES);
    }

    #[test]
    fn p1_01_channel_loss_refuses_resolution_even_when_prior_root_and_meta_exist() {
        let loss = Arc::new(AncestryLossState::new());
        let mut ledger = SourceAncestryLedger::with_loss_state(Arc::clone(&loss));

        // Slot 500 already has a matching Rooted + BlockMeta.
        ledger.record_blockmeta(500, 5001, [0x50; 32], 499, [0x49; 32]);
        ledger.record_rooted(500, 5001, Some(499));
        assert_eq!(ledger.resolve_rooted_parent(500, [0x50; 32]), Some(5001));

        // Simulate channel-full drop of a conflicting Rooted / same-hash sibling at slot 500.
        loss.record_channel_full(500);
        assert_eq!(ledger.resolve_rooted_parent(500, [0x50; 32]), None);

        // Normal subsequent events at slot 501 cannot clear the sticky loss marker while within
        // the 1024-slot window.
        ledger.record_blockmeta(501, 5011, [0x51; 32], 500, [0x50; 32]);
        ledger.record_rooted(501, 5011, Some(500));
        assert_eq!(ledger.resolve_rooted_parent(500, [0x50; 32]), None);
        assert_eq!(ledger.resolve_rooted_parent(501, [0x51; 32]), None);

        // Only after newest_root_slot moves strictly past `max_lost_slot + 1024` can a strictly
        // newer slot resolve; slot 500 itself remains permanently unprovable.
        let cleared_slot = 500 + SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW + 1;
        ledger.record_blockmeta(cleared_slot, 9001, [0x90; 32], cleared_slot - 1, [0x8f; 32]);
        ledger.record_rooted(cleared_slot, 9001, Some(cleared_slot - 1));
        assert_eq!(ledger.resolve_rooted_parent(500, [0x50; 32]), None);
        assert_eq!(
            ledger.resolve_rooted_parent(cleared_slot, [0x90; 32]),
            Some(9001)
        );

        // A closed channel permanently taints the entire ledger regardless of slot advancement.
        loss.record_channel_closed();
        assert_eq!(ledger.resolve_rooted_parent(cleared_slot, [0x90; 32]), None);
    }

    #[test]
    fn p1_01_full_channel_drop_of_conflicting_sibling_or_root_refuses_resolution() {
        // Real bounded channel: capacity 2 holds the initial BlockMeta + Rooted for slot 700.
        let (tx, rx) = crossbeam_channel::bounded::<AncestryLedgerEvent>(2);
        let loss = Arc::new(AncestryLossState::new());
        let mut ledger = SourceAncestryLedger::with_loss_state(Arc::clone(&loss));

        send_ancestry_event(
            &tx,
            &loss,
            AncestryLedgerEvent::BlockMeta {
                slot: 700,
                bank_id: 7001,
                blockhash: [0x70; 32],
                parent_slot: 699,
                parent_blockhash: [0x69; 32],
            },
        );
        send_ancestry_event(
            &tx,
            &loss,
            AncestryLedgerEvent::Rooted {
                slot: 700,
                bank_id: 7001,
                parent_slot: Some(699),
            },
        );
        // Channel is now full; conflicting Rooted AND same-hash sibling at slot 700 drop!
        send_ancestry_event(
            &tx,
            &loss,
            AncestryLedgerEvent::Rooted {
                slot: 700,
                bank_id: 7002,
                parent_slot: Some(699),
            },
        );
        send_ancestry_event(
            &tx,
            &loss,
            AncestryLedgerEvent::BlockMeta {
                slot: 700,
                bank_id: 7002,
                blockhash: [0x70; 32],
                parent_slot: 699,
                parent_blockhash: [0x69; 32],
            },
        );
        assert!(loss.has_loss());
        assert_eq!(loss.dropped_events(), 2);

        // Drain the two events that did fit into the ledger.
        while let Ok(ev) = rx.try_recv() {
            ledger.apply_event(ev);
        }
        // Even though the ledger only received one Rooted + one BlockMeta for slot 700,
        // the sticky loss marker forces fail-closed refusal.
        assert_eq!(ledger.resolve_rooted_parent(700, [0x70; 32]), None);
    }

    #[test]
    fn p1_01_capacity_eviction_removes_whole_slot_and_marks_unprovable() {
        let mut ledger = SourceAncestryLedger::new();
        let target_slot: u64 = 10_000;

        // Slot 10_000 has two same-hash siblings (10_000, 1) and (10_000, 2) plus a Rooted entry.
        // Whole-slot eviction before insert must remove BOTH siblings together and mark slot 10_000
        // unprovable rather than leaving (10_000, 2) behind.
        ledger.record_blockmeta(target_slot, 1, [0xaa; 32], target_slot - 1, [0x99; 32]);
        ledger.record_blockmeta(target_slot, 2, [0xaa; 32], target_slot - 1, [0x99; 32]);
        ledger.record_rooted(target_slot, 2, Some(target_slot - 1));
        assert_eq!(ledger.resolve_rooted_parent(target_slot, [0xaa; 32]), None);

        // Fill remaining capacity with newer slots (without advancing root beyond window) to force
        // capacity eviction of `target_slot`.
        for i in 1..=(SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES as u64 - 1) {
            let s = target_slot + i;
            ledger.record_blockmeta(s, s, [0xbb; 32], s - 1, [0xaa; 32]);
            assert!(ledger.blockmeta_len() <= SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES);
        }

        // Whole slot 10_000 must be gone (no surviving sibling (10_000, 2)) and marked unprovable.
        assert!(ledger
            .unprovable_capacity_floor()
            .is_some_and(|f| f >= target_slot));
        assert_eq!(ledger.resolve_rooted_parent(target_slot, [0xaa; 32]), None);
        assert_eq!(
            ledger
                .blockmetas
                .range((target_slot, 0)..=(target_slot, u64::MAX))
                .count(),
            0
        );
        assert!(!ledger.roots.contains_key(&target_slot));

        // Even if a late event tries to repopulate `target_slot`, it stays unprovable.
        ledger.record_blockmeta(target_slot, 2, [0xaa; 32], target_slot - 1, [0x99; 32]);
        ledger.record_rooted(target_slot, 2, Some(target_slot - 1));
        assert_eq!(ledger.resolve_rooted_parent(target_slot, [0xaa; 32]), None);
    }

    #[test]
    fn p2_03_fixed_byte_budget_covers_full_channel_full_trees_and_pre_insert_eviction() {
        let worst_case = source_ancestry_ledger_worst_case_bytes();
        assert!(
            worst_case <= SOURCE_ANCESTRY_LEDGER_MEMORY_BUDGET_BYTES,
            "worst_case={worst_case} exceeds budget={SOURCE_ANCESTRY_LEDGER_MEMORY_BUDGET_BYTES}"
        );
        assert!(
            worst_case > 1024 * 1024,
            "computed bound ({worst_case} B) must honestly include channel + BTreeMap node overhead"
        );

        // Simultaneously live: full 4096-slot bounded channel + full 1025-root + 4096-blockmeta ledger.
        let (tx, _rx) =
            crossbeam_channel::bounded::<AncestryLedgerEvent>(SOURCE_ANCESTRY_LEDGER_CHANNEL_CAP);
        let loss = Arc::new(AncestryLossState::new());
        for i in 0..SOURCE_ANCESTRY_LEDGER_CHANNEL_CAP as u64 {
            send_ancestry_event(
                &tx,
                &loss,
                AncestryLedgerEvent::BlockMeta {
                    slot: 50_000 + i,
                    bank_id: i,
                    blockhash: [0x11; 32],
                    parent_slot: 49_999 + i,
                    parent_blockhash: [0x10; 32],
                },
            );
        }
        assert_eq!(tx.len(), SOURCE_ANCESTRY_LEDGER_CHANNEL_CAP);
        assert!(!loss.has_loss());

        let mut ledger = SourceAncestryLedger::with_loss_state(Arc::clone(&loss));
        let base_slot = 100_000u64;
        // Fill all 1025 roots across the inclusive 1024-slot window and 4096 blockmetas (4 per slot).
        for offset in 0..SOURCE_ANCESTRY_LEDGER_MAX_ROOTS as u64 {
            let s = base_slot + offset;
            ledger.record_rooted(s, s * 10, Some(s - 1));
            assert!(ledger.rooted_len() <= SOURCE_ANCESTRY_LEDGER_MAX_ROOTS);
        }
        assert_eq!(ledger.rooted_len(), SOURCE_ANCESTRY_LEDGER_MAX_ROOTS);

        for idx in 0..SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES as u64 {
            let s = base_slot + (idx % SOURCE_ANCESTRY_LEDGER_MAX_ROOTS as u64);
            let bid = idx;
            ledger.record_blockmeta(s, bid, [0x22; 32], s - 1, [0x21; 32]);
            assert!(ledger.blockmeta_len() <= SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES);
        }
        assert_eq!(ledger.blockmeta_len(), SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES);
        assert!(ledger.live_estimated_bytes_with_channel() <= worst_case);
        assert!(
            ledger.live_estimated_bytes_with_channel()
                <= SOURCE_ANCESTRY_LEDGER_MEMORY_BUDGET_BYTES
        );

        // Single-slot sibling storm (> 4096 siblings at one slot) must never exceed cap even
        // transiently and must evict the overflowing slot whole + mark it unprovable.
        let mut storm = SourceAncestryLedger::new();
        let storm_slot = 200_000u64;
        storm.record_rooted(storm_slot, 0, Some(storm_slot - 1));
        for bid in 0..=(SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES as u64) {
            storm.record_blockmeta(storm_slot, bid, [0x33; 32], storm_slot - 1, [0x32; 32]);
            assert!(storm.blockmeta_len() <= SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES);
            assert!(storm.rooted_len() <= SOURCE_ANCESTRY_LEDGER_MAX_ROOTS);
        }
        assert_eq!(storm.blockmeta_len(), 0);
        assert_eq!(storm.rooted_len(), 0);
        assert_eq!(storm.unprovable_capacity_floor(), Some(storm_slot));
        assert_eq!(storm.resolve_rooted_parent(storm_slot, [0x33; 32]), None);
    }
}
