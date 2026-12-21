use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Error, ErrorKind};
use std::mem;
use std::ptr;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use memmap2::Mmap;

use crate::error::ShmError;
use crate::layout::{
    AccountSlotHeader, OffsetTableEntry, SHM_FORMAT_VERSION, SHM_MAGIC, ShmHeader, ShmLayout,
};
use crate::seqlock::{seqlock_read_begin, seqlock_read_validate};

pub struct ShmAccountSnapshot {
    pub owner: [u8; 32],
    pub lamports: u64,
    pub data: Vec<u8>,
    pub executable: bool,
    pub solana_slot: u64,
}

pub struct ShmReader {
    mmap: Mmap,
    layout: ShmLayout,
    index: HashMap<[u8; 32], usize>,
    capacities: Vec<u32>,
}

impl ShmReader {
    pub fn open(shm_path: &str) -> Result<Self, ShmError> {
        let file = OpenOptions::new().read(true).open(shm_path)?;
        // SAFETY: `file` is opened read-only; all references into `mmap` are formed only after
        // explicit length, alignment, and checked-arithmetic layout validation below.
        let mmap = unsafe { Mmap::map(&file)? };

        let (layout, capacities, index) = validate_and_parse_mapping(&mmap)?;
        Ok(Self { mmap, layout, index, capacities })
    }

    pub fn wait_ready(&self, timeout: Duration) -> Result<(), ShmError> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.shm_header().ready.load(Ordering::Acquire) == 1 {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(1));
        }

        Err(ShmError::NotReady)
    }

    pub fn read_account(&self, pubkey: &[u8; 32]) -> Result<ShmAccountSnapshot, ShmError> {
        let slot_index = self.index.get(pubkey).copied().ok_or(ShmError::PubkeyNotFound)?;
        let capacity = self.capacities[slot_index] as usize;
        let shm_header = self.shm_header();
        let slot_header = self.slot_header(slot_index);

        loop {
            let start_version = seqlock_read_begin(slot_header, shm_header)?;
            let data_len = slot_header.data_len as usize;
            if data_len > capacity {
                return Err(ShmError::SlotOverflow {
                    actual: slot_header.data_len,
                    capacity: self.capacities[slot_index],
                });
            }

            let mut data = vec![0_u8; data_len];
            // SAFETY: `slot_data_ptr(slot_index)..+capacity` was validated in-bounds during
            // `open`, `data_len <= capacity` was checked above, and the seqlock validation below
            // discards any torn read before returning `data`.
            unsafe {
                ptr::copy_nonoverlapping(
                    self.slot_data_ptr(slot_index),
                    data.as_mut_ptr(),
                    data_len,
                );
            }

            let snapshot = ShmAccountSnapshot {
                owner: slot_header.owner,
                lamports: slot_header.lamports,
                data,
                executable: slot_header.executable != 0,
                solana_slot: slot_header.solana_slot,
            };

            if seqlock_read_validate(slot_header, start_version) {
                return Ok(snapshot);
            }
        }
    }

    pub fn read_version(&self, pubkey: &[u8; 32]) -> Result<u64, ShmError> {
        let slot_index = self.index.get(pubkey).copied().ok_or(ShmError::PubkeyNotFound)?;
        Ok(self.slot_header(slot_index).seqlock_ver.load(Ordering::Acquire))
    }

    pub fn global_solana_slot(&self) -> u64 {
        self.shm_header().global_solana_slot.load(Ordering::Acquire)
    }

    pub fn build_index(&mut self) -> Result<(), ShmError> {
        let num_slots = self.shm_header().num_slots as usize;
        let mut index = HashMap::with_capacity(num_slots);
        for slot_index in 0..num_slots {
            let entry = read_offset_entry(&self.mmap, self.layout.offset_table_start, slot_index)?;
            index.insert(entry.pubkey, slot_index);
        }
        self.index = index;
        Ok(())
    }

    fn shm_header(&self) -> &ShmHeader {
        // SAFETY: `self.mmap` passed length and alignment validation in `open`.
        unsafe { shm_header_from_bytes(&self.mmap) }
    }

    fn slot_header(&self, index: usize) -> &AccountSlotHeader {
        let offset = self.layout.slot_header_offset(index, &self.capacities);
        // SAFETY: `index` is validated via `self.index` (< `num_slots`), and `[offset..offset +
        // size_of::<AccountSlotHeader>()]` was validated in-bounds and 64-byte aligned in `open`.
        unsafe { &*(self.mmap.as_ptr().add(offset) as *const AccountSlotHeader) }
    }

    fn slot_data_ptr(&self, index: usize) -> *const u8 {
        let offset = self.layout.slot_data_offset(index, &self.capacities);
        // SAFETY: `index` is validated via `self.index`, and `[offset..offset + capacity]` was
        // validated in-bounds during `open`.
        unsafe { self.mmap.as_ptr().add(offset) }
    }
}

fn checked_align_up(val: usize, alignment: usize) -> Option<usize> {
    val.checked_add(alignment - 1).map(|v| v & !(alignment - 1))
}

type ParsedMapping = (ShmLayout, Vec<u32>, HashMap<[u8; 32], usize>);

