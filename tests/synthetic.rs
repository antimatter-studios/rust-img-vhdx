//! End-to-end tests on hand-crafted VHDX images.
//!
//! The byte-level builders live in `tests/common/mod.rs` so the
//! corruption tests can reuse them. The small fixture is one 1 MiB
//! block; the "big" fixture adds a real (empty) log region, a 4-entry
//! BAT, and tail slack for the writer to allocate fresh blocks.

use crate::common;

use std::io::{Read, Seek, SeekFrom, Write};

use common::*;
use img_vhdx::VhdxReader;

#[test]
fn fully_present_block_round_trips() {
    let path = tmp_path("full");
    let mut data = [0u8; ONE_MIB as usize];
    for (i, byte) in data.iter_mut().enumerate() {
        *byte = (i & 0xFF) as u8;
    }
    build_vhdx(&path, &data);

    let r = VhdxReader::open(&path).unwrap();
    assert_eq!(r.virtual_size(), VIRTUAL_DISK_SIZE);
    assert_eq!(r.block_size(), BLOCK_SIZE);
    assert_eq!(r.sector_size(), SECTOR_SIZE);
    assert!(!r.has_parent());

    // Read first 4 KiB.
    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    for (i, b) in buf.iter().enumerate() {
        assert_eq!(*b, (i & 0xFF) as u8, "byte {i} mismatch");
    }

    // Read at offset 1000 KiB (still inside the single 1 MiB block).
    let mut tail = vec![0u8; 1024];
    r.read_at(1000 * 1024, &mut tail).unwrap();
    for (i, b) in tail.iter().enumerate() {
        let expected = ((1000 * 1024 + i) & 0xFF) as u8;
        assert_eq!(*b, expected);
    }
}

/// A read running off the end is refused as `OutOfBounds`, and the
/// error says how far past the end it went.
///
/// The `matches!` that used to stand here was a statement, so its
/// `bool` was discarded and nothing was asserted: the test passed on
/// the `unwrap_err()` above it, which only says the read failed
/// somehow. That matters more here than in the sibling crates, because
/// `transfer_end` has a second refusal immediately after the bounds
/// check -- a differencing image leaves the same function as
/// `Unsupported` -- and the two were indistinguishable to this test.
///
/// The three fields are asserted rather than just the variant, because
/// `size` is the reader's answer to "how big is this image" and a
/// caller sizing a buffer from a short read acts on it.
#[test]
fn out_of_bounds_read_errors() {
    let path = tmp_path("oob");
    let data = [0u8; ONE_MIB as usize];
    build_vhdx(&path, &data);

    let r = VhdxReader::open(&path).unwrap();
    let mut buf = [0u8; 16];
    match r.read_at(VIRTUAL_DISK_SIZE - 8, &mut buf) {
        Err(img_vhdx::Error::OutOfBounds { offset, len, size }) => {
            assert_eq!(
                offset,
                VIRTUAL_DISK_SIZE - 8,
                "the refusal names the wrong offset"
            );
            assert_eq!(len, 16, "the refusal names the wrong length");
            assert_eq!(
                size, VIRTUAL_DISK_SIZE,
                "the refusal names the wrong image size"
            );
        }
        other => panic!("a read eight bytes short of the end gave {other:?}"),
    }
}

#[test]
fn fs_core_blockread_size_matches_virtual() {
    let path = tmp_path("fs_core_size");
    let data = [0u8; ONE_MIB as usize];
    build_vhdx(&path, &data);

    let r = VhdxReader::open(&path).unwrap();
    assert_eq!(
        <VhdxReader as fs_core::BlockRead>::size_bytes(&r),
        VIRTUAL_DISK_SIZE
    );
}

#[test]
fn rw_open_writes_into_allocated_block() {
    let path = tmp_path("write_allocated");
    let block0 = pattern_block(1);
    build_big_vhdx(&path, &block0);

    let r = common::unsynced::open_rw_unsynced(&path);
    assert!(r.is_writable());

    // Single-sector write into allocated block 0.
    let payload = [0xC3u8; 512];
    r.write_at(2048, &payload).unwrap();

    // Read it back through the same handle.
    let mut readback = [0u8; 512];
    r.read_at(2048, &mut readback).unwrap();
    assert_eq!(readback, payload);

    // Untouched bytes inside block 0 still match the original pattern.
    let mut around = [0u8; 32];
    r.read_at(0, &mut around).unwrap();
    for (i, b) in around.iter().enumerate() {
        assert_eq!(*b, ((i as u32).wrapping_mul(2) & 0xFF) as u8);
    }
    drop(r);

    // Reopen — change must be durable.
    let r2 = VhdxReader::open(&path).unwrap();
    let mut readback = [0u8; 512];
    r2.read_at(2048, &mut readback).unwrap();
    assert_eq!(readback, payload);
}

#[test]
fn rw_open_writes_into_unallocated_block_allocates() {
    let path = tmp_path("write_unalloc");
    let block0 = pattern_block(2);
    build_big_vhdx(&path, &block0);

    let r = common::unsynced::open_rw_unsynced(&path);

    // Block 1 (virtual offset 1 MiB) is unallocated. Writing into it
    // should trigger allocation, BAT update, and the read-back should
    // see the payload + zeros for the rest of the block.
    let payload = [0x99u8; 4096];
    let virt_off = BIG_BLOCK_SIZE as u64; // start of block 1
    r.write_at(virt_off + 8192, &payload).unwrap();

    // Bytes the caller wrote.
    let mut got = [0u8; 4096];
    r.read_at(virt_off + 8192, &mut got).unwrap();
    assert_eq!(got, payload);

    // Untouched bytes inside the freshly-allocated block read as zero.
    let mut zero = [0u8; 4096];
    r.read_at(virt_off, &mut zero).unwrap();
    assert!(zero.iter().all(|b| *b == 0), "leading bytes not zero");

    drop(r);

    // Reopen and confirm allocation persisted.
    let r2 = VhdxReader::open(&path).unwrap();
    let mut got = [0u8; 4096];
    r2.read_at(virt_off + 8192, &mut got).unwrap();
    assert_eq!(got, payload);
}

#[test]
fn rw_open_multi_block_write_spans_allocated_and_unallocated() {
    let path = tmp_path("write_multiblock");
    let block0 = pattern_block(3);
    build_big_vhdx(&path, &block0);

    let r = common::unsynced::open_rw_unsynced(&path);

    // Write 1.5 MiB starting 256 KiB inside block 0 (allocated) so it
    // straddles into block 1 (unallocated, must allocate).
    let len: usize = (3 * BIG_BLOCK_SIZE as usize) / 2;
    let mut payload = vec![0u8; len];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = (i & 0xFF) as u8;
    }
    let start = 256 * 1024u64;
    r.write_at(start, &payload).unwrap();

    let mut readback = vec![0u8; len];
    r.read_at(start, &mut readback).unwrap();
    assert_eq!(readback, payload);

    drop(r);
    let r2 = VhdxReader::open(&path).unwrap();
    let mut readback = vec![0u8; len];
    r2.read_at(start, &mut readback).unwrap();
    assert_eq!(readback, payload);
}

