use {
    crate::{
        error::ShmError,
        layout::{
            AccountSlotHeader, OffsetTableEntry, ShmConfig, ShmHeader, ShmLayout,
            SHM_FORMAT_VERSION, SHM_MAGIC,
        },
        seqlock::{seqlock_write_begin, seqlock_write_end},
    },
    memmap2::MmapMut,
    std::{
        collections::HashMap,
        fs::OpenOptions,
        io::{Error, ErrorKind},
        mem,
        path::Path,
        ptr,
        sync::{atomic::Ordering, Mutex, MutexGuard},
        time::{SystemTime, UNIX_EPOCH},
    },
};

/// Process-global mutex serializing all non-atomic SHM slot mutations across threads and across
/// `ShmWriter` instances (including hot-reload writer swaps).
static SHM_WRITE_LOCK: Mutex<()> = Mutex::new(());

fn lock_shm_writer() -> MutexGuard<'static, ()> {
    // Recover from a poisoned mutex rather than permanently wedging SHM updates: if a previous
    // writer thread panicked mid-slot leaving an odd `seqlock_ver`, `seqlock_write_begin`
    // detects the odd version and advances it by +2, keeping it odd across the next full write
    // so readers never accept the aborted partial state.
    SHM_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct ShmWriter {
    mmap: MmapMut,
    layout: ShmLayout,
    index: HashMap<[u8; 32], usize>,
    capacities: Vec<u32>,
}

impl ShmWriter {
    pub fn create(config: &ShmConfig) -> Result<Self, ShmError> {
        let num_slots = validate_config(config)?;
        let checked_total_size = checked_total_layout_size(num_slots, &config.capacities)?;

        let layout = ShmLayout::new(num_slots, &config.capacities);
        if layout.total_size != checked_total_size {
            return Err(invalid_data("computed layout size mismatch"));
        }

        let _write_guard = lock_shm_writer();
        let path = Path::new(&config.shm_path);
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)?;
        file.set_len(layout.total_size as u64)?;

        // SAFETY: `file` is freshly created/truncated and sized to `layout.total_size`, which is
        // at least `size_of::<ShmHeader>()` bytes and mapped page-aligned by the OS.
        let mut mmap = unsafe { MmapMut::map_mut(&file)? };
        validate_mapping_header_bounds(&mmap)?;
        if mmap.len() < layout.total_size {
            return Err(unexpected_eof("created shm mapping shorter than layout"));
        }
        mmap.as_mut().fill(0);

        write_shm_header(&mut mmap, num_slots);

        let mut index = HashMap::with_capacity(config.accounts.len());
        for (slot_index, (pubkey, capacity)) in config
            .accounts
            .iter()
            .zip(config.capacities.iter())
            .enumerate()
        {
            let entry = OffsetTableEntry {
                pubkey: *pubkey,
                data_offset: layout.slot_data_offset(slot_index, &config.capacities) as u64,
                data_capacity: *capacity,
                _pad: 0,
            };
            write_offset_entry(&mut mmap, &layout, slot_index, &entry);
            index.insert(*pubkey, slot_index);
        }