fn validate_and_parse_mapping(mmap: &[u8]) -> Result<ParsedMapping, ShmError> {
    if mmap.len() < mem::size_of::<ShmHeader>() {
        return Err(unexpected_eof("shm mapping shorter than ShmHeader"));
    }
    if !(mmap.as_ptr() as usize).is_multiple_of(mem::align_of::<ShmHeader>()) {
        return Err(invalid_data("shm mapping is not 64-byte aligned"));
    }

    // SAFETY: `mmap.len() >= size_of::<ShmHeader>()` and 64-byte alignment were verified above.
    let header = unsafe { shm_header_from_bytes(mmap) };
    if header.magic != SHM_MAGIC {
        return Err(ShmError::InvalidMagic { expected: SHM_MAGIC, actual: header.magic });
    }
    if header.format_version != SHM_FORMAT_VERSION {
        return Err(ShmError::VersionMismatch {
            expected: SHM_FORMAT_VERSION,
            actual: header.format_version,
        });
    }

    let num_slots = header.num_slots;
    let num_slots_usize =
        usize::try_from(num_slots).map_err(|_| invalid_data("num_slots exceeds usize"))?;
    let header_size = mem::size_of::<ShmHeader>();
    let entry_size = mem::size_of::<OffsetTableEntry>();
    let offset_table_size = num_slots_usize
        .checked_mul(entry_size)
        .ok_or_else(|| invalid_data("offset table size overflow"))?;
    let offset_table_end = header_size
        .checked_add(offset_table_size)
        .ok_or_else(|| invalid_data("offset table end overflow"))?;
    if offset_table_end > mmap.len() {
        return Err(unexpected_eof("shm mapping shorter than offset table"));
    }
    let data_region_start = checked_align_up(offset_table_end, 64)
        .ok_or_else(|| invalid_data("data region start overflow"))?;
    if data_region_start > mmap.len() {
        return Err(unexpected_eof("shm mapping shorter than aligned data region start"));
    }

    let slot_header_size = mem::size_of::<AccountSlotHeader>();
    let mut cursor = data_region_start;
    let mut capacities = Vec::with_capacity(num_slots_usize);
    let mut index = HashMap::with_capacity(num_slots_usize);

    for slot_index in 0..num_slots_usize {
        let entry = read_offset_entry(mmap, header_size, slot_index)?;
        let header_end = cursor
            .checked_add(slot_header_size)
            .ok_or_else(|| invalid_data("slot header end overflow"))?;
        if header_end > mmap.len() {
            return Err(unexpected_eof("shm mapping shorter than slot header"));
        }
        let cap_usize = usize::try_from(entry.data_capacity)
            .map_err(|_| invalid_data("slot capacity exceeds usize"))?;
        let data_end = header_end
            .checked_add(cap_usize)
            .ok_or_else(|| invalid_data("slot data end overflow"))?;
        let aligned_end = checked_align_up(data_end, 64)
            .ok_or_else(|| invalid_data("slot aligned end overflow"))?;
        if data_end > mmap.len() || aligned_end > mmap.len() {
            return Err(unexpected_eof("shm mapping shorter than slot data region"));
        }
        if entry.data_offset != header_end as u64 {
            return Err(invalid_data("offset table does not match computed layout"));
        }

        capacities.push(entry.data_capacity);
        index.insert(entry.pubkey, slot_index);
        cursor = aligned_end;
    }

    let layout = ShmLayout::new(num_slots, &capacities);
    if layout.total_size != cursor || layout.total_size > mmap.len() {
        return Err(unexpected_eof("shm mapping shorter than computed layout total_size"));
    }

    Ok((layout, capacities, index))
}

fn read_offset_entry(
    mmap: &[u8],
    offset_table_start: usize,
    slot_index: usize,
) -> Result<OffsetTableEntry, ShmError> {
    let entry_size = mem::size_of::<OffsetTableEntry>();
    let offset = slot_index
        .checked_mul(entry_size)
        .and_then(|delta| offset_table_start.checked_add(delta))
        .ok_or_else(|| invalid_data("offset table entry offset overflow"))?;
    let end = offset
        .checked_add(entry_size)
        .ok_or_else(|| invalid_data("offset table entry end overflow"))?;
    if end > mmap.len() {
        return Err(unexpected_eof("offset table entry out of bounds"));
    }
    // SAFETY: `[offset..end]` lies within `mmap`, and `ptr::read_unaligned` requires no alignment
    // assumption beyond byte validity.
    Ok(unsafe { ptr::read_unaligned(mmap.as_ptr().add(offset) as *const OffsetTableEntry) })
}

/// # Safety
/// Caller must ensure `mmap.len() >= size_of::<ShmHeader>()` and that `mmap.as_ptr()` is aligned
/// to `align_of::<ShmHeader>()`.
unsafe fn shm_header_from_bytes(mmap: &[u8]) -> &ShmHeader {
    unsafe { &*(mmap.as_ptr() as *const ShmHeader) }
}

fn invalid_data(msg: &'static str) -> ShmError {
    ShmError::Io(Error::new(ErrorKind::InvalidData, msg))
}

fn unexpected_eof(msg: &'static str) -> ShmError {
    ShmError::Io(Error::new(ErrorKind::UnexpectedEof, msg))
}