#[test]
fn ro_open_against_writable_file_replays_dirty_log() {
    // 1. Build a clean image.
    let path = tmp_path("dirty_replay");
    let block0 = pattern_block(4);
    build_big_vhdx(&path, &block0);

    // 2. Inject a dirty log: a single-entry chain that overwrites a
    //    4 KiB sector inside block 0 with 0xEE, and a header naming it
    //    so the reader thinks the log is active.
    inject_dirty_log(&path, [0x77u8; 16]);

    // 3. Open RO. The file is RW on disk so replay can run in place.
    let r = VhdxReader::open(&path).unwrap();

    // 4. Block 0 sector at +8 KiB now reads as 0xEE — replay applied.
    let mut got = [0u8; 4096];
    r.read_at(8192, &mut got).unwrap();
    assert!(got.iter().all(|b| *b == 0xEE), "first byte: {:#x}", got[0]);

    // 5. The replay cleared log_guid (#48). A reopen that merely succeeded
    //    proved nothing: on a writable file it would replay the same
    //    idempotent chain again, and the replay also zeroes the log region,
    //    so even a read-only open finds no chain whether or not the GUID was
    //    cleared. So the header is read raw: of the two slots, the one with
    //    the higher sequence number is current, and its log_guid (bytes
    //    48..64) must be zero. Then the replayed sector is read back through
    //    a read-only device, rather than the image only being reopened.
    drop(r);
    let slot = |at: u64| {
        let h = read_region(&path, at, 4096);
        assert_eq!(&h[..4], b"head", "header slot at {at:#x}");
        (
            u64::from_le_bytes(h[8..16].try_into().unwrap()),
            h[48..64].to_vec(),
        )
    };
    let (a, b) = (slot(64 * 1024), slot(128 * 1024));
    let current_log_guid = if a.0 > b.0 { a.1 } else { b.1 };
    assert_eq!(
        current_log_guid,
        vec![0u8; 16],
        "the current header still names the replayed log"
    );
    let ro = std::sync::Arc::new(fs_core::FileDevice::open(&path).unwrap());
    let r = VhdxReader::open_on_device(ro)
        .expect("a read-only reopen succeeds only if the replay cleared log_guid");
    let mut again = [0u8; 4096];
    r.read_at(8192, &mut again).unwrap();
    assert!(
        again.iter().all(|b| *b == 0xEE),
        "the replayed sector did not persist"
    );
}

