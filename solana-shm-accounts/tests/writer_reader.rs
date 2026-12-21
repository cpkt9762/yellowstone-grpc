use std::time::Duration;

use rstest::rstest;
use solana_shm_accounts::error::ShmError;
use solana_shm_accounts::layout::ShmConfig;
use solana_shm_accounts::reader::ShmReader;
use solana_shm_accounts::writer::ShmWriter;
use tempfile::tempdir;

fn test_accounts(count: usize) -> Vec<[u8; 32]> {
    (0..count)
        .map(|index| {
            let mut pubkey = [0_u8; 32];
            pubkey[..8].copy_from_slice(&(index as u64).to_le_bytes());
            pubkey
        })
        .collect()
}

fn owner_for(index: usize) -> [u8; 32] {
    let mut owner = [0_u8; 32];
    owner[..8].copy_from_slice(&((index as u64) + 10_000).to_le_bytes());
    owner
}

fn data_for(index: usize) -> Vec<u8> {
    vec![index as u8; 16 + index]
}

#[rstest]
fn writer_reader_roundtrip() {
    let tempdir = tempdir().expect("tempdir should be created");
    let shm_path = tempdir.path().join("accounts.shm");
    let accounts = test_accounts(10);
    let config = ShmConfig {
        shm_path: shm_path.to_string_lossy().into_owned(),
        accounts: accounts.clone(),
        capacities: vec![128; accounts.len()],
    };

    let writer = ShmWriter::create(&config).expect("writer should create shm");
    for (index, pubkey) in accounts.iter().enumerate() {
        writer
            .write_account(
                pubkey,
                &owner_for(index),
                1_000 + index as u64,
                index % 2 == 0,
                200 + index as u64,
                &data_for(index),
                500 + index as u64,
            )
            .expect("writer should write account");
    }
    writer.set_ready();

    let reader = ShmReader::open(&config.shm_path).expect("reader should open shm");
    reader.wait_ready(Duration::from_millis(200)).expect("reader should observe ready flag");

    for (index, pubkey) in accounts.iter().enumerate() {
        let snapshot = reader.read_account(pubkey).expect("reader should read account");
        assert_eq!(snapshot.owner, owner_for(index));
        assert_eq!(snapshot.lamports, 1_000 + index as u64);
        assert_eq!(snapshot.data, data_for(index));
        assert_eq!(snapshot.executable, index % 2 == 0);
        assert_eq!(snapshot.solana_slot, 500 + index as u64);
    }

    assert_eq!(reader.global_solana_slot(), 509);
}

#[rstest]
fn writer_reader_open_existing() {
    let tempdir = tempdir().expect("tempdir should be created");
    let shm_path = tempdir.path().join("accounts.shm");
    let accounts = test_accounts(2);
    let config = ShmConfig {
        shm_path: shm_path.to_string_lossy().into_owned(),
        accounts: accounts.clone(),
        capacities: vec![128; accounts.len()],
    };

    {
        let writer = ShmWriter::create(&config).expect("writer should create shm");
        writer.set_ready();
    }

    let writer = ShmWriter::open(&config.shm_path).expect("writer should reopen shm");
    writer
        .write_account(&accounts[0], &owner_for(0), 77, true, 88, &data_for(0), 99)
        .expect("writer should update reopened shm");
    writer.set_ready();

    let reader = ShmReader::open(&config.shm_path).expect("reader should open shm");
    let snapshot = reader.read_account(&accounts[0]).expect("reader should read account");
    assert_eq!(snapshot.owner, owner_for(0));
    assert_eq!(snapshot.lamports, 77);
    assert_eq!(snapshot.data, data_for(0));
    assert!(snapshot.executable);
    assert_eq!(snapshot.solana_slot, 99);
}

#[rstest]
fn writer_reader_wait_ready_timeout() {
    let tempdir = tempdir().expect("tempdir should be created");
    let shm_path = tempdir.path().join("accounts.shm");
    let accounts = test_accounts(1);
    let config = ShmConfig {
        shm_path: shm_path.to_string_lossy().into_owned(),
        accounts,
        capacities: vec![64],
    };

    let _writer = ShmWriter::create(&config).expect("writer should create shm");
    let reader = ShmReader::open(&config.shm_path).expect("reader should open shm");
    let error = reader
        .wait_ready(Duration::from_millis(100))
        .expect_err("reader should time out when ready flag is unset");

    assert!(matches!(error, ShmError::NotReady));
}