        let writer = Self {
            mmap,
            layout,
            index,
            capacities: config.capacities.clone(),
        };
        writer.update_heartbeat();
        writer
            .shm_header()
            .writer_pid
            .store(std::process::id(), Ordering::Release);
        Ok(writer)
    }

    pub fn open(shm_path: &str) -> Result<Self, ShmError> {
        let file = OpenOptions::new().read(true).write(true).open(shm_path)?;
        // SAFETY: `file` is opened read-write; all subsequent accesses into `mmap` are preceded by
        // explicit length, alignment, and checked-arithmetic layout validation below.
        let mmap = unsafe { MmapMut::map_mut(&file)? };

        let (layout, capacities, index) = validate_and_parse_mapping(&mmap)?;

        let writer = Self {
            mmap,
            layout,
            index,
            capacities,
        };
        writer.update_heartbeat();
        writer
            .shm_header()
            .writer_pid
            .store(std::process::id(), Ordering::Release);
        Ok(writer)
    }

    pub fn write_account(
        &self,
        pubkey: &[u8; 32],
        owner: &[u8; 32],
        lamports: u64,
        executable: bool,
        _rent_epoch: u64,
        data: &[u8],
        slot: u64,
    ) -> Result<(), ShmError> {
        let slot_index = self.lookup(pubkey).ok_or(ShmError::PubkeyNotFound)?;
        let capacity = self.capacities[slot_index];
        if data.len() > capacity as usize {
            return Err(ShmError::SlotOverflow {
                actual: data.len() as u32,
                capacity,
            });
        }

        let _write_guard = lock_shm_writer();
        let slot_header_ptr = self.slot_header_ptr(slot_index);
        // SAFETY: `SHM_WRITE_LOCK` is held, `slot_header_ptr` was bounds- and alignment-validated
        // during `create`/`open`, and this transient `&AccountSlotHeader` accesses only the atomic
        // `seqlock_ver` before any raw-pointer writes to non-atomic fields begin.
        let begin_version = seqlock_write_begin(unsafe { &*slot_header_ptr });

        // SAFETY: `SHM_WRITE_LOCK` enforces process-wide writer mutual exclusion across threads
        // and writer swaps, `slot_header_ptr` is 64-byte aligned and in-bounds within `self.mmap`,
        // and `seqlock_write_begin` published an odd version followed by a `Release` fence so
        // concurrent readers reject any partial state until `seqlock_write_end`.
        unsafe {
            ptr::addr_of_mut!((*slot_header_ptr).solana_slot).write(slot);
            ptr::addr_of_mut!((*slot_header_ptr).owner).write(*owner);
            ptr::addr_of_mut!((*slot_header_ptr).lamports).write(lamports);
            ptr::addr_of_mut!((*slot_header_ptr).data_len).write(data.len() as u32);
            ptr::addr_of_mut!((*slot_header_ptr).executable).write(u8::from(executable));
        }

        // SAFETY: `SHM_WRITE_LOCK` is held under an active odd seqlock section; `data.len() <=
        // capacity` was checked above and `slot_data_ptr(slot_index)..+capacity` was validated to
        // lie within `self.mmap` and is disjoint from `data`.
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), self.slot_data_ptr(slot_index), data.len());
        }

        if data.len() < capacity as usize {
            // SAFETY: `SHM_WRITE_LOCK` is held under the active odd seqlock section; the trailing
            // `capacity - data.len()` bytes lie within the validated slot data region.
            unsafe {
                ptr::write_bytes(
                    self.slot_data_ptr(slot_index).add(data.len()),
                    0,
                    capacity as usize - data.len(),
                );
            }
        }

        self.shm_header()
            .global_solana_slot
            .store(slot, Ordering::Release);
        self.update_heartbeat();
        // SAFETY: `SHM_WRITE_LOCK` is still held and all raw-pointer writes above have completed
        // before taking `&AccountSlotHeader` to publish the even seqlock version with `Release`.
        seqlock_write_end(unsafe { &*slot_header_ptr }, begin_version);
        Ok(())
    }

    pub fn update_heartbeat(&self) {
        let header = self.shm_header();
        header
            .writer_heartbeat
            .store(current_time_ns(), Ordering::Release);
        header
            .writer_pid
            .store(std::process::id(), Ordering::Release);
    }

    pub fn update_global_slot(&self, slot: u64) {
        self.shm_header()
            .global_solana_slot
            .store(slot, Ordering::Release);
        self.update_heartbeat();
    }

    pub fn set_ready(&self) {
        self.shm_header().ready.store(1, Ordering::Release);
    }

    pub fn lookup(&self, pubkey: &[u8; 32]) -> Option<usize> {
        self.index.get(pubkey).copied()
    }

    fn shm_header(&self) -> &ShmHeader {
        // SAFETY: `self.mmap` passed `validate_mapping_header_bounds` at construction time.
        unsafe { shm_header_from_bytes(&self.mmap) }
    }

    fn slot_header_ptr(&self, index: usize) -> *mut AccountSlotHeader {
        let offset = self.layout.slot_header_offset(index, &self.capacities);
        // SAFETY: `index` is validated via `self.index` (< `num_slots`), and every slot header
        // range `[offset..offset + size_of::<AccountSlotHeader>()]` was validated in-bounds and
        // 64-byte aligned during `create`/`open`.
        unsafe { self.mmap.as_ptr().add(offset) as *mut AccountSlotHeader }
    }

    fn slot_data_ptr(&self, index: usize) -> *mut u8 {
        let offset = self.layout.slot_data_offset(index, &self.capacities);
        // SAFETY: `index` is validated via `self.index`, and `[offset..offset + capacity]` was
        // validated in-bounds during `create`/`open`.
        unsafe { self.mmap.as_ptr().add(offset) as *mut u8 }
    }
}

fn validate_config(config: &ShmConfig) -> Result<u32, ShmError> {
    if config.accounts.len() != config.capacities.len() {
        return Err(ShmError::Io(Error::new(
            ErrorKind::InvalidInput,
            "accounts and capacities length mismatch",
        )));
    }

    u32::try_from(config.accounts.len()).map_err(|_| {
        ShmError::Io(Error::new(
            ErrorKind::InvalidInput,
            "accounts count exceeds u32::MAX",
        ))
    })
}

fn checked_align_up(val: usize, alignment: usize) -> Option<usize> {
    val.checked_add(alignment - 1)
        .map(|v| v & !(alignment - 1))
}