#[test]
fn open_on_device_round_trips_through_file_device() {
    let path = tmp_path("on_device");
    let block0 = pattern_block(5);
    build_big_vhdx(&path, &block0);

    let dev = std::sync::Arc::new(fs_core::FileDevice::open(&path).unwrap());
    let r = VhdxReader::open_on_device(dev).unwrap();
    assert_eq!(r.virtual_size(), BIG_VIRTUAL_DISK_SIZE);

    let mut buf = [0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    for (i, b) in buf.iter().enumerate() {
        let expected = ((i as u32).wrapping_mul(6) & 0xFF) as u8;
        assert_eq!(*b, expected, "byte {i} mismatch");
    }
}

#[test]
fn open_rw_on_device_writes_persist() {
    let path = tmp_path("rw_on_device");
    let block0 = pattern_block(6);
    build_big_vhdx(&path, &block0);

    let dev = std::sync::Arc::new(fs_core::FileDevice::open_rw(&path).unwrap());
    let r = VhdxReader::open_rw_on_device(dev).unwrap();
    assert!(r.is_writable());

    let payload = [0x55u8; 1024];
    r.write_at(4096, &payload).unwrap();
    r.flush().unwrap();

    let mut readback = [0u8; 1024];
    r.read_at(4096, &mut readback).unwrap();
    assert_eq!(readback, payload);
    drop(r);

    let r2 = VhdxReader::open(&path).unwrap();
    let mut readback = [0u8; 1024];
    r2.read_at(4096, &mut readback).unwrap();
    assert_eq!(readback, payload);
}

#[test]
fn open_rw_on_device_rejects_readonly_inner() {
    let path = tmp_path("rw_on_ro_inner");
    let block0 = pattern_block(7);
    build_big_vhdx(&path, &block0);

    let dev = std::sync::Arc::new(fs_core::FileDevice::open(&path).unwrap());
    match VhdxReader::open_rw_on_device(dev) {
        Err(img_vhdx::Error::ReadOnly) => {}
        Err(e) => panic!("expected ReadOnly, got: {e}"),
        Ok(_) => panic!("expected ReadOnly, got Ok"),
    }
}

#[test]
fn ro_open_rejects_write() {
    let path = tmp_path("ro_rejects_write");
    let block0 = pattern_block(8);
    build_big_vhdx(&path, &block0);

    let r = VhdxReader::open(&path).unwrap();
    let err = r.write_at(0, b"x").unwrap_err();
    assert!(matches!(err, img_vhdx::Error::ReadOnly));
}

/// Writing into a PartiallyPresent block is refused, not silently
/// serviced by allocating a fresh one over it.
///
/// The block's payload is on disk and its valid sectors are described by
/// a bitmap this crate does not walk — which is why `read_at` refuses
/// the state outright. The write path used to catch it in a `_ =>` arm
/// alongside the genuinely-empty states and hand it to
/// `allocate_block_for`, publishing a zeroed block over it. That
/// discards every sector the bitmap called valid, and does so while
/// reporting success.
///
/// Refusing is the only consistent answer: a reader that admits it
/// cannot interpret the block must not have a writer that overwrites it.
#[test]
fn write_to_a_partially_present_block_is_refused() {
    let path = tmp_path("write_partially_present");
    let block0 = pattern_block(2);
    build_big_vhdx(&path, &block0);

    // Re-stamp BAT entry 1 as PartiallyPresent (state 7) pointing at a
    // real, block-aligned offset, so it is well-formed rather than
    // merely corrupt.
    {
        // `WriteAt` is the portable seek-then-write in `tests/common`.
        // The positional syscall it stands in for is Unix-only, and CI
        // runs this on Windows too.
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let entry: u64 = ((BIG_DATA_BLOCK0_OFFSET >> 20) << 20) | 7;
        f.write_all_at(&entry.to_le_bytes(), BIG_BAT_OFFSET + 8)
            .unwrap();
    }

    let r = common::unsynced::open_rw_unsynced(&path);
    let virt_off = BIG_BLOCK_SIZE as u64; // start of block 1

    let err = r
        .write_at(virt_off, &[0xAAu8; 4096])
        .expect_err("a PartiallyPresent block must not be overwritten by a fresh allocation");
    let msg = format!("{err}");
    assert!(
        msg.contains("PartiallyPresent"),
        "the refusal should name the state, got: {msg}"
    );

    // And the reader still refuses it too, so the two paths agree.
    let mut buf = [0u8; 4096];
    assert!(r.read_at(virt_off, &mut buf).is_err());

    drop(r);
}

/// The in-block offset reaches the host file, and is not silently
/// collapsed to the start of the block.
///
/// Every other write test here reads back through the same reader, so
/// an error in the virtual→host offset arithmetic that applies equally
/// to `read_at` and `write_at` cancels out and the round-trip still
/// passes. That is a real risk now the arithmetic is one shared
/// definition (`block_chunks`) rather than two copies: one bug can no
/// longer disagree with itself.
///
/// So this asserts against the raw file instead — an oracle the reader
/// has no hand in. The payload must land at `host_block + in_block`,
/// and the bytes at the block's start must still be the original
/// pattern.
#[test]
fn a_write_lands_at_its_in_block_offset_in_the_host_file() {
    let path = tmp_path("in_block_offset");
    let block0 = pattern_block(1);
    build_big_vhdx(&path, &block0);

    // Deliberately not sector 0, and not sector-table-aligned either.
    const IN_BLOCK: u64 = 3 * 4096 + 512;
    let payload = [0x5Au8; 512];

    let r = common::unsynced::open_rw_unsynced(&path);
    r.write_at(IN_BLOCK, &payload).unwrap();
    drop(r);

    let at = |off: u64| read_region(&path, off, payload.len());

    assert_eq!(
        at(BIG_DATA_BLOCK0_OFFSET + IN_BLOCK),
        &payload,
        "payload must be written at the block's host offset plus the in-block offset"
    );
    assert_eq!(
        at(BIG_DATA_BLOCK0_OFFSET),
        &block0[..payload.len()],
        "the start of the block must be untouched — an in-block offset \
         collapsed to zero would have overwritten exactly this"
    );
}

/// Build a log entry carrying a single "zero" descriptor.
///
/// The encoder only emits "desc" descriptors, so the zeroing half of
/// replay has to be laid down byte by byte. Layout is signature(4) +
/// checksum(4) + entry_length(4) + tail(4) + sequence(8) +
/// descriptor_count(4) + reserved(4) + log_guid(16), then the
/// descriptor: "zero"(4) + reserved(4) + zero_length(8) +
/// file_offset(8) + sequence(8).
fn zero_descriptor_entry(seq: u64, guid: &[u8; 16], file_offset: u64, len: u64) -> Vec<u8> {
    const SECTOR: usize = 4096;
    const ENTRY_HEADER: usize = 64;
    let mut buf = vec![0u8; SECTOR];
    buf[0..4].copy_from_slice(b"loge");
    buf[8..12].copy_from_slice(&(SECTOR as u32).to_le_bytes());
    buf[16..24].copy_from_slice(&seq.to_le_bytes());
    buf[24..28].copy_from_slice(&1u32.to_le_bytes());
    buf[32..48].copy_from_slice(guid);
    let d = ENTRY_HEADER;
    buf[d..d + 4].copy_from_slice(b"zero");
    buf[d + 8..d + 16].copy_from_slice(&len.to_le_bytes());
    buf[d + 16..d + 24].copy_from_slice(&file_offset.to_le_bytes());
    buf[d + 24..d + 32].copy_from_slice(&seq.to_le_bytes());
    let crc = {
        let mut tmp = buf.clone();
        tmp[4..8].fill(0);
        crc32c::crc32c(&tmp)
    };
    buf[4..8].copy_from_slice(&crc.to_le_bytes());
    buf
}

/// Point the header at a live log so the next open replays it.
fn arm_the_log(path: &std::path::Path, entry: &[u8], log_guid: &[u8; 16]) {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    f.seek(SeekFrom::Start(BIG_LOG_OFFSET)).unwrap();
    f.write_all(entry).unwrap();

    let mut hdr = vec![0u8; HEADER_SIZE];
    hdr[0..4].copy_from_slice(b"head");
    hdr[8..16].copy_from_slice(&5u64.to_le_bytes());
    hdr[48..64].copy_from_slice(log_guid);
    hdr[66..68].copy_from_slice(&1u16.to_le_bytes());
    hdr[68..72].copy_from_slice(&BIG_LOG_LENGTH.to_le_bytes());
    hdr[72..80].copy_from_slice(&BIG_LOG_OFFSET.to_le_bytes());
    let crc = {
        let mut tmp = hdr.clone();
        tmp[4..8].fill(0);
        crc32c::crc32c(&tmp)
    };
    hdr[4..8].copy_from_slice(&crc.to_le_bytes());
    f.seek(SeekFrom::Start(HEADER2_OFFSET)).unwrap();
    f.write_all(&hdr).unwrap();
    f.flush().unwrap();
}

/// Opening a file must not damage it.
///
/// `open` is the read-only entry point, and it takes the host file
/// read-write when it can, because a dirty VHDX has to be replayed
/// before its region table, metadata and BAT mean anything. That makes
/// every log descriptor in the file a write request, and the two
/// numbers a "zero" descriptor carries -- where to start and how much
/// to erase -- came out of the same file.
///
/// What the reader did with them: erased from byte 0 for as far as the
/// descriptor asked, growing the file to make room, and then returned
/// "no valid VHDX region table found" -- so the caller was told the
/// file was not a VHDX, and not that it had just been overwritten.
#[test]
fn a_read_only_open_does_not_let_the_log_erase_the_file() {
    let path = tmp_path("hostile_zero_span");
    let block0 = pattern_block(9);
    build_big_vhdx(&path, &block0);

    let size_before = std::fs::metadata(&path).unwrap().len();
    let mut before = vec![0u8; 4096];
    {
        use std::io::Read;
        let mut f = std::fs::File::open(&path).unwrap();
        f.seek(SeekFrom::Start(BIG_DATA_BLOCK0_OFFSET)).unwrap();
        f.read_exact(&mut before).unwrap();
    }

    let log_guid = [0x99u8; 16];
    // From the very start of the file, for eight times its length.
    arm_the_log(
        &path,
        &zero_descriptor_entry(2, &log_guid, 0, BIG_TOTAL_FILE_SIZE * 8),
        &log_guid,
    );

    let outcome = VhdxReader::open(&path);
    assert!(
        outcome.is_err(),
        "a log naming a span eight times the length of the file was accepted"
    );

    let size_after = std::fs::metadata(&path).unwrap().len();
    assert_eq!(
        size_before, size_after,
        "the file grew from {size_before} to {size_after} bytes -- the \
         replay wrote past the end of it"
    );

    let mut after = vec![0u8; 4096];
    {
        use std::io::Read;
        let mut f = std::fs::File::open(&path).unwrap();
        f.seek(SeekFrom::Start(BIG_DATA_BLOCK0_OFFSET)).unwrap();
        f.read_exact(&mut after).unwrap();
    }
    assert_eq!(before, after, "the image's first data block was erased");
}

/// The log, the metadata table and the BAT are each located by an
/// offset and a `u32` length that came out of the image, and each is
/// read whole into a buffer sized from that length alone. A file of a
/// few kilobytes could ask for 4 GiB three times over.
///
/// The sibling VHD reader has always checked that its BAT fits inside
/// the file it lives in. These are the same kind of number.
#[test]
fn a_region_claiming_more_than_the_file_is_refused() {
    for (which, entry_offset) in [("BAT", 16u64), ("metadata", 16 + 32)] {
        let path = tmp_path(&format!("oversized_{which}"));
        let block0 = pattern_block(11);
        build_big_vhdx(&path, &block0);

        {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let mut rt = vec![0u8; REGION_TABLE_SIZE];
            {
                use std::io::Read;
                f.seek(SeekFrom::Start(REGION_TABLE1_OFFSET)).unwrap();
                f.read_exact(&mut rt).unwrap();
            }
            let len_at = (entry_offset + 24) as usize;
            rt[len_at..len_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            let crc = {
                let mut tmp = rt.clone();
                tmp[4..8].fill(0);
                crc32c::crc32c(&tmp)
            };
            rt[4..8].copy_from_slice(&crc.to_le_bytes());
            for at in [REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET] {
                f.seek(SeekFrom::Start(at)).unwrap();
                f.write_all(&rt).unwrap();
            }
            f.flush().unwrap();
        }

        // The open fails either way -- reading 4 GiB out of a 64 MiB
        // file comes up short. What is being asserted is that it is
        // refused by name, before the buffer is allocated and the read
        // is issued, rather than by the read running out of file.
        let outcome = VhdxReader::open(&path);
        let why = format!("{:?}", outcome.as_ref().err());
        assert!(
            why.contains("past the end of the file"),
            "a {which} region of 4 GiB in a 64 MiB file was refused as {why}, \
             which means the buffer was allocated and read first"
        );
    }
}

/// A BAT entry is one 64-bit word off the disk. `BatEntry::from_u64`
/// keeps its top 44 bits as a megabyte count, so the largest host
/// offset it can name is just under 2^64, and the reader added the
/// offset within the block to it and read there.
///
/// Past the end of the file that produced a short read, which at least
/// failed. Above `2^64 - block_size` it wrapped, and a wrapped offset
/// does not fail: it reads somewhere else in the file and hands the
/// caller those bytes as the guest's. (The wrap needs a block larger
/// than 1 MiB to reach; the bound below is what stops both.)
#[test]
fn a_bat_entry_pointing_past_the_file_is_refused_by_name() {
    let path = tmp_path("bat_past_file");
    let block0 = pattern_block(12);
    build_big_vhdx(&path, &block0);

    {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        // FullyPresent (state 6) at the highest megabyte-aligned offset
        // the encoding can express.
        let entry: u64 = 0xFFFF_FFFF_FFF0_0000 | 6;
        f.seek(SeekFrom::Start(BIG_BAT_OFFSET)).unwrap();
        f.write_all(&entry.to_le_bytes()).unwrap();
        f.flush().unwrap();
    }

    let r = VhdxReader::open(&path).unwrap();
    let mut buf = vec![0u8; 4096];
    let why = format!("{:?}", r.read_at(0, &mut buf).err());
    assert!(
        why.contains("past the file"),
        "a BAT entry at offset 2^64 - 1 MiB was refused as {why}, which means \
         the read was issued at that offset rather than refused"
    );

    drop(r);
}

// ---------------------------------------------------------------------------
// A non-zero log GUID is not the same as a log with work in it
// ---------------------------------------------------------------------------

/// The header's `log_guid` says a writer opened this file and stamped a
/// GUID. It does not say there are writes waiting to be applied: a clean
/// shutdown that failed to zero the GUID, or a log whose entries have all
/// been superseded, leaves it set with nothing pending.
///
/// So a read-only opener must not be turned away on the GUID alone. The
/// image below is readable by every other tool; the only reason it was
/// refused is that the opener could not have written to it.
#[test]
fn a_stale_log_guid_with_nothing_pending_opens_on_a_read_only_device() {
    let path = tmp_path("stale_log_guid");
    let block0 = pattern_block(11);
    build_big_vhdx(&path, &block0);

    // A live-looking log GUID over a log region that holds nothing: the
    // chain is empty, so there is nothing to replay.
    let log_guid = [0x5Au8; 16];
    arm_the_log(&path, &vec![0u8; 4096], &log_guid);

    let dev = std::sync::Arc::new(fs_core::FileDevice::open(&path).unwrap());
    let r = VhdxReader::open_on_device(dev)
        .expect("an image with nothing to replay must open on a read-only device");

    let mut got = [0u8; 64];
    r.read_at(0, &mut got).unwrap();
    assert_eq!(
        got[..],
        block0[..64],
        "the image did not read back correctly"
    );
    drop(r);
}

/// The complement, which is what stops the fix above from becoming
/// "ignore the log": a chain that really does hold unapplied entries,
/// on a device that cannot take them, is still refused — and the
/// refusal now describes the file's state rather than the opener's, so
/// a caller is told the thing it can act on.
#[test]
fn a_pending_log_on_a_read_only_device_is_still_refused() {
    let path = tmp_path("pending_log_ro");
    let block0 = pattern_block(12);
    build_big_vhdx(&path, &block0);

    let log_guid = [0x6Bu8; 16];
    arm_the_log(
        &path,
        &zero_descriptor_entry(2, &log_guid, BIG_DATA_BLOCK0_OFFSET, 4096),
        &log_guid,
    );

    let dev = std::sync::Arc::new(fs_core::FileDevice::open(&path).unwrap());
    match VhdxReader::open_on_device(dev) {
        Err(img_vhdx::Error::LogNeedsReplay) => {}
        Err(e) => panic!("expected LogNeedsReplay, got: {e}"),
        Ok(_) => panic!("a log with unapplied entries was opened on a read-only device"),
    }

    // And nothing was written: the block the log wanted zeroed is intact.
    let mut f = std::fs::File::open(&path).unwrap();
    f.seek(SeekFrom::Start(BIG_DATA_BLOCK0_OFFSET)).unwrap();
    let mut after = vec![0u8; 4096];
    use std::io::Read;
    f.read_exact(&mut after).unwrap();
    assert_eq!(
        after[..],
        block0[..4096],
        "the read-only open applied the log"
    );
}

// ---------------------------------------------------------------------------
// What replay leaves behind, and where the next write goes
// ---------------------------------------------------------------------------

/// One header slot's 4 KiB, straight off the file.
fn header_slot(path: &std::path::Path, offset: u64) -> Vec<u8> {
    read_region(path, offset, HEADER_SIZE)
}

/// `sequence_number` lives at +8, `log_guid` at +48.
fn slot_sequence(slot: &[u8]) -> u64 {
    u64::from_le_bytes(slot[8..16].try_into().unwrap())
}

fn slot_log_guid(slot: &[u8]) -> [u8; 16] {
    slot[48..64].try_into().unwrap()
}

/// A replay that grows the file leaves the block it created readable (#42).
///
/// The reader took the file's length once, at open, and `FileDevice` never
/// re-reads it, so every bounds check after a replay still used the length
/// from before it. A log that allocates a block past the old end -- the
/// post-crash mid-allocation shape `apply_chain` is written to accept --
/// then left that block refused as "BAT entry names an offset past the
/// file", on a file that was fine.
///
/// The chain here writes block 1's payload sector at the old end of the
/// file and points block 1's BAT entry there, as an allocation that
/// crashed after logging would.
#[test]
fn a_block_a_replay_allocated_past_the_old_end_reads_back() {
    let path = tmp_path("replay_grows");
    build_big_vhdx(&path, &pattern_block(6));
    let log_guid = [0x42u8; 16];

    let tail = BIG_TOTAL_FILE_SIZE;
    let mut bat_sector = vec![0u8; 4096];
    {
        let mut f = std::fs::File::open(&path).unwrap();
        f.seek(SeekFrom::Start(BIG_BAT_OFFSET)).unwrap();
        f.read_exact(&mut bat_sector).unwrap();
    }
    // Block 1: PAYLOAD_BLOCK_FULLY_PRESENT (6) at the old end, in MiB.
    let entry_1 = ((tail / ONE_MIB) << 20) | 6;
    bat_sector[8..16].copy_from_slice(&entry_1.to_le_bytes());
    let payload = vec![0xABu8; 4096];
    let grown_to = tail + 2 * 4096;
    let entry = img_vhdx::log::encode_entry(
        2,
        0,
        &log_guid,
        grown_to,
        grown_to,
        &[
            img_vhdx::log::PendingWrite {
                file_offset: tail + 4096,
                sector: payload.clone(),
            },
            img_vhdx::log::PendingWrite {
                file_offset: BIG_BAT_OFFSET,
                sector: bat_sector,
            },
        ],
    );
    {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        f.seek(SeekFrom::Start(BIG_LOG_OFFSET)).unwrap();
        f.write_all(&entry).unwrap();
        let mut hdr = vec![0u8; HEADER_SIZE];
        hdr[0..4].copy_from_slice(b"head");
        hdr[8..16].copy_from_slice(&5u64.to_le_bytes());
        hdr[48..64].copy_from_slice(&log_guid);
        hdr[66..68].copy_from_slice(&1u16.to_le_bytes());
        hdr[68..72].copy_from_slice(&BIG_LOG_LENGTH.to_le_bytes());
        hdr[72..80].copy_from_slice(&BIG_LOG_OFFSET.to_le_bytes());
        let crc = {
            let mut tmp = hdr.clone();
            tmp[4..8].fill(0);
            crc32c::crc32c(&tmp)
        };
        hdr[4..8].copy_from_slice(&crc.to_le_bytes());
        f.seek(SeekFrom::Start(HEADER2_OFFSET)).unwrap();
        f.write_all(&hdr).unwrap();
    }
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        tail,
        "fixture: the block lies past the file's end until the replay"
    );

    let r = VhdxReader::open(&path).expect("open replays the chain");
    assert!(
        std::fs::metadata(&path).unwrap().len() >= grown_to,
        "fixture: the replay grew the file"
    );
    let mut got = vec![0u8; 4096];
    r.read_at(BIG_BLOCK_SIZE as u64 + 4096, &mut got)
        .expect("the block the replay allocated reads, in the same open");
    assert_eq!(got, payload);
    drop(r);
}

/// An allocation journals only its BAT sector, so the block it names is
/// known from `last_file_offset` and not from any descriptor (Greptile on
/// #100). A crash after the log and before the block's zeros reached the
/// file leaves the file short of the block. The replay makes the file that
/// long, and the block reads as the zeros an unwritten block holds.
#[test]
fn a_replayed_allocation_named_only_by_last_file_offset_reads_as_zeros() {
    let path = tmp_path("replay_last_file_offset");
    build_big_vhdx(&path, &pattern_block(7));
    let log_guid = [0x43u8; 16];

    let tail = BIG_TOTAL_FILE_SIZE;
    let mut bat_sector = vec![0u8; 4096];
    {
        let mut f = std::fs::File::open(&path).unwrap();
        f.seek(SeekFrom::Start(BIG_BAT_OFFSET)).unwrap();
        f.read_exact(&mut bat_sector).unwrap();
    }
    let entry_1 = ((tail / ONE_MIB) << 20) | 6;
    bat_sector[8..16].copy_from_slice(&entry_1.to_le_bytes());
    let block_end = tail + u64::from(BIG_BLOCK_SIZE);
    let entry = img_vhdx::log::encode_entry(
        2,
        0,
        &log_guid,
        block_end,
        block_end,
        &[img_vhdx::log::PendingWrite {
            file_offset: BIG_BAT_OFFSET,
            sector: bat_sector,
        }],
    );
    {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        f.seek(SeekFrom::Start(BIG_LOG_OFFSET)).unwrap();
        f.write_all(&entry).unwrap();
        let mut hdr = vec![0u8; HEADER_SIZE];
        hdr[0..4].copy_from_slice(b"head");
        hdr[8..16].copy_from_slice(&5u64.to_le_bytes());
        hdr[48..64].copy_from_slice(&log_guid);
        hdr[66..68].copy_from_slice(&1u16.to_le_bytes());
        hdr[68..72].copy_from_slice(&BIG_LOG_LENGTH.to_le_bytes());
        hdr[72..80].copy_from_slice(&BIG_LOG_OFFSET.to_le_bytes());
        let crc = {
            let mut tmp = hdr.clone();
            tmp[4..8].fill(0);
            crc32c::crc32c(&tmp)
        };
        hdr[4..8].copy_from_slice(&crc.to_le_bytes());
        f.seek(SeekFrom::Start(HEADER2_OFFSET)).unwrap();
        f.write_all(&hdr).unwrap();
    }

    let r = VhdxReader::open(&path).expect("open replays the chain");
    assert!(
        std::fs::metadata(&path).unwrap().len() >= block_end,
        "the replay left the file short of the block its BAT entry names"
    );
    let mut got = vec![0xFFu8; 4096];
    r.read_at(
        u64::from(BIG_BLOCK_SIZE) + u64::from(BIG_BLOCK_SIZE) - 4096,
        &mut got,
    )
    .expect("the last sector of the recovered block reads, in the same open");
    assert_eq!(got, vec![0u8; 4096]);
    drop(r);
}

/// The first journalled write after a replay must rotate *off* the
/// header the replay wrote, not onto it.
///
/// Replay rewrites the header into the other slot with
/// `sequence_number + 1` and `log_guid` cleared, and that slot is then
/// the file's current header. The reader used to be built from the pair
/// it had before that write — the older sequence number, and the slot
/// that is now the stale one. Its first journalled write then rotated
/// onto the only current header, leaving as the fallback a header that
/// still advertises the chain the replay had just erased.
///
/// A crash in that window is what it costs: the newer slot is torn, so
/// `pick_header` falls back to the older one, which names a log whose
/// region is zeroed. Nothing replays, nothing clears the guid, and an
/// image that is in fact intact opens as dirty — or, on a read-only
/// backing store, does not open at all.
///
/// Asserting on the raw file rather than on the reader's own view,
/// because the reader's view is the thing under test.
#[test]
fn a_journalled_write_after_replay_rotates_off_the_header_replay_wrote() {
    let path = tmp_path("replay_then_write");
    build_big_vhdx(&path, &pattern_block(9));
    inject_dirty_log(&path, [0x77u8; 16]);

    let r = common::unsynced::open_rw_unsynced(&path);

    // Replay ran: slot 1 now holds sequence 6 with the guid cleared,
    // and slot 2 still holds the sequence-5 header that names the chain.
    let opened_1 = header_slot(&path, HEADER1_OFFSET);
    let opened_2 = header_slot(&path, HEADER2_OFFSET);
    assert_eq!(slot_sequence(&opened_1), 6, "replay did not rewrite slot 1");
    assert_eq!(
        slot_log_guid(&opened_1),
        [0u8; 16],
        "the guid was not cleared"
    );
    assert_eq!(slot_sequence(&opened_2), 5, "slot 2 changed unexpectedly");

    // One allocating write, entirely inside block 1, which is not on
    // disk: exactly one journalled BAT change and so exactly one header
    // rotation.
    r.write_at(BIG_BLOCK_SIZE as u64, &[0xA5u8; 4096]).unwrap();
    r.flush().unwrap();

    let written_1 = header_slot(&path, HEADER1_OFFSET);
    let written_2 = header_slot(&path, HEADER2_OFFSET);
    assert_eq!(
        written_1, opened_1,
        "the journalled write landed on the header the replay had just \
         written, so the fallback slot is the pre-replay header that \
         still names an erased chain"
    );
    assert_eq!(
        slot_sequence(&written_2),
        7,
        "the rotation did not continue from the header replay wrote"
    );
    assert_ne!(
        slot_sequence(&written_1),
        slot_sequence(&written_2),
        "both slots carry the same sequence number, which is the tie \
         `pick_header` documents as meaning the two describe the same state"
    );
}

/// Counts the bytes written into the log region.
struct CountsLogWrites {
    inner: common::unsynced::Unsynced,
    log_bytes: std::sync::atomic::AtomicU64,
}

impl fs_core::BlockRead for CountsLogWrites {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        fs_core::BlockRead::size_bytes(&self.inner)
    }
}