#[rstest]
fn writer_reader_read_version_incremental() {
    let tempdir = tempdir().expect("tempdir should be created");
    let shm_path = tempdir.path().join("accounts.shm");
    let accounts = test_accounts(1);
    let config = ShmConfig {
        shm_path: shm_path.to_string_lossy().into_owned(),
        accounts: accounts.clone(),
        capacities: vec![128],
    };

    let writer = ShmWriter::create(&config).expect("writer should create shm");
    writer
        .write_account(&accounts[0], &owner_for(0), 10, false, 20, &data_for(0), 30)
        .expect("first write should succeed");
    writer.set_ready();

    let reader = ShmReader::open(&config.shm_path).expect("reader should open shm");
    let first_version = reader.read_version(&accounts[0]).expect("version should be readable");

    writer
        .write_account(&accounts[0], &owner_for(0), 11, true, 21, &data_for(0), 31)
        .expect("second write should succeed");

    let second_version = reader.read_version(&accounts[0]).expect("version should change");
    assert_ne!(first_version, second_version);
}

#[rstest]
fn concurrent_writers_and_reader_never_observe_torn_reads() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::thread;

    const ITERATIONS: u64 = 2_000;
    const CAP: u32 = 256;

    let tempdir = tempdir().expect("tempdir should be created");
    let shm_path = tempdir.path().join("concurrent.shm");
    let path_str = shm_path.to_string_lossy().into_owned();
    let accounts = test_accounts(1);
    let key = accounts[0];
    let config = ShmConfig {
        shm_path: path_str.clone(),
        accounts,
        capacities: vec![CAP],
    };

    let writer_a = ShmWriter::create(&config).expect("writer A should create shm");
    writer_a
        .write_account(&key, &[0xAA; 32], 0xAAAA_u64 << 32, true, 0, &[0xAA; 200], 1_000)
        .expect("initial write succeeds");
    writer_a.set_ready();
    // Open a second distinct ShmWriter handle to the same mapping to verify mutual exclusion
    // holds across writer swaps as well as across threads.
    let writer_b = ShmWriter::open(&path_str).expect("writer B should reopen shm");
    let reader = ShmReader::open(&path_str).expect("reader should open shm");

    let writers_done = Arc::new(AtomicBool::new(false));
    let done_for_reader = Arc::clone(&writers_done);

    let reader_handle = thread::spawn(move || {
        let mut accepted = 0_u64;
        while !done_for_reader.load(Ordering::Acquire) || accepted < 10 {
            let snap = reader.read_account(&key).expect("reader should read cleanly");
            let is_pattern_a = snap.owner == [0xAA; 32]
                && (snap.lamports >> 32) == 0xAAAA
                && snap.executable
                && snap.data.len() == 200
                && snap.data.iter().all(|&b| b == 0xAA)
                && snap.solana_slot >= 1_000
                && snap.solana_slot < 10_000;
            let is_pattern_b = snap.owner == [0x55; 32]
                && (snap.lamports >> 32) == 0x5555
                && !snap.executable
                && snap.data.len() == 137
                && snap.data.iter().all(|&b| b == 0x55)
                && snap.solana_slot >= 20_000
                && snap.solana_slot < 30_000;
            assert!(
                is_pattern_a || is_pattern_b,
                "observed torn snapshot: owner={:?} lamports={:#x} exec={} len={} slot={}",
                snap.owner[0],
                snap.lamports,
                snap.executable,
                snap.data.len(),
                snap.solana_slot
            );
            accepted += 1;
        }
        accepted
    });

    let handle_a = thread::spawn(move || {
        let payload = [0xAA_u8; 200];
        for i in 0..ITERATIONS {
            writer_a
                .write_account(
                    &key,
                    &[0xAA; 32],
                    (0xAAAA_u64 << 32) | i,
                    true,
                    0,
                    &payload,
                    1_000 + i,
                )
                .expect("writer A write succeeds");
        }
    });

    let handle_b = thread::spawn(move || {
        let payload = [0x55_u8; 137];
        for i in 0..ITERATIONS {
            writer_b
                .write_account(
                    &key,
                    &[0x55; 32],
                    (0x5555_u64 << 32) | i,
                    false,
                    0,
                    &payload,
                    20_000 + i,
                )
                .expect("writer B write succeeds");
        }
    });

    handle_a.join().expect("writer A thread joined");
    handle_b.join().expect("writer B thread joined");
    writers_done.store(true, Ordering::Release);
    let accepted = reader_handle.join().expect("reader thread joined");
    assert!(accepted >= 10, "reader should accept snapshots during concurrent writes");
}