fn checked_total_layout_size(num_slots: u32, capacities: &[u32]) -> Result<usize, ShmError> {
    let header_size = mem::size_of::<ShmHeader>();
    let num_slots_usize = usize::try_from(num_slots).map_err(|_| invalid_data("num_slots overflow"))?;
    let offset_table_size = num_slots_usize
        .checked_mul(mem::size_of::<OffsetTableEntry>())
        .ok_or_else(|| invalid_data("offset table size overflow"))?;
    let offset_table_end = header_size
        .checked_add(offset_table_size)
        .ok_or_else(|| invalid_data("offset table end overflow"))?;
    let mut cursor = checked_align_up(offset_table_end, 64)
        .ok_or_else(|| invalid_data("data region start overflow"))?;
    let slot_header_size = mem::size_of::<AccountSlotHeader>();
    for &capacity in capacities {
        let cap_usize =
            usize::try_from(capacity).map_err(|_| invalid_data("slot capacity overflow"))?;
        let raw_end = cursor
            .checked_add(slot_header_size)
            .and_then(|v| v.checked_add(cap_usize))
            .ok_or_else(|| invalid_data("slot end overflow"))?;
        cursor = checked_align_up(raw_end, 64)
            .ok_or_else(|| invalid_data("slot aligned end overflow"))?;
    }
    Ok(cursor)
}

fn validate_mapping_header_bounds(mmap: &[u8]) -> Result<(), ShmError> {
    if mmap.len() < mem::size_of::<ShmHeader>() {
        return Err(unexpected_eof("shm mapping shorter than ShmHeader"));
    }
    if !(mmap.as_ptr() as usize).is_multiple_of(mem::align_of::<ShmHeader>()) {
        return Err(invalid_data("shm mapping is not 64-byte aligned"));
    }
    Ok(())
}

type ParsedMapping = (ShmLayout, Vec<u32>, HashMap<[u8; 32], usize>);

fn validate_and_parse_mapping(mmap: &[u8]) -> Result<ParsedMapping, ShmError> {
    validate_mapping_header_bounds(mmap)?;

    // SAFETY: `validate_mapping_header_bounds` verified `mmap.len() >= size_of::<ShmHeader>()`
    // and 64-byte alignment before forming `&ShmHeader`.
    let header = unsafe { shm_header_from_bytes(mmap) };
    if header.magic != SHM_MAGIC {
        return Err(ShmError::InvalidMagic {
            expected: SHM_MAGIC,
            actual: header.magic,
        });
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
        return Err(unexpected_eof(
            "shm mapping shorter than aligned data region start",
        ));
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
        return Err(unexpected_eof(
            "shm mapping shorter than computed layout total_size",
        ));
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
    let entry = unsafe { ptr::read_unaligned(mmap.as_ptr().add(offset) as *const OffsetTableEntry) };
    Ok(entry)
}

fn write_shm_header(mmap: &mut MmapMut, num_slots: u32) {
    // SAFETY: Caller verified `mmap.len() >= size_of::<ShmHeader>()` and 64-byte alignment, and
    // holds exclusive `&mut MmapMut` during initialization.
    let header = unsafe { shm_header_from_bytes_mut(mmap) };
    header.magic = SHM_MAGIC;
    header.format_version = SHM_FORMAT_VERSION;
    header.num_slots = num_slots;
    header._pad0 = 0;
    header.global_solana_slot.store(0, Ordering::Relaxed);
    header.writer_heartbeat.store(0, Ordering::Relaxed);
    header.writer_pid.store(0, Ordering::Relaxed);
    header.ready.store(0, Ordering::Relaxed);
    header._reserved.fill(0);
}

fn write_offset_entry(
    mmap: &mut MmapMut,
    layout: &ShmLayout,
    slot_index: usize,
    entry: &OffsetTableEntry,
) {
    let offset = layout.offset_table_start + slot_index * mem::size_of::<OffsetTableEntry>();
    // SAFETY: Caller holds exclusive `&mut MmapMut` and verified `mmap.len() >= layout.total_size`
    // where `offset + size_of::<OffsetTableEntry>() <= layout.data_region_start <= layout.total_size`.
    unsafe {
        ptr::write_unaligned(
            mmap.as_mut_ptr().add(offset) as *mut OffsetTableEntry,
            OffsetTableEntry {
                pubkey: entry.pubkey,
                data_offset: entry.data_offset,
                data_capacity: entry.data_capacity,
                _pad: entry._pad,
            },
        );
    }
}

/// # Safety
/// Caller must ensure `mmap.len() >= size_of::<ShmHeader>()` and that `mmap.as_ptr()` is aligned
/// to `align_of::<ShmHeader>()`.
unsafe fn shm_header_from_bytes(mmap: &[u8]) -> &ShmHeader {
    unsafe { &*(mmap.as_ptr() as *const ShmHeader) }
}

/// # Safety
/// Caller must ensure `mmap.len() >= size_of::<ShmHeader>()` and that `mmap.as_mut_ptr()` is
/// aligned to `align_of::<ShmHeader>()`.
unsafe fn shm_header_from_bytes_mut(mmap: &mut [u8]) -> &mut ShmHeader {
    unsafe { &mut *(mmap.as_mut_ptr() as *mut ShmHeader) }
}

fn invalid_data(msg: &'static str) -> ShmError {
    ShmError::Io(Error::new(ErrorKind::InvalidData, msg))
}

fn unexpected_eof(msg: &'static str) -> ShmError {
    ShmError::Io(Error::new(ErrorKind::UnexpectedEof, msg))
}

fn current_time_ns() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as u64,
        Err(_) => 0,
    }
}