impl fs_core::BlockDevice for CountsLogWrites {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        let log = BIG_LOG_OFFSET..BIG_LOG_OFFSET + u64::from(BIG_LOG_LENGTH);
        let start = offset.max(log.start);
        let end = (offset + buf.len() as u64).min(log.end);
        if start < end {
            self.log_bytes
                .fetch_add(end - start, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.write_at(offset, buf)
    }
    fn flush(&self) -> fs_core::Result<()> {
        self.inner.flush()
    }
    fn is_writable(&self) -> bool {
        true
    }
    // FORWARDED, BECAUSE THE DEFAULTS ARE A REFUSAL. `set_len` defaults to
    // `Err(ReadOnly)` and `can_grow` to `false`, so a wrapper that leaves
    // them out turns a growable device into one that cannot allocate -- and
    // this double only means to count bytes, not to change what the device
    // can do.
    fn set_len(&self, new_len: u64) -> fs_core::Result<()> {
        fs_core::BlockDevice::set_len(&self.inner, new_len)
    }
    fn can_grow(&self) -> bool {
        fs_core::BlockDevice::can_grow(&self.inner)
    }
}

/// A journalled write records its entry and nothing else in the log region
/// (#45). It used to zero the whole region first: 1 MiB on this fixture,
/// and up to the 4 GiB a header may declare, for one 8 KiB entry on every
/// allocating write. Two allocations here, then the image reads back.
#[test]
fn a_journalled_write_writes_its_entry_not_the_whole_log_region() {
    let path = tmp_path("log_write_cost");
    build_big_vhdx(&path, &pattern_block(8));
    let dev = std::sync::Arc::new(CountsLogWrites {
        inner: common::unsynced::Unsynced::open(path.as_ref()).unwrap(),
        log_bytes: std::sync::atomic::AtomicU64::new(0),
    });
    let w = VhdxReader::open_rw_on_device(dev.clone()).expect("open read-write");
    w.write_at(u64::from(BIG_BLOCK_SIZE) + 100, &[0xD1; 3000])
        .expect("first allocating write");
    w.write_at(2 * u64::from(BIG_BLOCK_SIZE) + 5000, &[0xD2; 3000])
        .expect("second allocating write");
    drop(w);

    let written = dev.log_bytes.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        written > 0,
        "fixture: the writes were not journalled at all, so this measures nothing"
    );
    assert!(
        written <= 2 * 8192,
        "two journalled writes put {written} bytes into the log region, more than their two \
         8 KiB entries"
    );