#[rstest]
fn reopen_with_stale_odd_version_recovers_cleanly() {
    use solana_shm_accounts::layout::ShmLayout;
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};

    let tempdir = tempdir().expect("tempdir should be created");
    let shm_path = tempdir.path().join("stale_odd.shm");
    let path_str = shm_path.to_string_lossy().into_owned();
    let accounts = test_accounts(1);
    let key = accounts[0];
    let capacities = vec![128_u32];
    let config = ShmConfig {
        shm_path: path_str.clone(),
        accounts,
        capacities: capacities.clone(),
    };

    {
        let writer = ShmWriter::create(&config).expect("writer should create shm");
        writer
            .write_account(&key, &[0x11; 32], 111, false, 0, &[0x11; 32], 10)
            .expect("initial write succeeds");
        writer.set_ready();
    }

    // Simulate a crashed writer leaving an odd seqlock version (5) and partially overwritten data.
    let layout = ShmLayout::new(1, &capacities);
    let slot_header_offset = layout.slot_header_offset(0, &capacities);
    let slot_data_offset = layout.slot_data_offset(0, &capacities);
    {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&shm_path)
            .expect("open shm file for corruption");
        file.seek(SeekFrom::Start(slot_header_offset as u64))
            .expect("seek to seqlock_ver");
        file.write_all(&5_u64.to_le_bytes())
            .expect("write stale odd seqlock_ver");
        file.seek(SeekFrom::Start(slot_data_offset as u64))
            .expect("seek to slot data");
        file.write_all(&[0xEE; 16])
            .expect("write partial torn data");
        file.flush().expect("flush stale odd state");
    }

    let writer = ShmWriter::open(&path_str).expect("writer should reopen stale-odd shm");
    let reader = ShmReader::open(&path_str).expect("reader should open stale-odd shm");
    assert_eq!(
        reader.read_version(&key).expect("read version"),
        5,
        "stale odd version must be visible before recovery write"
    );

    writer
        .write_account(&key, &[0x22; 32], 222, true, 0, &[0x22; 48], 20)
        .expect("recovery write succeeds");

    // Stale odd 5 -> begin 7 (odd during write) -> end 8 (even after write).
    assert_eq!(
        reader.read_version(&key).expect("version after recovery"),
        8,
        "stale odd version 5 must advance to 7 during write and 8 after write"
    );
    let snapshot = reader.read_account(&key).expect("reader reads recovered value");
    assert_eq!(snapshot.owner, [0x22; 32]);
    assert_eq!(snapshot.lamports, 222);
    assert!(snapshot.executable);
    assert_eq!(snapshot.solana_slot, 20);
    assert_eq!(snapshot.data, vec![0x22; 48]);
}

