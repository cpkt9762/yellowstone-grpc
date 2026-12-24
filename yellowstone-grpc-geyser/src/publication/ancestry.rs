//! Source-level bounded ancestry ledger for LS-B `BootstrapRoot` parent resolution (I1).
//!
//! Lives for the full lifetime of a [`crate::publication::PublicationProducer`] independent of any
//! registration or coverage epoch. Captures `Rooted` status events and completed `BlockMeta`
//! identities via a non-blocking bounded channel so `BootstrapRoot` at `F = S + 1` (whose parent
//! `F.parent_slot <= activation_slot_exclusive` predates registration) can prove its unique rooted
//! `parent_bank_id` without altering covered-slot epoch intake semantics.

use std::collections::BTreeMap;

/// Retention window in slots behind the newest observed `Rooted` slot.
///
/// Entries strictly older than `newest_root_slot.saturating_sub(SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW)`
/// are evicted automatically.
pub const SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW: u64 = 1024;

/// Hard upper bound on retained `roots` entries and retained `blockmetas` entries independently.
///
/// Bounds worst-case ledger memory (`<= ~512 KiB` total) even before any `Rooted` event advances
/// or during multi-bank fork bursts.
pub const SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES: usize = 4096;

/// Bounded lock-free callback-to-worker channel capacity for ancestry ledger events.
///
/// Callbacks push `Copy` events via `try_send` with zero heap allocation and zero blocking.
pub const SOURCE_ANCESTRY_LEDGER_CHANNEL_CAP: usize = 4096;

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

/// Bounded, source-level ledger of observed `Rooted` banks and `BlockMeta` identities.
#[derive(Debug, Default)]
pub struct SourceAncestryLedger {
    newest_root_slot: Option<u64>,
    roots: BTreeMap<u64, RootSlotRecord>,
    blockmetas: BTreeMap<(u64, u64), BlockMetaSlotRecord>,
}

impl SourceAncestryLedger {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            newest_root_slot: None,
            roots: BTreeMap::new(),
            blockmetas: BTreeMap::new(),
        }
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
    /// Conflicting `Rooted` events at the same slot mark the slot ambiguous (fail closed).
    pub fn record_rooted(&mut self, slot: u64, bank_id: u64, parent_slot: Option<u64>) {
        if self.is_below_floor(slot) {
            return;
        }
        self.newest_root_slot = Some(self.newest_root_slot.map_or(slot, |cur| cur.max(slot)));

        match self.roots.get_mut(&slot) {
            None => {
                self.roots.insert(
                    slot,
                    RootSlotRecord::Unique {
                        bank_id,
                        parent_slot,
                    },
                );
            }
            Some(entry) => match *entry {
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
            },
        }
        self.prune();
    }

    /// Records a completed `BlockMeta` identity `(slot, bank_id, blockhash, parent_slot, parent_blockhash)`.
    ///
    /// Conflicting `BlockMeta` payloads for the same `(slot, bank_id)` mark that entry ambiguous.
    pub fn record_blockmeta(
        &mut self,
        slot: u64,
        bank_id: u64,
        blockhash: [u8; 32],
        parent_slot: u64,
        parent_blockhash: [u8; 32],
    ) {
        if self.is_below_floor(slot) {
            return;
        }
        let incoming = BlockMetaIdentity {
            blockhash,
            parent_slot,
            parent_blockhash,
        };
        match self.blockmetas.get_mut(&(slot, bank_id)) {
            None => {
                self.blockmetas
                    .insert((slot, bank_id), BlockMetaSlotRecord::Unique(incoming));
            }
            Some(entry) => match *entry {
                BlockMetaSlotRecord::Unique(existing) => {
                    if existing != incoming {
                        *entry = BlockMetaSlotRecord::Ambiguous;
                    }
                }
                BlockMetaSlotRecord::Ambiguous => {}
            },
        }
        self.prune();
    }

    /// Resolves a unique rooted parent bank at `parent_slot` whose recorded `BlockMeta` blockhash
    /// equals `expected_parent_blockhash`.
    ///
    /// Returns `None` if unrooted, missing `BlockMeta`, mismatched blockhash, or ambiguous
    /// (conflicting roots at `parent_slot`, conflicting `BlockMeta` for the same bank, or another
    /// bank at `parent_slot` with the same `expected_parent_blockhash`).
    #[must_use]
    pub fn resolve_rooted_parent(
        &self,
        parent_slot: u64,
        expected_parent_blockhash: [u8; 32],
    ) -> Option<u64> {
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

    fn prune(&mut self) {
        if let Some(newest) = self.newest_root_slot {
            let floor = newest.saturating_sub(SOURCE_ANCESTRY_LEDGER_SLOT_WINDOW);
            self.roots.retain(|&s, _| s >= floor);
            self.blockmetas.retain(|&(s, _), _| s >= floor);
        }
        while self.roots.len() > SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES {
            let _ = self.roots.pop_first();
        }
        while self.blockmetas.len() > SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES {
            let _ = self.blockmetas.pop_first();
        }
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
        }
        assert_eq!(unrooted.blockmeta_len(), SOURCE_ANCESTRY_LEDGER_MAX_ENTRIES);
    }
}