    let r = VhdxReader::open(&path).expect("the image reopens");
    let mut got = [0u8; 3000];
    r.read_at(u64::from(BIG_BLOCK_SIZE) + 100, &mut got)
        .unwrap();
    assert_eq!(got, [0xD1; 3000]);
    r.read_at(2 * u64::from(BIG_BLOCK_SIZE) + 5000, &mut got)
        .unwrap();
    assert_eq!(got, [0xD2; 3000]);
}

/// A device that silently drops every write after the first `budget`, as
/// power loss would.
struct CutAfter {
    inner: common::unsynced::Unsynced,
    budget: usize,
    writes: std::sync::atomic::AtomicUsize,
}

impl fs_core::BlockRead for CutAfter {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        fs_core::BlockRead::size_bytes(&self.inner)
    }
}

impl fs_core::BlockDevice for CutAfter {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        let n = self
            .writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < self.budget {
            self.inner.write_at(offset, buf)?;
        }
        Ok(())
    }
    fn flush(&self) -> fs_core::Result<()> {
        self.inner.flush()
    }
    fn is_writable(&self) -> bool {
        true
    }
    /// AN EXTENSION SPENDS THE BUDGET, like a write does.
    ///
    /// Allocating a block now asks for the room before it writes into it
    /// (#117), so the extension is one more device operation the power can
    /// go out during -- and the crash point it creates is the interesting
    /// one: the BAT entry reaches the log naming a block the file is not
    /// long enough to hold, which is the shape the replay's own extension
    /// exists for. Reporting `Ok(())` after dropping it is the same lie as
    /// for a write: the call returned, the device did not change.
    fn set_len(&self, new_len: u64) -> fs_core::Result<()> {
        let n = self
            .writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < self.budget {
            fs_core::BlockDevice::set_len(&self.inner, new_len)?;
        }
        Ok(())
    }
    fn can_grow(&self) -> bool {
        fs_core::BlockDevice::can_grow(&self.inner)
    }
}