#[rstest]
#[case::truncated_empty(0)]
#[case::truncated_mid_header(64)]
#[case::truncated_after_header_missing_offset_table(128)]
#[case::truncated_mid_offset_table(150)]
#[case::truncated_mid_slot_header(200)]
#[case::truncated_mid_slot_data(280)]
fn truncated_mapping_returns_error_on_writer_and_reader_open(#[case] truncated_len: u64) {
    let tempdir = tempdir().expect("tempdir should be created");
    let shm_path = tempdir.path().join("truncated.shm");
    let path_str = shm_path.to_string_lossy().into_owned();
    let config = ShmConfig {
        shm_path: path_str.clone(),
        accounts: test_accounts(1),
        capacities: vec![128],
    };

    {
        let writer = ShmWriter::create(&config).expect("writer should create shm");
        writer.set_ready();
    }

    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&shm_path)
        .expect("open shm to truncate");
    file.set_len(truncated_len).expect("truncate shm file");
    drop(file);

    assert!(
        matches!(ShmWriter::open(&path_str), Err(ShmError::Io(_))),
        "ShmWriter::open must reject file truncated to {truncated_len} bytes"
    );
    assert!(
        matches!(ShmReader::open(&path_str), Err(ShmError::Io(_))),
        "ShmReader::open must reject file truncated to {truncated_len} bytes"
    );
}

#[rstest]
#[case::zeroed_uninitialized_header(true)]
#[case::header_written_without_offset_table(false)]
fn cut_short_initialization_returns_error_on_writer_and_reader_open(#[case] zeroed_header: bool) {
    use solana_shm_accounts::layout::{SHM_FORMAT_VERSION, SHM_MAGIC};
    use std::io::Write;

    let tempdir = tempdir().expect("tempdir should be created");
    let shm_path = tempdir.path().join("cut_short.shm");
    let path_str = shm_path.to_string_lossy().into_owned();

    let mut bytes = vec![0_u8; 512];
    if !zeroed_header {
        bytes[0..8].copy_from_slice(&SHM_MAGIC.to_le_bytes());
        bytes[8..16].copy_from_slice(&SHM_FORMAT_VERSION.to_le_bytes());
        bytes[16..20].copy_from_slice(&1_u32.to_le_bytes());
        // Offset table entry remains all-zero (`data_offset = 0`, does not match layout).
    }

    let mut file = std::fs::File::create(&shm_path).expect("create cut-short shm");
    file.write_all(&bytes).expect("write cut-short bytes");
    file.flush().expect("flush");
    drop(file);

    if zeroed_header {
        assert!(matches!(
            ShmWriter::open(&path_str),
            Err(ShmError::InvalidMagic { .. })
        ));
        assert!(matches!(
            ShmReader::open(&path_str),
            Err(ShmError::InvalidMagic { .. })
        ));
    } else {
        assert!(matches!(ShmWriter::open(&path_str), Err(ShmError::Io(_))));
        assert!(matches!(ShmReader::open(&path_str), Err(ShmError::Io(_))));
    }
}

#[rstest]
#[case::capacity_exceeds_file(false)]
#[case::num_slots_overflows_file(true)]
fn capacity_table_larger_than_file_returns_error_on_writer_and_reader_open(
    #[case] corrupt_num_slots: bool,
) {
    use std::io::{Seek, SeekFrom, Write};

    let tempdir = tempdir().expect("tempdir should be created");
    let shm_path = tempdir.path().join("oversized_table.shm");
    let path_str = shm_path.to_string_lossy().into_owned();
    let config = ShmConfig {
        shm_path: path_str.clone(),
        accounts: test_accounts(2),
        capacities: vec![128, 128],
    };

    {
        let writer = ShmWriter::create(&config).expect("writer should create shm");
        writer.set_ready();
    }

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&shm_path)
        .expect("open shm to corrupt table");
    if corrupt_num_slots {
        // `ShmHeader::num_slots` is at byte offset 16.
        file.seek(SeekFrom::Start(16)).expect("seek num_slots");
        file.write_all(&u32::MAX.to_le_bytes())
            .expect("corrupt num_slots");
    } else {
        // First `OffsetTableEntry::data_capacity` is at offset 128 + 32 (pubkey) + 8 (data_offset) = 168.
        file.seek(SeekFrom::Start(168))
            .expect("seek entry 0 data_capacity");
        file.write_all(&(1024_u32 * 1024).to_le_bytes())
            .expect("corrupt data_capacity");
    }
    file.flush().expect("flush corrupted shm");
    drop(file);

    assert!(matches!(ShmWriter::open(&path_str), Err(ShmError::Io(_))));
    assert!(matches!(ShmReader::open(&path_str), Err(ShmError::Io(_))));
}