/// OUR READER REPLAYS THE LOG OUR WRITER LEFT, at every point a crash can
/// leave it (#48).
///
/// Every other replay test either builds its log with this crate's encoder
/// and nothing else, or hands the file to `qemu-img check -r all` first, so
/// qemu does the replaying. Here one journalled write is cut after each of
/// its device writes in turn, the file is reopened through `VhdxReader`
/// alone, and the written range must read as all old bytes or all new ones.
/// At least one cut must leave the BAT update only in the log for the reopen
/// to replay, or the replay path this exists for was never exercised.
#[test]
fn a_journalled_write_cut_anywhere_reopens_as_before_or_after() {
    // Into block 1, which the fixture leaves unallocated: the write
    // allocates it, and it is the BAT update that goes through the log.
    let start = u64::from(BIG_BLOCK_SIZE) + 12 * 1024;
    let new = [0xC7u8; 4096];
    let old = [0u8; 4096];
    let mut total = None;
    let mut replayed_cuts = 0;

    // The local `RemoveOnDrop` this loop used to carry is `TempPath` now:
    // every fixture in the suite removes itself on the way out, including
    // by a failed assertion, so the one place that had already noticed it
    // needed that stops being special (#107).
    for cut in 0.. {
        let image = tmp_path(&format!("cut{cut}"));
        let path = &*image;
        build_big_vhdx(path, &pattern_block(9));

        let dev = std::sync::Arc::new(CutAfter {
            inner: common::unsynced::Unsynced::open(path).unwrap(),
            budget: cut,
            writes: std::sync::atomic::AtomicUsize::new(0),
        });
        {
            let r = VhdxReader::open_rw_on_device(dev.clone()).unwrap();
            r.write_at(start, &new).unwrap();
            r.flush().unwrap();
        }
        let written = dev.writes.load(std::sync::atomic::Ordering::SeqCst);
        total.get_or_insert(written);

        // What the crash left on disk, before anything replays it: whether
        // block 1's BAT entry already says the block is present (the low
        // three bits; 0 is "not present").
        let bat_1 = BIG_BAT_OFFSET + 8;
        let present_on_disk = read_u64(path, bat_1) & 7 != 0;

        let r = VhdxReader::open(path).expect("the image reopens after the cut");
        let mut got = vec![0u8; new.len()];
        r.read_at(start, &mut got).unwrap();
        assert!(
            got == old || got == new,
            "cut {cut}: the range reads as a mixture of old and new bytes"
        );
        drop(r);
        // THE REPLAY DID IT: block 1's BAT entry was absent on disk after
        // the cut and is present once our reader has opened the file. Only
        // replaying the log can have written it. (The data is the writer's
        // last write, so a replayed allocation can still read as zeros;
        // the BAT is the observable.)
        let present_after = read_u64(path, bat_1) & 7 != 0;
        if !present_on_disk && present_after {
            replayed_cuts += 1;
        }
        if cut >= written {
            break;
        }
    }
    assert!(
        total.unwrap_or(0) > 1,
        "the write must span several device writes"
    );
    assert!(
        replayed_cuts > 0,
        "no cut left the BAT update only in the log for the reopen to replay"
    );
}

/// THE BAT NEVER NAMES BYTES THE FILE DOES NOT HAVE.
///
/// `VhdxReader`'s `dev_size` is the allocation lock: a writer picks the tail
/// under it and claims it, and `host_offset` then reads that number as the
/// bound on where bytes exist. Before #117 the claim came first and the
/// bytes followed — the write past the end was what made the file that long,
/// so between the two the number named bytes that were not there yet. A
/// refused write left it that way permanently.
///
/// Stated as something a reader outside the crate can check: after an
/// allocating write, the host offset the BAT hands out must be backed by
/// file. A fresh read-only open reads the block back, which it cannot do if
/// the file is short of it.
#[test]
fn an_allocation_leaves_the_file_long_enough_for_the_block_the_bat_names() {
    let path = tmp_path("alloc_extends_the_file");
    build_big_vhdx(&path, &pattern_block(11));

    // Block 1 is unallocated in the fixture, so this write allocates it.
    let payload = [0x77u8; 8192];
    {
        let r = common::unsynced::open_rw_unsynced(&path);
        r.write_at(u64::from(BIG_BLOCK_SIZE), &payload)
            .expect("a write into an unallocated block allocates it");
        r.flush().unwrap();
    }

    // What the BAT now says about block 1, read straight out of the file.
    let entry = read_u64(&path, BIG_BAT_OFFSET + 8);
    let file_bytes = file_len(&path);
    assert_eq!(
        entry & 7,
        6,
        "block 1's BAT entry does not say FullyPresent"
    );
    let host_off = entry & !((1u64 << 20) - 1);
    assert!(
        host_off >= BIG_TOTAL_FILE_SIZE,
        "the allocation reused space inside the fixture, so it never had to \
         grow the file and this test proves nothing: host_off = {host_off}"
    );
    assert!(
        file_bytes >= host_off + u64::from(BIG_BLOCK_SIZE),
        "the BAT names a block at {host_off} running to {}, and the file is \
         only {} bytes long",
        host_off + u64::from(BIG_BLOCK_SIZE),
        file_bytes
    );

    // And the bytes are readable through a reader that knows nothing of the
    // write, which is the same claim from the other side.
    let r = VhdxReader::open(&path).expect("the image reopens");
    let mut got = vec![0u8; payload.len()];
    r.read_at(u64::from(BIG_BLOCK_SIZE), &mut got).unwrap();
    assert_eq!(got, payload, "the allocated block does not read back");
}

/// A VHDX EXPOSED AS A BLOCK DEVICE DOES NOT GROW, AND SAYS SO.
///
/// `can_grow` defaults to `false`, so this would be the answer either way —
/// which is exactly why it is asserted. The guest disk is `virtual_size()`
/// long, and that number lives in the metadata region: growing it means
/// rewriting that region and the BAT sized from it, not writing past the
/// end. A filesystem layered on this device has to be told before it tries.
#[test]
fn a_vhdx_does_not_offer_to_grow_the_disk_inside_it() {
    let path = tmp_path("vhdx_does_not_grow");
    build_big_vhdx(&path, &pattern_block(12));
    let r = common::unsynced::open_rw_unsynced(&path);

    assert!(
        !fs_core::BlockDevice::can_grow(&r),
        "a VHDX offered to grow the disk inside it"
    );
    let bigger = fs_core::BlockRead::size_bytes(&r) + u64::from(BIG_BLOCK_SIZE);
    assert!(
        fs_core::BlockDevice::set_len(&r, bigger).is_err(),
        "set_len on a VHDX reported success without the guest disk changing size"
    );
    assert_eq!(
        fs_core::BlockRead::size_bytes(&r),
        r.virtual_size(),
        "the device's size stopped being the disk's virtual size"
    );
    drop(r);
}

/// A DIRTY LOG WE CANNOT ASSEMBLE IS REFUSED AT OPEN, NOT READ AS CLEAN (#41).
///
/// `open` applies the log before it reads the region table, the metadata and
/// the BAT, because those live in bytes the log may be part-way through
/// changing — the module doc at the top of `src/reader.rs` says the order is
/// not negotiable. That argument was applied to the read-only branch, where a
/// pending log on an unwritable device is refused, and not to this one: a
/// chain whose start could not be located came back as an empty `Vec`, which
/// is what a log with nothing pending returns, so `open` fell through and read
/// the stale bytes. The caller got a reader serving pre-crash data with no
/// error and no signal — a file that looks like its last writes were never
/// made rather than one that is damaged.
///
/// The entry here is well formed and committed; only its `tail` is wrong, so
/// where its sequence began is unknowable. Nothing about the image is
/// ambiguous except that.
#[test]
fn a_dirty_log_whose_chain_cannot_be_assembled_is_refused_at_open() {
    let path = tmp_path("unassemblable_chain");
    build_big_vhdx(&path, &pattern_block(13));

    // One well-formed entry at the start of the region, whose `tail` names the
    // slot immediately AFTER itself -- where there is nothing at all. Encoded
    // twice because `tail` is an offset and the entry's own length is what
    // that offset has to clear; the first call is only there to measure it,
    // and the two differ in nothing else.
    let write = || img_vhdx::log::PendingWrite {
        file_offset: BIG_DATA_BLOCK0_OFFSET + 8192,
        sector: vec![0xEEu8; 4096],
    };
    let measured = img_vhdx::log::encode_entry(
        2,
        0,
        &[0x77u8; 16],
        BIG_TOTAL_FILE_SIZE,
        BIG_TOTAL_FILE_SIZE,
        &[write()],
    );
    let nowhere = u32::try_from(measured.len()).expect("the entry is far short of 4 GiB");
    let entry = img_vhdx::log::encode_entry(
        2,
        nowhere,
        &[0x77u8; 16],
        BIG_TOTAL_FILE_SIZE,
        BIG_TOTAL_FILE_SIZE,
        &[write()],
    );
    arm_the_log(&path, &entry, &[0x77u8; 16]);

    let before = snapshot(&path);

    let err = VhdxReader::open(&path)
        .err()
        .expect("a log whose chain cannot be assembled opened as though it were clean");
    match err {
        img_vhdx::Error::LogUnassembled(m) => assert!(
            m.contains("tail"),
            "the refusal does not name what could not be resolved: {m}"
        ),
        other => panic!("refused, but not as LogUnassembled: {other:?}"),
    }

    // AND NOTHING WAS WRITTEN, which is the claim the error makes and the
    // reason it is not `LogReplay`. The whole file, byte for byte: the
    // descriptor did not land, and the log region was not erased, so the
    // entries are still there for a tool that can make sense of them.
    assert!(
        same_bytes(&path, &before),
        "the refused open changed the image"
    );

    // The same file is refused read-only too. The condition is a property of
    // the FILE, not of the opener, so a caller cannot get the stale read back
    // by asking for it without write permission.
    let ro = std::sync::Arc::new(fs_core::FileDevice::open(&path).unwrap());
    assert!(
        matches!(
            VhdxReader::open_on_device(ro),
            Err(img_vhdx::Error::LogUnassembled(_))
        ),
        "a read-only open was served the stale bytes"
    );
}

/// The library creator writes an empty dynamic image, returns a
/// read-write handle, and refuses zero, misaligned and existing files.
#[test]
fn create_writes_an_empty_dynamic_image_and_refuses_bad_sizes() {
    let path = tmp_path("created_library");
    let size = 8 * ONE_MIB;
    let r = VhdxReader::create(&path, size).expect("create the image");
    assert!(r.is_writable());
    assert_eq!(r.virtual_size(), size);
    assert_eq!(r.block_size(), BLOCK_SIZE);
    assert_eq!(r.sector_size(), SECTOR_SIZE);
    assert_eq!(r.physical_sector_size(), Some(SECTOR_SIZE));
    let mut got = vec![0xAAu8; 8192];
    r.read_at(0, &mut got).unwrap();
    assert!(got.iter().all(|&b| b == 0));
    r.write_at(4096, b"created").unwrap();
    let mut back = [0u8; 7];
    r.read_at(4096, &mut back).unwrap();
    assert_eq!(&back, b"created");
    drop(r);

    let reopened = VhdxReader::open(&path).expect("reopen");
    let mut back = [0u8; 7];
    reopened.read_at(4096, &mut back).unwrap();
    assert_eq!(&back, b"created");
    drop(reopened);

    for (name, bad) in [
        ("zero", 0u64),
        ("odd", 1000u64),
        ("sector-plus-one", 513u64),
    ] {
        let p = tmp_path(&format!("created_bad_{name}"));
        assert!(
            matches!(
                VhdxReader::create(&p, bad),
                Err(img_vhdx::Error::Corrupt(_))
            ),
            "{bad} was accepted"
        );
        assert!(!p.exists(), "{bad} left a file behind");
    }

    let existing = tmp_path("created_existing");
    std::fs::write(&existing, b"keep").unwrap();
    let err = match VhdxReader::create(&existing, size) {
        Err(e) => e,
        Ok(_) => panic!("an existing file was overwritten"),
    };
    assert!(matches!(err, img_vhdx::Error::Io(_)), "got {err:?}");
    assert_eq!(read_region(&existing, 0, 4), b"keep");
}

/// The creator refuses a sector-aligned virtual size above the format's
/// 64 TiB maximum, rather than writing an image `qemu-img` refuses.
#[test]
fn create_refuses_a_virtual_size_above_64_tib() {
    const MAX_VIRTUAL_SIZE: u64 = 64 * (1u64 << 40);
    let size = MAX_VIRTUAL_SIZE + u64::from(SECTOR_SIZE);
    let path = tmp_path("created_too_large");
    let err = match VhdxReader::create(&path, size) {
        Err(e) => e,
        Ok(_) => panic!("{size} bytes was accepted"),
    };
    assert!(matches!(err, img_vhdx::Error::Corrupt(_)), "got {err:?}");
    assert!(!path.exists(), "the refused create left a file behind");
}

/// Growing an image extends the virtual size, keeps every existing byte
/// unchanged, and makes the new tail read as zeros that can be written.
#[test]
fn resize_grows_an_image_and_leaves_existing_bytes_unchanged() {
    let path = tmp_path("resize_grow");
    let size = 8 * ONE_MIB;
    let r = VhdxReader::create(&path, size).expect("create the image");
    let payload = [0xA5u8; 4096];
    r.write_at(size - 4096, &payload).unwrap();
    let new_size = 16 * ONE_MIB;
    r.resize(new_size).expect("grow the image");
    assert_eq!(r.virtual_size(), new_size);

    let mut back = [0u8; 4096];
    r.read_at(size - 4096, &mut back).unwrap();
    assert_eq!(back, payload, "the old last sector changed");

    let mut tail = vec![0xFFu8; 8192];
    r.read_at(size, &mut tail).unwrap();
    assert!(
        tail.iter().all(|&b| b == 0),
        "the new tail did not read as zeros"
    );

    let written = [0x5Cu8; 512];
    let tail_at = new_size - 512;
    r.write_at(tail_at, &written).unwrap();
    let mut back = [0u8; 512];
    r.read_at(tail_at, &mut back).unwrap();
    assert_eq!(
        back, written,
        "a write into the new tail did not round trip"
    );

    drop(r);
    let reopened = VhdxReader::open(&path).expect("reopen the image");
    assert_eq!(reopened.virtual_size(), new_size);
    let mut back = [0u8; 4096];
    reopened.read_at(size - 4096, &mut back).unwrap();
    assert_eq!(back, payload, "the old bytes changed after reopen");
    let mut back = [0u8; 512];
    reopened.read_at(tail_at, &mut back).unwrap();
    assert_eq!(back, written, "the new tail write was lost");
}

/// A growth beyond the existing BAT region puts a new BAT at the tail,
/// updates both region-table copies, and keeps the disk readable.
#[test]
fn resize_relocates_the_bat_when_the_new_disk_needs_more_entries() {
    let path = tmp_path("resize_relocate");
    const NEW_SIZE: u64 = 128 * (1u64 << 30);
    let r = VhdxReader::create(&path, 8 * ONE_MIB).expect("create the image");
    let payload = [0x3Cu8; 4096];
    r.write_at(4096, &payload).unwrap();
    r.resize(NEW_SIZE).expect("grow past the BAT region");
    assert_eq!(r.virtual_size(), NEW_SIZE);
    let mut back = [0u8; 4096];
    r.read_at(4096, &mut back).unwrap();
    assert_eq!(back, payload);
    let mut tail = vec![0xFFu8; 4096];
    r.read_at(NEW_SIZE - 4096, &mut tail).unwrap();
    assert!(tail.iter().all(|&b| b == 0));
    let last = [0x7Eu8; 512];
    r.write_at(NEW_SIZE - 512, &last).unwrap();
    let mut back = [0u8; 512];
    r.read_at(NEW_SIZE - 512, &mut back).unwrap();
    assert_eq!(back, last);
    drop(r);

    let reopened = VhdxReader::open(&path).expect("reopen the relocated image");
    assert_eq!(reopened.virtual_size(), NEW_SIZE);
    let mut back = [0u8; 4096];
    reopened.read_at(4096, &mut back).unwrap();
    assert_eq!(back, payload);
    let mut back = [0u8; 512];
    reopened.read_at(NEW_SIZE - 512, &mut back).unwrap();
    assert_eq!(back, last);
}

/// Shrinking an image whose tail is unallocated lowers the virtual size,
/// keeps the remaining bytes, and refuses access past the new end.
#[test]
fn resize_shrinks_an_image_whose_tail_is_unallocated() {
    let path = tmp_path("resize_shrink");
    let r = VhdxReader::create(&path, 8 * ONE_MIB).expect("create the image");
    let payload = [0x96u8; 4096];
    r.write_at(4096, &payload).unwrap();
    r.resize(4 * ONE_MIB).expect("shrink the image");
    assert_eq!(r.virtual_size(), 4 * ONE_MIB);
    let mut back = [0u8; 4096];
    r.read_at(4096, &mut back).unwrap();
    assert_eq!(back, payload);

    let mut past = [0u8; 512];
    assert!(matches!(
        r.read_at(4 * ONE_MIB, &mut past),
        Err(img_vhdx::Error::OutOfBounds { .. })
    ));
    assert!(r.write_at(4 * ONE_MIB, b"x").is_err());

    drop(r);
    let reopened = VhdxReader::open(&path).expect("reopen the image");
    assert_eq!(reopened.virtual_size(), 4 * ONE_MIB);
    let mut back = [0u8; 4096];
    reopened.read_at(4096, &mut back).unwrap();
    assert_eq!(back, payload);
}

/// A shrink that would cut off allocated data is refused and leaves the
/// image byte-for-byte unchanged.
#[test]
fn resize_refuses_to_cut_off_allocated_data_and_leaves_the_image_unchanged() {
    let path = tmp_path("resize_shrink_allocated");
    let r = VhdxReader::create(&path, 8 * ONE_MIB).expect("create the image");
    r.write_at(5 * ONE_MIB, b"allocated tail").unwrap();
    drop(r);
    let r = VhdxReader::open_rw(&path).expect("open rw");
    let before = snapshot(&path);
    let err = match r.resize(4 * ONE_MIB) {
        Err(e) => e,
        Ok(()) => panic!("shrink cut off allocated data"),
    };
    assert!(matches!(err, img_vhdx::Error::Corrupt(_)), "got {err:?}");
    drop(r);
    assert!(
        same_bytes(&path, &before),
        "the refused shrink changed the image"
    );
}

/// Invalid sizes and a read-only handle are refused before changing the
/// image.
#[test]
fn resize_refuses_bad_sizes_and_read_only_without_touching_the_image() {
    const MAX_VIRTUAL_SIZE: u64 = 64 * (1u64 << 40);
    let path = tmp_path("resize_refused");
    let r = VhdxReader::create(&path, 8 * ONE_MIB).expect("create the image");
    drop(r);
    let before = snapshot(&path);
    let r = VhdxReader::open_rw(&path).expect("open rw");
    for bad in [0u64, 1000u64, 513u64, MAX_VIRTUAL_SIZE + 512] {
        match r.resize(bad) {
            Err(img_vhdx::Error::Corrupt(_)) => {}
            other => panic!("{bad} was not refused as corrupt: {other:?}"),
        }
        assert!(
            same_bytes(&path, &before),
            "{bad} changed the image before refusing"
        );
    }
    drop(r);
    let ro = VhdxReader::open(&path).expect("open read-only");
    assert!(!ro.is_writable());
    assert!(matches!(
        ro.resize(16 * ONE_MIB),
        Err(img_vhdx::Error::ReadOnly)
    ));
    assert!(same_bytes(&path, &before));
}

/// Resizing an image with a dirty log replays the log first, so the
/// pending write is present and the resize succeeds on the clean image.
#[test]
fn resize_replays_a_dirty_log_before_growing() {
    let path = tmp_path("resize_dirty_log");
    let block0 = pattern_block(6);
    build_big_vhdx(&path, &block0);
    inject_dirty_log(&path, [0x77u8; 16]);
    let r = common::unsynced::open_rw_unsynced(&path);
    let new_size = BIG_VIRTUAL_DISK_SIZE + 4 * ONE_MIB;
    r.resize(new_size).expect("resize after replay");
    assert_eq!(r.virtual_size(), new_size);
    let mut replayed = vec![0u8; 4096];
    r.read_at(8192, &mut replayed).unwrap();
    assert!(
        replayed.iter().all(|&b| b == 0xEE),
        "dirty log write was lost"
    );
    drop(r);
    let reopened = VhdxReader::open(&path).expect("reopen");
    assert_eq!(reopened.virtual_size(), new_size);
}

/// Setting `virtual_size` through the metadata API uses resize, so the
/// BAT and the virtual-disk view stay consistent and old bytes survive.
#[test]
fn set_metadata_changes_virtual_size_through_resize() {
    let path = tmp_path("set_virtual_size");
    let r = VhdxReader::create(&path, 8 * ONE_MIB).expect("create the image");
    let payload = [0xC3u8; 4096];
    r.write_at(8 * ONE_MIB - 4096, &payload).unwrap();
    r.set_metadata("virtual_size", 16 * ONE_MIB)
        .expect("set virtual_size");
    assert_eq!(r.virtual_size(), 16 * ONE_MIB);
    let mut back = [0u8; 4096];
    r.read_at(8 * ONE_MIB - 4096, &mut back).unwrap();
    assert_eq!(back, payload);
    let mut tail = vec![0xFFu8; 4096];
    r.read_at(8 * ONE_MIB, &mut tail).unwrap();
    assert!(tail.iter().all(|&b| b == 0));
    drop(r);
    let reopened = VhdxReader::open(&path).expect("reopen the image");
    assert_eq!(reopened.virtual_size(), 16 * ONE_MIB);
}

/// Setting the physical sector size updates the metadata item in place,
/// rotates the header, and survives a reopen.
#[test]
fn set_metadata_changes_physical_sector_size() {
    let path = tmp_path("set_physical_sector_size");
    let r = VhdxReader::create(&path, 8 * ONE_MIB).expect("create the image");
    assert_eq!(r.physical_sector_size(), Some(512));
    r.set_metadata("vhdx.physical_sector_size", 4096)
        .expect("set physical sector size");
    assert_eq!(r.physical_sector_size(), Some(4096));
    r.set_physical_sector_size(512).expect("set it back");
    assert_eq!(r.physical_sector_size(), Some(512));
    drop(r);
    let reopened = VhdxReader::open(&path).expect("reopen the image");
    assert_eq!(reopened.physical_sector_size(), Some(512));
}

/// Unknown, malformed and immutable metadata settings are refused, and
/// leave the image byte-for-byte unchanged.
#[test]
fn set_metadata_refuses_unknown_immutable_and_bad_values_unchanged() {
    const MAX_VIRTUAL_SIZE: u64 = 64 * (1u64 << 40);
    let path = tmp_path("set_refused");
    let r = VhdxReader::create(&path, 8 * ONE_MIB).expect("create the image");
    r.write_at(4096, b"keep me").unwrap();
    drop(r);
    let r = VhdxReader::open_rw(&path).expect("open rw");
    let before = snapshot(&path);
    for (key, value) in [
        ("no_such_key", 4096u64),
        ("block_size", 2 * ONE_MIB),
        ("vhdx.logical_sector_size", 512),
        ("format", 0),
        ("backing", 0),
        ("dirty", 0),
        ("vhdx.header_sequence", 99),
        ("vhdx.log_size", ONE_MIB),
        ("vhdx.physical_sector_size", 1000),
        ("vhdx.physical_sector_size", 0),
        ("virtual_size", 0),
        ("virtual_size", 1000),
        ("virtual_size", MAX_VIRTUAL_SIZE + 512),
    ] {
        match r.set_metadata(key, value) {
            Err(img_vhdx::Error::Corrupt(_)) => {}
            other => panic!("{key}={value} was not refused as corrupt: {other:?}"),
        }
        assert!(
            same_bytes(&path, &before),
            "{key}={value} changed the image before refusing"
        );
    }
    drop(r);
    let ro = VhdxReader::open(&path).expect("open read-only");
    assert!(matches!(
        ro.set_metadata("vhdx.physical_sector_size", 4096),
        Err(img_vhdx::Error::ReadOnly)
    ));
    assert!(same_bytes(&path, &before));
}
