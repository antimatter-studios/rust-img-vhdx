//! VHDX read/write path.
//!
//! Walks the file identifier → header → region table → metadata → BAT
//! pipeline once at open time, then resolves `read_at` / `write_at` by
//! indexing the cached BAT.
//!
//! ## Backing storage
//!
//! The reader is generic over [`fs_core::BlockDevice`]. Open from a
//! path via [`VhdxReader::open`] / [`VhdxReader::open_rw`] (the file is
//! wrapped in a [`fs_core::FileDevice`] internally), or hand in any
//! other `BlockDevice` via [`VhdxReader::open_on_device`] /
//! [`VhdxReader::open_rw_on_device`]. The on-device variants are how
//! the VHDX layer stacks on top of an FSKit-supplied block resource,
//! a slice reader, or any other host-managed device.
//!
//! ## Log replay
//!
//! Both RO and RW opens replay any pending log entries before exposing
//! the BAT. A read-only open against a writable device will replay in
//! place (so subsequent reads see post-replay state). On a non-writable
//! device a log that really does hold unapplied entries is reported as
//! `Error::LogNeedsReplay`, because we can't safely interpret the stale
//! data zones without applying the pending writes first.
//!
//! Whether anything is pending is decided by assembling the chain, not
//! by the header's `log_guid`. A non-zero GUID says a writer stamped the
//! file, which is not the same as work waiting to be done — an image
//! with a stale GUID and an empty chain opens read-only like any other.
//!
//! And a chain that cannot be assembled is `Error::LogUnassembled`, not
//! an empty chain. The stale-data argument above does not depend on who
//! is opening the file: if the log holds entries and which of them form
//! the active chain is unknowable, the region table, the metadata and
//! the BAT are being read out of bytes the log was part-way through
//! changing, whether the opener could have written or not. Both branches
//! refuse it now; the read-only one always did (#41).
//!
//! ## Regions this reader does not know
//!
//! The region table can name regions beyond the BAT and the metadata
//! table, and each entry carries a `Required` flag. The flag is a hard
//! gate rather than a hint: it is how the format reserves room for a
//! region that *transforms* the payload — an encryption region, a dedup
//! map — without an older reader quietly handing back the untransformed
//! bytes. An unknown region with the flag set is `Unsupported`; with it
//! clear it is ignored, which is what the format asks for and what keeps
//! a vendor region that is none of our business from refusing the image.
//!
//! ## Limitations
//!
//! - No differencing-chain resolution (parent VHDX). Surfaced as
//!   `Error::Unsupported`.
//! - No sector-bitmap (PARTIALLY_PRESENT) support. Reads and writes
//!   touching such a block both return `Error::Unsupported`: a fresh
//!   block published over it would discard every sector the bitmap
//!   calls valid.

use crate::bat::{chunk_ratio as compute_chunk_ratio, data_bat_index, BatEntry, PayloadState};
use crate::error::{Error, Result};
use crate::header::{Header, HEADER1_OFFSET, HEADER2_OFFSET, HEADER_SIZE, LOG_VERSION_V0};
use crate::log::{apply_chain, collect_replay_chain, encode_entry, PendingWrite, LOG_SECTOR_SIZE};
use crate::metadata::{
    item_ids, read_sector_size, read_virtual_disk_size, FileParameters, MetadataTable,
};
use crate::region_table::{
    guids, RegionTable, REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET, REGION_TABLE_SIGNATURE,
    REGION_TABLE_SIZE,
};
use fs_core::{BlockDevice, FileDevice};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const FILE_IDENTIFIER_OFFSET: u64 = 0;
const FILE_IDENTIFIER_SIGNATURE: &[u8; 8] = b"vhdxfile";

/// Encoded BAT entry width (bytes).
const BAT_ENTRY_BYTES: u64 = 8;

pub struct VhdxReader {
    /// Backing block device. All host-offset reads/writes go through
    /// here. `Arc<dyn BlockDevice>` because the trait is `Send + Sync`
    /// and the reader may live behind an `Arc` itself (FFI handles).
    dev: Arc<dyn BlockDevice>,
    /// Current device size — kept in sync with allocations because
    /// allocations grow the file at the tail.
    ///
    /// NOT A CACHE OF `dev.size_bytes()`, though it holds the same number.
    /// It is the ALLOCATION LOCK: `allocate_block_for` picks the tail and
    /// claims it under this mutex, which is what stops two writers handing
    /// out the same host offset. `size_bytes()` answers the same question
    /// with no such serialisation, so it cannot replace this.
    ///
    /// The number it holds must equal the device's length, because
    /// `host_offset` and `journal_sector_write` read it as the bound on
    /// where bytes exist. Since #117 the device is extended with `set_len`
    /// before this is raised, so it never names bytes that are not there —
    /// `the_allocation_lock_never_names_bytes_the_device_does_not_have`
    /// asserts it.
    dev_size: Mutex<u64>,
    /// Decoded header (the slot with the higher sequence_number).
    header: Mutex<Header>,
    /// Header slot the active header was read from. The next header
    /// rewrite goes into the *other* slot per the spec's two-slot
    /// rotation.
    active_header_slot: Mutex<HeaderSlot>,

    virtual_size: AtomicU64,
    block_size: u32,
    sector_size: u32,
    /// The PhysicalSectorSize metadata item, when the file carries one.
    /// Reported, never enforced: nothing this reader does depends on it.
    physical_sector_size: Mutex<Option<u32>>,
    /// Where inside the metadata region the PhysicalSectorSize item's
    /// data sits, when that item is present and readable.
    physical_sector_size_item_off: Option<u64>,
    chunk_ratio: u64,

    /// Where the BAT region lives on disk.
    ///
    /// Its *length* is not kept beside it. The length's one job is to
    /// be checked against the geometry at open — see
    /// [`bat_region_covers_the_disk`] — and once the BAT has been read
    /// the in-memory table's own length is what every later question
    /// is about. Storing it was what left it annotated as dead.
    bat_region_off: AtomicU64,
    /// The BAT region's declared length, in bytes.
    bat_region_len: AtomicU64,
    /// Where the metadata region lives on disk, and where inside it the
    /// VirtualDiskSize item's data sits.
    metadata_region_off: u64,
    virtual_size_item_off: u64,
    /// The region table as parsed (re-read after log replay), kept so a
    /// relocated BAT region can be recorded without dropping any
    /// unrelated entry.
    region_table: Mutex<RegionTable>,

    /// In-memory BAT — cached at open. Mutex-wrapped so writers can
    /// publish allocations atomically.
    bat: Mutex<Vec<BatEntry>>,
    writable: bool,
}

#[derive(Debug, Clone, Copy)]
enum HeaderSlot {
    One,
    Two,
}

impl HeaderSlot {
    fn offset(self) -> u64 {
        match self {
            HeaderSlot::One => HEADER1_OFFSET,
            HeaderSlot::Two => HEADER2_OFFSET,
        }
    }
    fn other(self) -> Self {
        match self {
            HeaderSlot::One => HeaderSlot::Two,
            HeaderSlot::Two => HeaderSlot::One,
        }
    }
}

/// Smallest payload block size the VHDX specification permits.
/// The alignment and granularity the format gives every region,
/// including the log.
///
/// The first megabyte of a VHDX is the header section — the file
/// identifier, both headers and both region tables — so no region may
/// begin inside it.
const ONE_MIB: u64 = 1024 * 1024;

/// Largest virtual disk size the VHDX specification permits: 64 TiB.
/// `qemu-img` refuses a larger one with "Image size too large; max of
/// 64TB", and a creator writing one would produce an image that no
/// conforming consumer accepts.
const MAX_VIRTUAL_SIZE: u64 = 64 << 40;

const MIN_BLOCK_SIZE: u32 = 1024 * 1024;

/// Largest payload block size the VHDX specification permits.
const MAX_BLOCK_SIZE: u32 = 256 * 1024 * 1024;

/// The message for a BAT entry in a reserved payload state.
///
/// `Error::Unsupported` carries `&'static str`, and this used to be
/// satisfied with `Box::leak(format!(...))` — which leaks a small
/// allocation every time, on a path an attacker reaches by writing a
/// reserved state into a BAT entry.
///
/// No allocation is needed. States 0, 1, 2, 3, 6 and 7 are all defined,
/// so `Reserved` can only ever hold 4 or 5; the set is closed and the
/// strings can be static. The fallback exists because `Reserved` is a
/// `u8` and nothing in the type stops a future decoder change widening
/// what reaches it.
fn reserved_state_message(v: u8) -> &'static str {
    match v {
        4 => "BAT entry reserved state 4",
        5 => "BAT entry reserved state 5",
        _ => "BAT entry in a reserved payload state",
    }
}

/// The length of a region, once it is known to be inside the file.
///
/// Every region this reader loads whole -- the log, the metadata table,
/// the BAT -- is located by an offset and a length that came out of the
/// image, and each length is a `u32`, so each one can ask for 4 GiB.
/// Sizing the buffer from the declared length alone means a file of a
/// few kilobytes can ask for all three at once.
///
/// A region that does not fit inside the file it lives in is not a
/// region, so the length is only usable once that has been established.
/// The sibling VHD reader has kept this check since it was written; the
/// numbers here are the same kind and had none.
///
/// `outside` is the message for a region that does not fit. It is
/// static because `Error::Corrupt` carries a `&'static str`, and
/// formatting one per failure would mean leaking a string for every
/// hostile file.
fn span_inside_the_file(
    dev_size: u64,
    offset: u64,
    length: u64,
    outside: &'static str,
) -> Result<usize> {
    let end = offset.checked_add(length).ok_or(Error::Corrupt(outside))?;
    if end > dev_size {
        return Err(Error::Corrupt(outside));
    }
    Ok(length as usize)
}

/// The log region has to be somewhere a region may go, before anything
/// is done with it.
///
/// `log_offset` and `log_length` were checked only inside the branch
/// that runs when the log is dirty, so on a clean image — `log_guid` all
/// zeros, which is what every image a writer closed properly looks like
/// — nothing ever read them, and the write path then used them raw.
/// `journal_sector_write` zeroes `log_length` bytes at `log_offset`
/// before splicing its entry in, so the first write to such an image
/// erases whatever those two fields name.
///
/// Measured on the four-block fixture with `log_offset` moved onto the
/// metadata region and `log_guid` left at zero, then one 4 KiB write:
///
/// ```text
/// metadata before: [6d, 65, 74, 61, 64, 61, 74, 61, ...]   "metadata"
/// write_at -> Ok(())
/// metadata after:  [6c, 6f, 67, 65, 88, ee, ce, c8, ...]   "loge"
/// reopen -> BadMetadata("signature mismatch")
/// ```
///
/// The reference tool refuses such a file at open, by name:
/// `VHDX region 2097152-3145728 overlaps with region 2097152-3145728`.
fn validate_log_region(dev_size: u64, header: &Header) -> Result<()> {
    // A log region of zero length is the format's way of saying there
    // is no log. `journal_sector_write` already declines to journal in
    // that case, so nothing is erased and there is nothing to bound.
    if header.log_length == 0 {
        return Ok(());
    }
    let len = u64::from(header.log_length);
    if !header.log_offset.is_multiple_of(ONE_MIB) || !len.is_multiple_of(ONE_MIB) {
        return Err(Error::Corrupt(
            "log region is not aligned to, or a whole number of, megabytes",
        ));
    }
    // The first megabyte holds the file identifier, both headers and
    // both region tables. Nothing else may live there.
    if header.log_offset < ONE_MIB {
        return Err(Error::Corrupt(
            "log region starts inside the file's header section",
        ));
    }
    span_inside_the_file(
        dev_size,
        header.log_offset,
        len,
        "log region reaches past the end of the file",
    )?;
    Ok(())
}

/// The regions a file declares have to be places a region may live.
///
/// Each non-empty region must start at or after the first megabyte,
/// be aligned to a megabyte boundary and end inside the file. No two
/// regions may overlap. Without this a crafted image can place the BAT
/// or metadata region on top of the header section or each other, and
/// the first write then overwrites the header or metadata that locates
/// the image (#213).
///
/// Unknown optional regions with zero length are ignored: they claim no
/// bytes and are how older fixtures record a placeholder entry.
fn validate_declared_regions(
    dev_size: u64,
    regions: &crate::region_table::RegionTable,
) -> Result<()> {
    let name_of = |guid: &[u8; 16]| -> &'static str {
        if guid == &guids::BAT {
            "BAT region"
        } else if guid == &guids::METADATA {
            "metadata region"
        } else {
            "declared region"
        }
    };
    let mut spans: Vec<(u64, u64, &'static str)> = Vec::new();
    for entry in &regions.entries {
        let is_known = entry.guid == guids::BAT || entry.guid == guids::METADATA;
        if entry.length == 0 {
            if is_known {
                return Err(Error::Corrupt(match name_of(&entry.guid) {
                    "BAT region" => "BAT region has zero length",
                    _ => "metadata region has zero length",
                }));
            }
            continue;
        }
        let name = name_of(&entry.guid);
        let offset = entry.file_offset;
        let len = u64::from(entry.length);
        if offset < ONE_MIB {
            return Err(Error::Corrupt(match name {
                "BAT region" => "BAT region starts inside the file's header section",
                "metadata region" => "metadata region starts inside the file's header section",
                _ => "declared region starts inside the file's header section",
            }));
        }
        if !offset.is_multiple_of(ONE_MIB) {
            return Err(Error::Corrupt(match name {
                "BAT region" => "BAT region is not aligned to a megabyte boundary",
                "metadata region" => "metadata region is not aligned to a megabyte boundary",
                _ => "declared region is not aligned to a megabyte boundary",
            }));
        }
        let end = offset.checked_add(len).ok_or(Error::Corrupt(match name {
            "BAT region" => "BAT region reaches past the end of the file",
            "metadata region" => "metadata region reaches past the end of the file",
            _ => "declared region reaches past the end of the file",
        }))?;
        if end > dev_size {
            return Err(Error::Corrupt(match name {
                "BAT region" => "BAT region reaches past the end of the file",
                "metadata region" => "metadata region reaches past the end of the file",
                _ => "declared region reaches past the end of the file",
            }));
        }
        spans.push((offset, end, name));
    }
    spans.sort_unstable_by_key(|&(start, _, _)| start);
    for pair in spans.windows(2) {
        if pair[1].0 < pair[0].1 {
            return Err(Error::Corrupt(
                "two declared regions overlap, so a write to one can overwrite the other",
            ));
        }
    }
    Ok(())
}

/// The log region must not sit on top of a region the file declares.
///
/// Separate from [`validate_log_region`] because it needs the region
/// table, which is read after the log is replayed — the module doc at
/// the top of this file explains why that order is not negotiable. The
/// erase that would do the damage is deferred until after this runs.
fn log_region_clear_of_declared_regions(
    regions: &crate::region_table::RegionTable,
    header: &Header,
) -> Result<()> {
    if header.log_length == 0 {
        return Ok(());
    }
    let log_start = header.log_offset;
    let log_end = log_start.saturating_add(u64::from(header.log_length));
    for entry in &regions.entries {
        let start = entry.file_offset;
        let end = start.saturating_add(u64::from(entry.length));
        if log_start < end && start < log_end {
            return Err(Error::Corrupt(
                "log region overlaps a region the file declares",
            ));
        }
    }
    Ok(())
}

impl VhdxReader {
    /// Open `path` read-only. The underlying file is wrapped in a
    /// best-effort `FileDevice` — the host file is opened RW when
    /// possible so a dirty image can be log-replayed in place; if the
    /// host file is locked or read-only the open succeeds only when
    /// the log is empty.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let p = path.as_ref();
        let dev = FileDevice::open_best_effort(p).map_err(fs_core_to_vhdx_error)?;
        let writable = dev.is_writable();
        Self::open_inner(Arc::new(dev), false, writable)
    }

    /// Open `path` read-write.
    pub fn open_rw<P: AsRef<Path>>(path: P) -> Result<Self> {
        let p = path.as_ref();
        let dev = FileDevice::open_rw(p).map_err(fs_core_to_vhdx_error)?;
        Self::open_inner(Arc::new(dev), true, true)
    }
    /// Create a new, empty dynamic VHDX image at `path` for `virtual_size`
    /// bytes, returning a read-write handle on it.
    ///
    /// The image has 1 MiB payload blocks, 512-byte logical sectors, a
    /// 1 MiB log region, BAT entries NotPresent, the required metadata
    /// items, and both valid header and region-table slots with CRC-32C.
    /// A zero, non-sector-multiple or above-64-TiB virtual size is
    /// refused, and an existing file is refused rather than clobbered.
    pub fn create<P: AsRef<Path>>(path: P, virtual_size: u64) -> Result<Self> {
        let path = path.as_ref();
        if virtual_size == 0 {
            return Err(Error::Corrupt("virtual disk size must be positive"));
        }
        if !virtual_size.is_multiple_of(u64::from(CREATE_SECTOR_SIZE)) {
            return Err(Error::Corrupt(
                "virtual disk size must be a multiple of 512 bytes",
            ));
        }
        if virtual_size > MAX_VIRTUAL_SIZE {
            return Err(Error::Corrupt(
                "virtual disk size is larger than the 64 TiB VHDX maximum",
            ));
        }
        let metadata_offset = ONE_MIB;
        let metadata_length = ONE_MIB;
        let bat_offset = 2 * ONE_MIB;
        let chunk_ratio = compute_chunk_ratio(MIN_BLOCK_SIZE, CREATE_SECTOR_SIZE);
        let chunks = virtual_size.div_ceil(u64::from(MIN_BLOCK_SIZE) * chunk_ratio);
        let bat_entries = chunks.checked_mul(chunk_ratio + 1).ok_or(Error::Corrupt(
            "virtual disk size needs more BAT entries than a u64 counts",
        ))?;
        let bat_bytes = bat_entries
            .checked_mul(BAT_ENTRY_BYTES)
            .ok_or(Error::Corrupt(
                "virtual disk size needs a BAT larger than a u64 counts",
            ))?;
        let bat_length = round_up_to_mib(bat_bytes.max(ONE_MIB))?;
        let bat_length = u32::try_from(bat_length).map_err(|_| {
            Error::Corrupt("the BAT region is larger than the region table can name")
        })?;
        let log_offset = bat_offset
            .checked_add(u64::from(bat_length))
            .ok_or(Error::Corrupt("the log region offset overflows"))?;
        let log_length = ONE_MIB as u32;
        let file_len = log_offset
            .checked_add(u64::from(log_length))
            .ok_or(Error::Corrupt("the image size overflows"))?;

        let mut seed = create_seed();
        let file_write_guid = next_guid(&mut seed);
        let data_write_guid = next_guid(&mut seed);
        let page_83_data = next_guid(&mut seed);
        let header = |sequence_number| Header {
            sequence_number,
            file_write_guid,
            data_write_guid,
            log_guid: [0u8; 16],
            log_version: LOG_VERSION_V0,
            version: crate::header::HEADER_VERSION,
            log_length,
            log_offset,
        };
        let header1 = encode_header(&header(1));
        let header2 = encode_header(&header(2));
        let region_table = encode_region_table(
            bat_offset,
            bat_length,
            metadata_offset,
            metadata_length as u32,
        );
        let metadata = encode_metadata(virtual_size, page_83_data);

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(Error::Io)?;
        let written = (|| -> Result<()> {
            file.set_len(file_len).map_err(Error::Io)?;
            write_at_file(&mut file, FILE_IDENTIFIER_OFFSET, FILE_IDENTIFIER_SIGNATURE)?;
            write_at_file(&mut file, HEADER1_OFFSET, &header1)?;
            write_at_file(&mut file, HEADER2_OFFSET, &header2)?;
            write_at_file(&mut file, REGION_TABLE1_OFFSET, &region_table)?;
            write_at_file(&mut file, REGION_TABLE2_OFFSET, &region_table)?;
            write_at_file(&mut file, metadata_offset, &metadata)?;
            std::io::Write::flush(&mut file).map_err(Error::Io)?;
            Ok(())
        })();
        if let Err(e) = written {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
        drop(file);
        match Self::open_rw(path) {
            Ok(reader) => Ok(reader),
            Err(e) => {
                let _ = std::fs::remove_file(path);
                Err(e)
            }
        }
    }

    /// Open read-only on top of an arbitrary `BlockDevice`.
    pub fn open_on_device(dev: Arc<dyn BlockDevice>) -> Result<Self> {
        let writable = dev.is_writable();
        Self::open_inner(dev, false, writable)
    }

    /// Open read-write on top of an arbitrary `BlockDevice`. The device
    /// must report `is_writable()`; otherwise the call returns
    /// `Error::ReadOnly`.
    pub fn open_rw_on_device(dev: Arc<dyn BlockDevice>) -> Result<Self> {
        if !dev.is_writable() {
            return Err(Error::ReadOnly);
        }
        Self::open_inner(dev, true, true)
    }

    /// Internal constructor. `writable` controls whether `write_at`
    /// will be allowed; `replay_capable` says whether the underlying
    /// device can absorb log replay (true when the device is RW even
    /// if the reader was opened RO).
    fn open_inner(dev: Arc<dyn BlockDevice>, writable: bool, replay_capable: bool) -> Result<Self> {
        let mut dev_size = dev.size_bytes();

        // 1. File identifier.
        let mut sig = [0u8; 8];
        dev.read_at(FILE_IDENTIFIER_OFFSET, &mut sig)
            .map_err(fs_core_to_vhdx_error)?;
        if &sig != FILE_IDENTIFIER_SIGNATURE {
            return Err(Error::NotVhdx);
        }

        // 2. Header — try both slots, pick the one with the higher
        //    sequence_number that passes CRC.
        let (mut header, mut active_slot) = pick_header(&dev, dev_size)?;

        // 2a. The log format the header declares.
        //
        // Refused here, unconditionally, rather than beside the replay
        // below: a log version this crate does not understand means the
        // log *region* is not one it can reason about at all, and a
        // later write would append to it. Gating the check on the log
        // being dirty would leave that door open.
        //
        // This is the field's whole purpose. The header CRC covers it,
        // so a file with a good checksum and an unknown log version is
        // exactly the shape a future revision of the format has — the
        // one case where the reader must stop instead of guessing.
        if header.log_version != LOG_VERSION_V0 {
            return Err(Error::Unsupported(
                "log version other than 0 (this crate parses only the v0 log format)",
            ));
        }

        // 2b. Where the log region is, checked before anything uses it
        //     — including the write path, which erases it.
        //
        //     Unconditional, and above the `log_guid` test on purpose:
        //     a clean image is exactly the one whose log fields nothing
        //     looked at, and the first write to it is what turns a bad
        //     pair of numbers into a destroyed file.
        validate_log_region(dev_size, &header)?;

        // 2c. The region table, read before anything is replayed, so
        //     that the log region can be checked against the regions
        //     the file declares BEFORE a single descriptor is applied.
        //
        //     This is the ordering the reference tool uses, and the
        //     reason to adopt it is that replay writes. A forged
        //     single-entry chain whose one descriptor names
        //     `file_offset = 0` with a zero length covering the whole
        //     file passes `allowed_extent` — that bound is at least the
        //     file's current size — so it erases the image, and the
        //     open then fails with "log region overlaps a region the
        //     file declares". The caller is told the file was bad
        //     rather than that it has just been destroyed.
        //
        //     The module's ordering note says replay must precede the
        //     region-table *read* because the log may be what fixes
        //     those bytes. That argument survives: the table is read
        //     again at step 4 and that later read is the authoritative
        //     one. This read is used for one thing only — deciding
        //     whether the log region is somewhere a replay may touch —
        //     and a table that cannot be parsed at all means that
        //     question cannot be answered, so the open stops rather
        //     than writing on the strength of a file it cannot read.
        let regions_before_replay = pick_region_table(&dev, dev_size)?;
        validate_declared_regions(dev_size, &regions_before_replay)?;
        log_region_clear_of_declared_regions(&regions_before_replay, &header)?;

        // 3. Log replay. Only attempted when log_offset and log_length
        //    are non-zero AND the log_guid is non-zero.
        //
        //    The chain is applied here; marking it consumed is deferred
        //    to step 4c, because doing so erases the log region and the
        //    header rewrite that goes with it belongs after the table
        //    has been read for real.
        let mut replayed = false;
        if !is_zero_guid(&header.log_guid) && header.log_length > 0 && header.log_offset > 0 {
            let mut log_bytes = vec![
                0u8;
                span_inside_the_file(
                    dev_size,
                    header.log_offset,
                    u64::from(header.log_length),
                    "log region reaches past the end of the file",
                )?
            ];
            dev.read_at(header.log_offset, &mut log_bytes)
                .map_err(fs_core_to_vhdx_error)?;
            let chain = collect_replay_chain(&log_bytes, &header.log_guid)?;
            if !chain.is_empty() {
                // WHETHER WE CAN WRITE IS ASKED HERE, NOT ABOVE.
                //
                // A non-zero `log_guid` says a writer opened the file
                // and stamped a GUID. It does not say anything is
                // pending: a clean shutdown that failed to zero the
                // GUID, or a log whose entries have all been
                // superseded, leaves it set with an empty chain. Only
                // `collect_replay_chain` can tell the difference, and
                // it needs no write permission to run, so nothing is
                // lost by reading the log region first.
                //
                // Asking above the read turned away every read-only
                // opener of a file that needed nothing done to it — a
                // VHDX on read-only media, inside a read-only disk
                // image, behind a block-device resource the host handed
                // over read-only, or simply a file the user does not
                // own.
                if !replay_capable {
                    return Err(Error::LogNeedsReplay);
                }
                apply_chain(&dev, &chain)?;
                replayed = true;
                // THE REPLAY MAY HAVE GROWN THE FILE (#42), and every
                // bounds check from here on -- the region table, the
                // metadata, the BAT and each read's `host_offset` -- is
                // against `dev_size`. `FileDevice::size_bytes` is the
                // length recorded at open and never re-read, so asking it
                // again would return the same stale number. What the
                // replay made the file is known exactly: see
                // `log::replayed_extent`.
                dev_size = crate::log::replayed_extent(dev_size, &chain);
            }
        }

        // 4. Region table.
        let region_table = pick_region_table(&dev, dev_size)?;
        validate_declared_regions(dev_size, &region_table)?;

        // 4a. A region this reader does not know, that the file says it
        //     must. See `RegionTable::unknown_required`: the flag exists
        //     so that a file carrying a payload transform is not read
        //     raw by an implementation that has never heard of it, and
        //     reading it raw is exactly what ignoring the flag did.
        //     `qemu-img` refuses such a file outright.
        if region_table.unknown_required().is_some() {
            return Err(Error::Unsupported(
                "a region marked Required whose GUID this crate does not recognise — \
                 the file may transform its payload in a way reading it raw would ignore",
            ));
        }

        // 4b. The log region against the regions the file declares,
        //     asked again of the table as it stands after replay.
        //
        //     Step 2c asked the same question of the table as it stood
        //     before, which is what keeps a replay from writing into a
        //     region the file has declared. This second call is not a
        //     duplicate of it: a replayed chain may have rewritten the
        //     region table itself, and it is the post-replay table that
        //     governs the erase in 4c.
        log_region_clear_of_declared_regions(&region_table, &header)?;

        // 4c. Now that the log region is known to be somewhere it may be
        //     erased, mark a replayed chain as consumed: zero the region
        //     and bump the header into the other slot with `log_guid`
        //     cleared, per the spec.
        //
        //     Deferred from step 3 deliberately. Erasing there meant a
        //     file whose `log_offset` named the metadata region had that
        //     region zeroed by the very act of opening it read-write,
        //     which is the worst version of the defect: the reader
        //     destroys the image while reporting that it repaired it.
        if replayed {
            zero_log_region(&dev, header.log_offset, header.log_length)?;
            // Take back what was written. The rewrite lands in the other
            // slot with a higher sequence number, so the reader built
            // below has to be built from *that*, or its first journalled
            // write rotates onto the only current header and leaves the
            // stale one -- which still advertises the chain just erased
            // -- as the fallback a torn write would fall back to.
            (header, active_slot) = rewrite_header_clear_log(&dev, &header, active_slot)?;
        }

        // 5. Metadata.
        let metadata_entry = region_table
            .find(&guids::METADATA)
            .ok_or(Error::Corrupt("metadata region missing"))?;
        let mut metadata_bytes = vec![
            0u8;
            span_inside_the_file(
                dev_size,
                metadata_entry.file_offset,
                u64::from(metadata_entry.length),
                "metadata region reaches past the end of the file",
            )?
        ];
        dev.read_at(metadata_entry.file_offset, &mut metadata_bytes)
            .map_err(fs_core_to_vhdx_error)?;
        let metadata = MetadataTable::parse(metadata_bytes)?;

        let file_params_bytes = metadata
            .item_data(&item_ids::FILE_PARAMETERS)
            .ok_or(Error::BadMetadata("FileParameters item missing"))?;
        let file_params = FileParameters::parse(file_params_bytes)?;

        let virtual_size_item_off = metadata
            .entries
            .iter()
            .find(|e| e.item_id == item_ids::VIRTUAL_DISK_SIZE)
            .map(|e| u64::from(e.offset))
            .ok_or(Error::BadMetadata("VirtualDiskSize item missing"))?;
        let virtual_size_bytes = metadata
            .item_data(&item_ids::VIRTUAL_DISK_SIZE)
            .ok_or(Error::BadMetadata("VirtualDiskSize item missing"))?;
        let virtual_size = read_virtual_disk_size(virtual_size_bytes)?;

        let sector_size_bytes = metadata
            .item_data(&item_ids::LOGICAL_SECTOR_SIZE)
            .ok_or(Error::BadMetadata("LogicalSectorSize item missing"))?;
        let sector_size = read_sector_size(sector_size_bytes)?;
        let physical_sector_size = metadata
            .item_data(&item_ids::PHYSICAL_SECTOR_SIZE)
            .and_then(|bytes| read_sector_size(bytes).ok());
        let physical_sector_size_item_off = if physical_sector_size.is_some() {
            metadata
                .entries
                .iter()
                .find(|e| e.item_id == item_ids::PHYSICAL_SECTOR_SIZE)
                .map(|e| u64::from(e.offset))
        } else {
            None
        };

        if !file_params.block_size.is_power_of_two() {
            return Err(Error::Corrupt("block_size not a power of two"));
        }
        if file_params.block_size < MIN_BLOCK_SIZE || file_params.block_size > MAX_BLOCK_SIZE {
            return Err(Error::Corrupt("block_size outside [1 MiB, 256 MiB]"));
        }
        if !matches!(sector_size, 512 | 4096) {
            return Err(Error::Corrupt("sector_size must be 512 or 4096"));
        }

        // A differencing image is refused here rather than at its
        // first read.
        //
        // The refusal used to live in `transfer_end`, so `open`
        // succeeded and `virtual_size`, `block_size` and `sector_size`
        // all answered — and then every read failed. A `VhdxReader` is
        // handed out as an `fs_core::BlockDevice`, and the stack above
        // it takes a successful open as "this is a usable device": what
        // it got was a device reporting a size and failing every read,
        // which a partition probe cannot tell from an I/O error on a
        // real disk. The user is then told about their hardware rather
        // than about an unsupported image type.
        //
        // Everything else unsupported is refused at open — an unknown
        // log version, a block size outside the legal range, a sector
        // size that is not 512 or 4096, a required region this crate
        // does not recognise, a non-writable device for a read-write
        // open. Differencing was the one exception, and both the README
        // and the shipped C header already list it as unsupported, so
        // this only makes the point at which it is reported match what
        // is written down.
        //
        // Deliberately before the required-item check that follows,
        // which would otherwise refuse it for a less useful reason: a
        // differencing image carries a ParentLocator item marked
        // required, which this crate does not recognise, so that check
        // would refuse it as an unrecognised required metadata item
        // instead of saying what it is.
        if file_params.has_parent() {
            return Err(Error::Unsupported(
                "a differencing VHDX (one with a parent chain), which this crate does not \
                 implement — the data lives partly in the parent, so reading this file \
                 alone would serve zeros for everything the parent still owns",
            ));
        }

        // A metadata item this reader does not know, that the file says
        // it must. The metadata twin of the region gate at 4a: the flag
        // was parsed onto `MetadataEntry` and read by nothing, so such a
        // file opened as though the item were not there. `qemu-img`
        // refuses it. See `MetadataTable::unknown_required` for why the
        // recognised set is wider than the three items decoded above.
        if metadata.unknown_required().is_some() {
            return Err(Error::Unsupported(
                "a metadata item marked Required whose GUID this crate does not recognise — \
                 the file needs something to be read correctly that this crate does not implement",
            ));
        }

        let chunk_ratio = compute_chunk_ratio(file_params.block_size, sector_size);
        if chunk_ratio == 0 {
            return Err(Error::Corrupt("chunk_ratio = 0"));
        }

        // 6. BAT.
        let bat_region = region_table
            .find(&guids::BAT)
            .ok_or(Error::Corrupt("BAT region missing"))?;
        // Inside the file first, then big enough. A region declaring
        // `u32::MAX` bytes is past the end of every real file, and
        // saying so is more use than telling its author that
        // 4,294,967,295 is not a multiple of eight.
        span_inside_the_file(
            dev_size,
            bat_region.file_offset,
            u64::from(bat_region.length),
            "BAT region reaches past the end of the file",
        )?;
        let entries = bat_region_covers_the_disk(
            bat_region.length,
            virtual_size,
            file_params.block_size,
            chunk_ratio,
        )?;
        // THE ENTRIES THE DISK NEEDS, NOT THE BYTES THE REGION DECLARES
        // (#67). The region's length is a number off the image, bounded
        // only by the file's apparent size, which a sparse file sets for
        // free: a 4 MiB disk declaring a 4 GiB region allocated 4 GiB of
        // bytes and 8 GiB of entries, then opened. A region longer than
        // the disk needs is not malformed -- qemu-img opens a 4 MiB disk
        // with a 64 MiB BAT region -- so it is not refused; the entries
        // past the last one a read can ask for are simply never loaded.
        let bat_len = entries
            .checked_mul(BAT_ENTRY_SIZE)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(Error::Corrupt(
                "the BAT is larger than this platform can hold",
            ))?;
        let mut bat_bytes = vec![0u8; bat_len];
        dev.read_at(bat_region.file_offset, &mut bat_bytes)
            .map_err(fs_core_to_vhdx_error)?;
        let mut bat = Vec::with_capacity(bat_bytes.len() / 8);
        for chunk in bat_bytes.chunks_exact(8) {
            let raw = u64::from_le_bytes(chunk.try_into().unwrap());
            bat.push(BatEntry::from_u64(raw));
        }

        Ok(Self {
            dev,
            dev_size: Mutex::new(dev_size),
            header: Mutex::new(header),
            active_header_slot: Mutex::new(active_slot),
            virtual_size: AtomicU64::new(virtual_size),
            block_size: file_params.block_size,
            sector_size,
            physical_sector_size: Mutex::new(physical_sector_size),
            physical_sector_size_item_off,
            chunk_ratio,
            bat_region_off: AtomicU64::new(bat_region.file_offset),
            bat_region_len: AtomicU64::new(u64::from(bat_region.length)),
            metadata_region_off: metadata_entry.file_offset,
            virtual_size_item_off,
            region_table: Mutex::new(region_table),
            bat: Mutex::new(bat),
            writable,
        })
    }

    pub fn virtual_size(&self) -> u64 {
        self.virtual_size.load(Ordering::Acquire)
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }

    /// The physical sector size the metadata region records, or `None`
    /// when the file carries no PhysicalSectorSize item (or one too short
    /// to hold a size). Informational: reads and writes go by
    /// [`sector_size`](Self::sector_size), the logical one.
    pub fn physical_sector_size(&self) -> Option<u32> {
        *self.physical_sector_size.lock().unwrap()
    }

    /// The metadata keys [`set_metadata`](Self::set_metadata) can change.
    ///
    /// `virtual_size` goes through [`resize`](Self::resize); the physical
    /// sector size updates the existing `PhysicalSectorSize` metadata item.
    /// Every other item is immutable or derived, and is refused.
    pub const MUTABLE_METADATA_KEYS: &'static [&'static str] = &[
        "virtual_size",
        "physical_sector_size",
        "vhdx.physical_sector_size",
    ];

    /// Change one existing mutable metadata item to `value`.
    ///
    /// `virtual_size` delegates to [`resize`](Self::resize), so the BAT and
    /// the virtual-disk view stay consistent and invalid sizes are refused
    /// before anything is written. `physical_sector_size` or
    /// `vhdx.physical_sector_size` updates the existing
    /// `PhysicalSectorSize` item, journalled through the log and followed
    /// by a header rotation.
    ///
    /// An unknown key, an immutable item, a bad value, a missing
    /// `PhysicalSectorSize` item or a read-only handle is refused before
    /// the image is changed. A key naming an immutable item is refused
    /// even when `value` equals its current value.
    pub fn set_metadata(&self, key: &str, value: u64) -> Result<()> {
        match key {
            "virtual_size" => self.set_virtual_size(value),
            "physical_sector_size" | "vhdx.physical_sector_size" => {
                let value = u32::try_from(value)
                    .map_err(|_| Error::Corrupt("physical sector size must be 512 or 4096"))?;
                self.set_physical_sector_size(value)
            }
            "block_size"
            | "logical_sector_size"
            | "vhdx.logical_sector_size"
            | "format"
            | "backing"
            | "dirty"
            | "vhdx.header_sequence"
            | "vhdx.log_size" => Err(Error::Corrupt("this VHDX metadata item is immutable")),
            _ => Err(Error::Corrupt("unknown VHDX metadata item")),
        }
    }

    /// Alias for [`set_metadata`](Self::set_metadata).
    pub fn set_metadata_item(&self, key: &str, value: u64) -> Result<()> {
        self.set_metadata(key, value)
    }

    /// Alias for setting `virtual_size` through [`resize`](Self::resize).
    pub fn set_virtual_size(&self, new_virtual_size: u64) -> Result<()> {
        self.resize(new_virtual_size)
    }

    /// Update the existing `PhysicalSectorSize` metadata item to `value`.
    ///
    /// Refused unless the handle is writable, `value` is 512 or 4096, and
    /// the file carries a readable `PhysicalSectorSize` item. The item's
    /// sector is journalled through the log, published in place, and the
    /// header rotates with the log left clean.
    pub fn set_physical_sector_size(&self, value: u32) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        if !matches!(value, 512 | 4096) {
            return Err(Error::Corrupt("physical sector size must be 512 or 4096"));
        }
        let Some(item_off) = self.physical_sector_size_item_off else {
            return Err(Error::Corrupt("PhysicalSectorSize metadata item missing"));
        };
        if self.physical_sector_size() == Some(value) {
            return Ok(());
        }
        self.journal_and_write_bytes(self.metadata_region_off + item_off, &value.to_le_bytes())?;
        *self.physical_sector_size.lock().unwrap() = Some(value);
        self.finish_resize_header()
    }

    /// Resize the virtual disk to `new_virtual_size` bytes, growing or
    /// shrinking it, and return once the new geometry is durable.
    ///
    /// The size must be positive, a multiple of 512 bytes and no larger
    /// than the format's 64 TiB maximum. Any refusal happens before a
    /// byte of the image is changed.
    ///
    /// Growing extends the BAT with NotPresent entries, so the new tail
    /// reads as zeros until written, and moves the BAT to the file's tail
    /// when the existing BAT region is too short for the new disk. All
    /// existing guest bytes are left untouched.
    ///
    /// Shrinking is refused when an allocated or partially present
    /// block would be cut off, so no data is ever discarded. When only
    /// unallocated entries lie past the new size those BAT entries are
    /// cleared to NotPresent and the new tail is no longer addressable.
    ///
    /// The VirtualDiskSize metadata item is updated, the metadata sector
    /// is journalled through the log when the log can hold an entry, and
    /// the header is rotated with fresh write GUIDs and a clean log on
    /// return.
    pub fn resize(&self, new_virtual_size: u64) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        if new_virtual_size == 0 {
            return Err(Error::Corrupt("virtual disk size must be positive"));
        }
        if !new_virtual_size.is_multiple_of(u64::from(CREATE_SECTOR_SIZE)) {
            return Err(Error::Corrupt(
                "virtual disk size must be a multiple of 512 bytes",
            ));
        }
        if new_virtual_size > MAX_VIRTUAL_SIZE {
            return Err(Error::Corrupt(
                "virtual disk size is larger than the 64 TiB VHDX maximum",
            ));
        }
        let old_virtual_size = self.virtual_size();
        if new_virtual_size == old_virtual_size {
            return Ok(());
        }

        let block_size = u64::from(self.block_size);
        let new_required =
            required_bat_entries(new_virtual_size, self.block_size, self.chunk_ratio)?;
        let new_required_usize = usize::try_from(new_required)
            .map_err(|_| Error::Corrupt("the BAT is larger than this platform can hold"))?;
        let new_bat_bytes = new_required
            .checked_mul(BAT_ENTRY_SIZE)
            .ok_or(Error::Corrupt(
                "virtual disk size needs a BAT larger than a u64 counts",
            ))?;

        let mut bat = self.bat.lock().unwrap();
        if new_virtual_size < old_virtual_size {
            let old_blocks = old_virtual_size.div_ceil(block_size);
            let new_blocks = new_virtual_size.div_ceil(block_size);
            for block in new_blocks..old_blocks {
                let idx = usize::try_from(data_bat_index(block, self.chunk_ratio))
                    .map_err(|_| Error::Corrupt("BAT index out of range"))?;
                if let Some(entry) = bat.get(idx) {
                    if !entry.state.zero_fill() {
                        return Err(Error::Corrupt(
                            "shrinking would discard allocated data past the new virtual size",
                        ));
                    }
                }
            }
        }

        let old_bat_entries = bat.len() as u64;
        let old_region_len = self.bat_region_len.load(Ordering::Acquire);
        if new_bat_bytes > old_region_len {
            let new_region_len64 = round_up_to_mib(new_bat_bytes.max(ONE_MIB))?;
            let new_region_len = u32::try_from(new_region_len64).map_err(|_| {
                Error::Corrupt("the BAT region is larger than the region table can name")
            })?;
            let old_region_off = self.bat_region_off.load(Ordering::Acquire);

            // Place the new BAT at a fresh, 1 MiB-aligned tail so the
            // old BAT and every allocated block stay where they are.
            let mut sz = self.dev_size.lock().unwrap();
            let new_region_off = round_up_to_mib(*sz)?;
            let new_dev_size = new_region_off
                .checked_add(new_region_len64)
                .ok_or(Error::Corrupt("the image size overflows"))?;
            self.dev
                .set_len(new_dev_size)
                .map_err(fs_core_to_vhdx_error)?;
            *sz = new_dev_size;
            drop(sz);

            write_zeros(&self.dev, new_region_off, new_region_len64)
                .map_err(fs_core_to_vhdx_error)?;
            if old_bat_entries > 0 {
                let mut old_bytes = vec![0u8; (old_bat_entries as usize) * 8];
                self.dev_read(old_region_off, &mut old_bytes)?;
                self.dev_write(new_region_off, &old_bytes)?;
            }
            self.dev_flush()?;

            let encoded = {
                let mut table = self.region_table.lock().unwrap();
                let bat_entry = table
                    .entries
                    .iter_mut()
                    .find(|e| e.guid == guids::BAT)
                    .ok_or(Error::Corrupt("BAT region missing"))?;
                bat_entry.file_offset = new_region_off;
                bat_entry.length = new_region_len;
                encode_region_table_entries(&table.entries)
            };
            self.dev_write(REGION_TABLE1_OFFSET, &encoded)?;
            self.dev_write(REGION_TABLE2_OFFSET, &encoded)?;
            self.dev_flush()?;

            self.bat_region_off.store(new_region_off, Ordering::Release);
            self.bat_region_len
                .store(u64::from(new_region_len), Ordering::Release);
            if new_required_usize > bat.len() {
                bat.resize(new_required_usize, BatEntry::from_u64(0));
            }
        } else if new_required_usize > bat.len() {
            let extra = new_required_usize - bat.len();
            let zeros = vec![0u8; extra * 8];
            let off =
                self.bat_region_off.load(Ordering::Acquire) + (bat.len() as u64) * BAT_ENTRY_BYTES;
            self.dev_write(off, &zeros)?;
            self.dev_flush()?;
            bat.resize(new_required_usize, BatEntry::from_u64(0));
        } else if new_required_usize < bat.len() {
            let drop_entries = bat.len() - new_required_usize;
            let zeros = vec![0u8; drop_entries * 8];
            let off = self.bat_region_off.load(Ordering::Acquire)
                + (new_required_usize as u64) * BAT_ENTRY_BYTES;
            self.dev_write(off, &zeros)?;
            self.dev_flush()?;
            bat.truncate(new_required_usize);
        }
        drop(bat);

        self.journal_and_write_bytes(
            self.metadata_region_off + self.virtual_size_item_off,
            &new_virtual_size.to_le_bytes(),
        )?;
        self.virtual_size.store(new_virtual_size, Ordering::Release);
        self.finish_resize_header()
    }

    /// Write `bytes` at an absolute file offset, journalling each sector
    /// it touches through the log before publishing it in place.
    fn journal_and_write_bytes(&self, abs_off: u64, bytes: &[u8]) -> Result<()> {
        let mut done = 0usize;
        let mut at = abs_off;
        while done < bytes.len() {
            let sector_off = at & !((LOG_SECTOR_SIZE as u64) - 1);
            let in_sector = (at - sector_off) as usize;
            let take = (bytes.len() - done).min(LOG_SECTOR_SIZE - in_sector);
            let mut sector = vec![0u8; LOG_SECTOR_SIZE];
            self.dev_read(sector_off, &mut sector)?;
            sector[in_sector..in_sector + take].copy_from_slice(&bytes[done..done + take]);
            self.journal_sector_write(sector_off, &sector)?;
            self.dev_write(sector_off, &sector)?;
            self.dev_flush()?;
            done += take;
            at += take as u64;
        }
        Ok(())
    }

    /// Rotate the header after a resize and leave the log clean: if the
    /// metadata write journalled an entry, erase the region and rewrite
    /// the header in the other slot with `log_guid` cleared; otherwise
    /// bump the sequence number and stir the write GUIDs into the other
    /// slot.
    fn finish_resize_header(&self) -> Result<()> {
        let mut header = self.header.lock().unwrap();
        let mut active_slot = self.active_header_slot.lock().unwrap();
        if !is_zero_guid(&header.log_guid) && header.log_length > 0 {
            zero_log_region(&self.dev, header.log_offset, header.log_length)?;
            let (new_header, next_slot) =
                rewrite_header_clear_log(&self.dev, &header, *active_slot)?;
            *header = new_header;
            *active_slot = next_slot;
            return Ok(());
        }
        let next_seq = header.sequence_number.wrapping_add(1);
        let mut new_header = header.clone();
        new_header.sequence_number = next_seq;
        stir_sequence_into_guid(&mut new_header.file_write_guid, next_seq);
        stir_sequence_into_guid(&mut new_header.data_write_guid, next_seq);
        let bytes = encode_header(&new_header);
        let next_slot = active_slot.other();
        self.dev_write(next_slot.offset(), &bytes)?;
        self.dev_flush()?;
        *header = new_header;
        *active_slot = next_slot;
        Ok(())
    }

    /// Whether this image has a parent — always `false`.
    ///
    /// A differencing image is refused at open, so a live reader is
    /// never one. Kept because callers ask it, and answering `false`
    /// truthfully describes every reader that exists; removing it would
    /// break them for no gain.
    pub fn has_parent(&self) -> bool {
        false
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Where a block's payload sits in the host file, or a refusal.
    ///
    /// `file_offset` comes from a BAT entry, which is one 64-bit word
    /// off the disk: `BatEntry::from_u64` keeps its top 44 bits as a
    /// megabyte count, so the largest it can name is just under 2^64.
    /// Adding the offset within the block -- up to 256 MiB -- wrapped,
    /// and a wrapped offset is not a read that fails: it is a read that
    /// succeeds somewhere else in the file and hands the caller
    /// unrelated bytes as though they were the guest's.
    fn host_offset(&self, file_offset: u64, in_block: u64, len: usize) -> Result<u64> {
        let dev_size = *self.dev_size.lock().unwrap();
        let start = file_offset
            .checked_add(in_block)
            .ok_or(Error::Corrupt("BAT entry names an offset past the file"))?;
        let end = start
            .checked_add(len as u64)
            .ok_or(Error::Corrupt("BAT entry names an offset past the file"))?;
        if end > dev_size {
            return Err(Error::Corrupt("BAT entry names an offset past the file"));
        }
        Ok(start)
    }

    fn dev_read(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        self.dev.read_at(off, buf).map_err(fs_core_to_vhdx_error)
    }

    fn dev_write(&self, off: u64, buf: &[u8]) -> Result<()> {
        self.dev.write_at(off, buf).map_err(fs_core_to_vhdx_error)
    }

    fn dev_flush(&self) -> Result<()> {
        self.dev.flush().map_err(fs_core_to_vhdx_error)
    }

    /// The end offset of a transfer, or an error saying why it cannot
    /// happen. `None` means "nothing to do" — a zero-length transfer.
    ///
    /// `read_at` and `write_at` opened with the same fifteen lines, and
    /// the only real difference was the sentence in the differencing
    /// error — which is gone, because a differencing image is now
    /// refused at open and cannot reach either. What is left is one
    /// definition of which offsets are in range, so the two entry
    /// points cannot drift on it.
    fn transfer_end(&self, offset: u64, len: u64) -> Result<Option<u64>> {
        if len == 0 {
            return Ok(None);
        }
        let end = offset
            .checked_add(len)
            .ok_or(Error::Corrupt("offset+len overflow"))?;
        let size = self.virtual_size();
        if end > size {
            return Err(Error::OutOfBounds { offset, len, size });
        }
        Ok(Some(end))
    }

    /// The BAT entry for a block index, or `Corrupt` if the index is
    /// past the table.
    ///
    /// Scoped so the lock is released before the caller touches the
    /// device: holding the BAT mutex across an I/O would serialise
    /// every reader on the slowest one, and `write_at` would deadlock
    /// against `allocate_block_for`, which takes it again.
    fn bat_entry_at(&self, bat_idx: usize) -> Result<BatEntry> {
        let bat = self.bat.lock().unwrap();
        bat.get(bat_idx)
            .copied()
            .ok_or(Error::Corrupt("BAT index out of range"))
    }

    /// Split `offset..end` into the pieces that fall in one block each.
    ///
    /// Returns, per piece: the byte offset within the block, the BAT
    /// index that block lives at, and the piece's position and length
    /// within the caller's buffer. The first piece may start mid-block
    /// and the last may end mid-block; the ones between are whole
    /// blocks.
    ///
    /// This is the arithmetic both `read_at` and `write_at` were doing
    /// inline. Getting it wrong silently mis-addresses data rather than
    /// failing, which is the kind of bug two copies can disagree on for
    /// a long time without anyone noticing.
    fn block_chunks(&self, offset: u64, end: u64) -> Result<Vec<BlockChunk>> {
        let block_size = self.block_size as u64;
        let block_mask = block_size - 1;
        let mut chunks = Vec::new();
        let mut cursor = offset;
        let mut buf_pos = 0usize;
        while cursor < end {
            let in_block = cursor & block_mask;
            let virt_block_idx = cursor / block_size;
            let chunk_len = std::cmp::min(block_size - in_block, end - cursor) as usize;
            chunks.push(BlockChunk {
                in_block,
                bat_idx: data_bat_index(virt_block_idx, self.chunk_ratio) as usize,
                buf_pos,
                chunk_len,
            });
            cursor += chunk_len as u64;
            buf_pos += chunk_len;
        }
        Ok(chunks)
    }

    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let Some(end) = self.transfer_end(offset, buf.len() as u64)? else {
            return Ok(());
        };

        for chunk in self.block_chunks(offset, end)? {
            let BlockChunk {
                in_block,
                bat_idx,
                buf_pos,
                chunk_len,
            } = chunk;
            let dst = &mut buf[buf_pos..buf_pos + chunk_len];
            let entry = self.bat_entry_at(bat_idx)?;

            // Every variant is named. The previous `s if s.zero_fill()`
            // arm plus `_ => unreachable!()` hid exhaustiveness from the
            // compiler, so adding a PayloadState variant would have
            // become a runtime panic on attacker-supplied bytes rather
            // than a build failure.
            match entry.state {
                PayloadState::FullyPresent => {
                    let host_off = self.host_offset(entry.file_offset, in_block, dst.len())?;
                    self.dev_read(host_off, dst)?;
                }
                PayloadState::NotPresent
                | PayloadState::Undefined
                | PayloadState::Zero
                | PayloadState::Unmapped => {
                    dst.fill(0);
                }
                PayloadState::PartiallyPresent => {
                    return Err(Error::Unsupported(
                        "PartiallyPresent block (sector-bitmap walking not implemented)",
                    ));
                }
                PayloadState::Reserved(v) => {
                    return Err(Error::Unsupported(reserved_state_message(v)));
                }
            }
        }
        Ok(())
    }

    /// Write `buf` at virtual `offset`. Behaviour by BAT state:
    ///
    /// - `FullyPresent`: direct write through to the existing host
    ///   block.
    /// - `NotPresent` / `Undefined` / `Zero` / `Unmapped`: allocate a
    ///   fresh host block at the device tail, zero-init it, write the
    ///   user payload at the in-block offset, journal the BAT mutation
    ///   through the log, then publish the BAT entry on disk.
    /// - `PartiallyPresent`: refused with `Error::Unsupported`. The
    ///   sector bitmap is not walked, and publishing a fresh block over
    ///   it would discard every sector the bitmap calls valid.
    ///
    /// Crash-safety, where the BAT mutation is journalled: it is
    /// committed to the log first (with `dev.flush()` after the log
    /// write), then the BAT entry is rewritten in place, then the header
    /// is bumped to a fresh sequence_number with `file_write_guid`
    /// invalidated. A crash after the log commit but before the header
    /// bump is recovered on the next open by replaying the log; a crash
    /// before the log commit loses only the in-flight write.
    ///
    /// Not every mutation is journalled: `journal_sector_write` returns
    /// `Ok(())` without writing a log entry when the log region is absent
    /// or too small for one entry, or the entry is larger than the
    /// region, and the BAT entry is published regardless. Nor does the
    /// log describe a whole multi-block write afterwards: each
    /// allocation journals separately into the same region (#45).
    pub fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let Some(end) = self.transfer_end(offset, buf.len() as u64)? else {
            return Ok(());
        };

        for chunk in self.block_chunks(offset, end)? {
            let BlockChunk {
                in_block,
                bat_idx,
                buf_pos,
                chunk_len,
            } = chunk;
            let src = &buf[buf_pos..buf_pos + chunk_len];
            let entry = self.bat_entry_at(bat_idx)?;

            let host_block_off = match entry.state {
                PayloadState::FullyPresent => entry.file_offset,

                // Nothing on disk yet, or defined to read as zero: a
                // fresh zero-initialised block is exactly right.
                PayloadState::NotPresent
                | PayloadState::Undefined
                | PayloadState::Zero
                | PayloadState::Unmapped => self.allocate_block_for(bat_idx)?,

                // NOT allocatable. A partially-present block has payload
                // on disk whose valid sectors are described by a bitmap
                // this crate does not walk — `read_at` refuses it for
                // that reason. Allocating a fresh block here would
                // publish a zeroed one over it and DISCARD those
                // sectors, which is worse than refusing: the reader
                // admits it cannot interpret the block, so the writer
                // must not overwrite it either.
                PayloadState::PartiallyPresent => {
                    return Err(Error::Unsupported(
                        "write to a PartiallyPresent block (sector-bitmap walking not implemented)",
                    ));
                }

                PayloadState::Reserved(v) => {
                    return Err(Error::Unsupported(reserved_state_message(v)));
                }
            };

            // Direct payload write into the (possibly newly-allocated,
            // zero-initialised) host block.
            let host_off = self.host_offset(host_block_off, in_block, src.len())?;
            self.dev_write(host_off, src)?;
        }

        self.dev_flush()?;
        Ok(())
    }

    pub fn flush(&self) -> Result<()> {
        if !self.writable {
            return Ok(());
        }
        self.dev_flush()
    }

    /// Allocate a fresh host block for `bat_idx` at the device tail,
    /// zero-init it, journal the BAT mutation through the log, then
    /// publish the BAT entry. Returns the host offset of the new block.
    fn allocate_block_for(&self, bat_idx: usize) -> Result<u64> {
        let block_size = self.block_size as u64;

        // Pick a block-aligned offset at the device tail.
        let mut sz = self.dev_size.lock().unwrap();
        let aligned = (*sz + (block_size - 1)) & !(block_size - 1);
        let new_block_off = aligned;
        let new_dev_size = new_block_off + block_size;

        // ASK FOR THE ROOM, RATHER THAN LETTING THE WRITE TAKE IT.
        //
        // The zero-init below ends at exactly `new_dev_size`, one block past
        // where the device currently ends, and `write_at` refuses a write
        // that ends past `size_bytes()` -- rust-fs-core#70 and #75, where a
        // growing file and a fixed `size_bytes()` meant the two halves of
        // one device disagreed about where it ended. `set_len` is the growth
        // asked for out loud (rust-fs-core#161), and it is the only reason
        // this allocation used to work.
        //
        // ORDER MATTERS, AND SO DOES THE LOCK. `dev_size` is what
        // `host_offset` and `journal_sector_write` read as the device's
        // bound, so it may never name bytes the device does not have yet:
        // the file grows first, the bound second, both under the one lock.
        // A refusal therefore leaves `dev_size` describing the device that
        // is actually there.
        self.dev
            .set_len(new_dev_size)
            .map_err(fs_core_to_vhdx_error)?;
        *sz = new_dev_size;
        drop(sz);

        // Zero-init the block on disk so reads from sectors the caller
        // didn't touch return zeros (matches FullyPresent semantics).
        let zeros = vec![0u8; block_size as usize];
        self.dev_write(new_block_off, &zeros)?;
        self.dev_flush()?;

        // Build the new BAT entry (FullyPresent state = 6 at
        // new_block_off). The on-disk encoding stores file_offset_in_mb
        // in the top 44 bits and the state in the bottom 3.
        let new_raw = (new_block_off & !((1u64 << 20) - 1)) | 6u64;
        debug_assert_eq!(new_raw & 0x7, 6);

        // Compute on-disk position of this BAT entry and the
        // surrounding 4 KiB sector that contains it.
        let entry_off_in_region = (bat_idx as u64) * BAT_ENTRY_BYTES;
        let entry_off_on_disk = self.bat_region_off.load(Ordering::Acquire) + entry_off_in_region;
        let sector_off = entry_off_on_disk & !((LOG_SECTOR_SIZE as u64) - 1);
        let entry_off_in_sector = (entry_off_on_disk - sector_off) as usize;

        // Read the current sector, splice the new BAT entry, write
        // through the log first, then publish in place.
        let mut sector = vec![0u8; LOG_SECTOR_SIZE];
        self.dev_read(sector_off, &mut sector)?;
        sector[entry_off_in_sector..entry_off_in_sector + 8]
            .copy_from_slice(&new_raw.to_le_bytes());

        self.journal_sector_write(sector_off, &sector)?;

        // Now publish the BAT entry on disk.
        self.dev_write(sector_off, &sector)?;
        self.dev_flush()?;

        // Update in-memory BAT.
        {
            let mut bat = self.bat.lock().unwrap();
            bat[bat_idx] = BatEntry::from_u64(new_raw);
        }

        Ok(new_block_off)
    }

    /// Write a 4 KiB sector image through the log: bump the header's
    /// sequence_number into the *other* header slot with a fresh
    /// log_guid, encode a one-descriptor log entry, splice it into the
    /// log region, flush.
    ///
    /// # It does not always journal, and returns `Ok` when it does not
    ///
    /// Two conditions make it fall back to writing without a log: a log
    /// region too small to hold one entry (absent, or under 8 KiB), and
    /// an entry larger than the whole region. Both return `Ok(())`,
    /// which a caller cannot distinguish from a journalled write.
    ///
    /// So the crash guarantee is conditional: WHERE THIS JOURNALS, a
    /// crash before the in-place write completes is recovered by replay
    /// on next open. Where it skips, the write is not crash-safe and
    /// nothing says so at the call site.
    ///
    /// The fallback is deliberate — refusing the write outright would
    /// make images with a small log unwritable, and most have at least
    /// 1 MiB. Whether silence is the right way to report it is a design
    /// question this comment does not settle; it only stops the
    /// contract claiming more than the code delivers.
    ///
    /// # What this depends on, in another module
    ///
    /// This splices an entry **wherever it finds room** in the log
    /// region, and records nowhere that it did so. That is only safe
    /// because [`crate::log::collect_replay_chain`] probes *every* slot
    /// and never stops early — it says so, and this depends on it.
    ///
    /// If replay ever gained an early exit (stopping at the first empty
    /// slot, say, which is a natural-looking optimisation for a
    /// circular buffer), entries this writer placed after a gap would
    /// stop being replayed, and the crash guarantee above would quietly
    /// become false. The invariant lives in two modules; this half is
    /// the one that would not notice it breaking.
    fn journal_sector_write(&self, file_offset: u64, sector: &[u8]) -> Result<()> {
        debug_assert_eq!(sector.len(), LOG_SECTOR_SIZE);

        let mut header = self.header.lock().unwrap();
        let mut active_slot = self.active_header_slot.lock().unwrap();

        // If the log region is too small to hold one entry, fall back
        // to writing without a log. Better than refusing the write —
        // and most VHDX images have at least 1 MiB of log.
        if header.log_length == 0 || header.log_offset == 0 || header.log_length < 8192 {
            return Ok(());
        }

        // Pick a fresh log_guid + sequence_number for this entry. We
        // bump sequence_number monotonically and derive the new
        // log_guid from it so both slots stay distinguishable.
        let new_seq = header.sequence_number.wrapping_add(1);
        let mut new_log_guid = header.log_guid;
        stir_sequence_into_guid(&mut new_log_guid, new_seq);

        // Encode a single-descriptor entry covering this sector.
        let dev_size = *self.dev_size.lock().unwrap();
        let entry = encode_entry(
            new_seq,
            0,
            &new_log_guid,
            dev_size,
            dev_size,
            &[PendingWrite {
                file_offset,
                sector: sector.to_vec(),
            }],
        );
        if entry.len() as u64 > header.log_length as u64 {
            // Entry doesn't fit — skip journaling.
            return Ok(());
        }
        // Splice at the start of the region, WITHOUT ERASING IT FIRST (#45).
        //
        // Replay needs this entry to be the whole of its chain and to sit
        // where its `tail: 0` says. Both hold without a clear. The chain is
        // the entries carrying the log GUID the header names, and this
        // write names a GUID of its own (`new_log_guid`, stirred above), so
        // nothing else in the region belongs to it; and every entry this
        // writer makes is this one size at this one offset, so the
        // previous one is overwritten whole rather than left half-visible.
        // A torn overwrite leaves a slot that fails its checksum under a
        // header still naming the previous GUID, whose write has already
        // landed in place.
        //
        // The clear used to write `log_length` zero bytes -- 1 MiB on a
        // qemu-img image, up to 4 GiB as the header allows -- to record
        // one 8 KiB entry, on every allocating write.
        self.dev_write(header.log_offset, &entry)?;
        self.dev_flush()?;

        // Bump the header into the *other* slot. Update sequence_number,
        // log_guid, file_write_guid (per spec, invalidates other readers'
        // caches), data_write_guid.
        let next_slot = active_slot.other();
        let mut new_header = header.clone();
        new_header.sequence_number = new_seq;
        new_header.log_guid = new_log_guid;
        stir_sequence_into_guid(&mut new_header.file_write_guid, new_seq);
        stir_sequence_into_guid(&mut new_header.data_write_guid, new_seq);

        let header_bytes = encode_header(&new_header);
        self.dev_write(next_slot.offset(), &header_bytes)?;
        self.dev_flush()?;

        *header = new_header;
        *active_slot = next_slot;
        Ok(())
    }
}

/// Derive a fresh GUID by stirring `seq` into an existing one.
///
/// # What this is, and what it is not
///
/// It is **not** any UUID algorithm. VHDX asks only that
/// `file_write_guid`, `data_write_guid` and `log_guid` **change** when
/// the file is opened for writing, so that a reader which saw an older
/// value knows its cached state is stale. It does not ask for
/// randomness, uniqueness across machines, or an RFC 4122 shape — a
/// value that differs from the last one is the whole requirement.
///
/// So: XOR the little-endian sequence number over bytes 8..16.
///
/// - **Byte 8** because the sequence number already lives at offset
///   8..16 of the header, so the two halves stay aligned in a hex dump
///   — the same eight bytes in both places.
/// - **XOR** because it is reversible and cannot collapse: a distinct
///   `seq` always yields a distinct result from the same input, so two
///   consecutive writes cannot produce the same GUID.
/// - **Not the top eight bytes**, which carry whatever the creating
///   tool put there; leaving them alone keeps the value recognisable as
///   descended from the original.
///
/// # The all-zero guard
///
/// All-zero is the spec's sentinel for *"no write in progress"*, so a
/// derived GUID must never land on it — a `log_guid` of zero would tell
/// the next opener there is no log to replay. It can only happen if the
/// input was itself the XOR of `seq`, which is vanishingly unlikely and
/// still worth refusing rather than hoping.
/// One piece of a transfer that falls entirely inside a single block.
///
/// A transfer of any size crosses block boundaries; each crossing needs
/// its own BAT lookup, because the blocks either side may be in
/// different states and at unrelated host offsets. This names the four
/// numbers that describe a piece so the walk reads as a walk instead of
/// as arithmetic.
struct BlockChunk {
    /// Byte offset of this piece within its block.
    in_block: u64,
    /// Index of the BAT entry describing that block.
    bat_idx: usize,
    /// Where this piece starts in the caller's buffer.
    buf_pos: usize,
    /// How many bytes this piece covers.
    chunk_len: usize,
}

fn stir_sequence_into_guid(guid: &mut [u8; 16], seq: u64) {
    for (i, b) in seq.to_le_bytes().iter().enumerate() {
        guid[8 + i] ^= *b;
    }
    if guid.iter().all(|b| *b == 0) {
        guid[0] = 1;
    }
}

/// Read `len` bytes at `off` and parse them, or `None`.
///
/// The four probe blocks in `pick_header` and `pick_region_table` were
/// the same six lines each: bounds-check the offset against the device,
/// read, parse, keep it only if it parsed.
///
/// A parse failure is deliberately **not** an error. Both structures
/// are written in two copies precisely so one can be unreadable — a
/// crash between the two writes leaves exactly that — and the caller's
/// job is to prefer whichever survived. An I/O failure *is* an error,
/// because it says nothing about the copy's contents.
fn probe_at<T>(
    dev: &Arc<dyn BlockDevice>,
    dev_size: u64,
    off: u64,
    len: usize,
    parse: impl Fn(&[u8]) -> Result<T>,
) -> Result<Option<T>> {
    if dev_size < off + len as u64 {
        return Ok(None);
    }
    let mut buf = vec![0u8; len];
    dev.read_at(off, &mut buf).map_err(fs_core_to_vhdx_error)?;
    Ok(parse(&buf).ok())
}

fn pick_header(dev: &Arc<dyn BlockDevice>, dev_size: u64) -> Result<(Header, HeaderSlot)> {
    let h1 = probe_at(dev, dev_size, HEADER1_OFFSET, HEADER_SIZE, Header::parse)?;
    let h2 = probe_at(dev, dev_size, HEADER2_OFFSET, HEADER_SIZE, Header::parse)?;
    match (h1, h2) {
        (Some(a), Some(b)) => {
            // On a tie, slot 1 wins. The two are written alternately
            // and the sequence number is bumped on every write, so a
            // tie means both copies describe the same state — either is
            // correct, and picking one deterministically keeps the
            // choice reproducible.
            if a.sequence_number >= b.sequence_number {
                Ok((a, HeaderSlot::One))
            } else {
                Ok((b, HeaderSlot::Two))
            }
        }
        (Some(a), None) => Ok((a, HeaderSlot::One)),
        (None, Some(b)) => Ok((b, HeaderSlot::Two)),
        (None, None) => Err(Error::NoValidHeader),
    }
}

fn pick_region_table(dev: &Arc<dyn BlockDevice>, dev_size: u64) -> Result<RegionTable> {
    for off in [REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET] {
        if let Some(t) = probe_at(dev, dev_size, off, REGION_TABLE_SIZE, RegionTable::parse)? {
            return Ok(t);
        }
    }
    Err(Error::NoValidRegionTable)
}

fn is_zero_guid(g: &[u8; 16]) -> bool {
    g.iter().all(|b| *b == 0)
}

/// Largest single write used to zero a range.
///
/// A zero descriptor names a length taken straight off disk, and a log
/// region can be megabytes; writing it in one call would allocate a
/// buffer of whatever the file asked for. One megabyte is small enough
/// that a pathological length costs time rather than memory, and large
/// enough that the loop is not the cost.
pub(crate) const ZERO_CHUNK: usize = 1024 * 1024;

/// Write `len` zero bytes at `off`, in [`ZERO_CHUNK`]-sized writes.
///
/// The buffer is allocated once and re-sliced, rather than per chunk.
///
/// Errors come back as `fs_core`'s, because the two callers map them
/// differently — the reader to `Error::Io`, the log replayer to
/// `Error::LogReplay` with its own context. That difference is the only
/// thing the two copies of this loop actually differed in, and it
/// belongs to the caller.
pub(crate) fn write_zeros(
    dev: &Arc<dyn BlockDevice>,
    off: u64,
    len: u64,
) -> std::result::Result<(), fs_core::Error> {
    let zeros = vec![0u8; ZERO_CHUNK];
    let mut remaining = len;
    let mut cur = off;
    while remaining > 0 {
        let n = std::cmp::min(remaining, ZERO_CHUNK as u64) as usize;
        dev.write_at(cur, &zeros[..n])?;
        cur += n as u64;
        remaining -= n as u64;
    }
    Ok(())
}

fn zero_log_region(dev: &Arc<dyn BlockDevice>, off: u64, len: u32) -> Result<()> {
    write_zeros(dev, off, len as u64).map_err(fs_core_to_vhdx_error)?;
    dev.flush().map_err(fs_core_to_vhdx_error)?;
    Ok(())
}

/// Rewrite the active header slot with `log_guid` zeroed (sentinel for
/// "log is empty") and a bumped sequence_number. Used after a successful
/// log replay to mark the chain as consumed.
fn rewrite_header_clear_log(
    dev: &Arc<dyn BlockDevice>,
    header: &Header,
    active_slot: HeaderSlot,
) -> Result<(Header, HeaderSlot)> {
    let mut new_header = header.clone();
    new_header.sequence_number = header.sequence_number.wrapping_add(1);
    new_header.log_guid = [0u8; 16];

    let bytes = encode_header(&new_header);
    // Write into the *other* slot so a crash mid-write doesn't lose
    // the previous good header.
    let other = active_slot.other();
    dev.write_at(other.offset(), &bytes)
        .map_err(fs_core_to_vhdx_error)?;
    dev.flush().map_err(fs_core_to_vhdx_error)?;
    // Handed back rather than dropped: after this returns, the file's
    // current header is this one, in this slot. A caller that kept the
    // pair it passed in is holding the older of the two, and every
    // rotation it does from there is off by one slot and one sequence
    // number.
    Ok((new_header, other))
}

/// How many BAT entries a disk of `virtual_size` bytes needs, counting
/// the interleaved sector-bitmap entries.
fn required_bat_entries(virtual_size: u64, block_size: u32, chunk_ratio: u64) -> Result<u64> {
    if virtual_size == 0 {
        return Ok(0);
    }
    let last_block = virtual_size.div_ceil(u64::from(block_size)) - 1;
    let highest_index = data_bat_index(last_block, chunk_ratio);
    highest_index.checked_add(1).ok_or(Error::Corrupt(
        "the disk needs more BAT entries than a u64 counts",
    ))
}

/// The BAT region has to be big enough for the disk it describes.
///
/// The region table declares a length and the metadata declares a
/// virtual size, and the two are independent statements about the same
/// table. Nothing compared them: the BAT was loaded from whatever
/// length the region declared, and a region too short for the disk was
/// accepted.
///
/// The shortfall then surfaced on a *read*, as "BAT index out of
/// range", the first time a caller touched a block past the end of the
/// table. Three things wrong with that, none of them wrong bytes:
///
/// * the error blames the BAT entry, when the inconsistency is in the
///   region declaration;
/// * it is per-read, so a caller that only touches the low blocks — a
///   partition probe reading the first sectors, say — gets a clean open
///   and clean reads from an image whose upper half cannot be addressed
///   at all;
/// * on the write path it arrives after `transfer_end` has already said
///   the offset is in range, which reads as the reader contradicting
///   itself.
///
/// Everything needed to check it is known by the time the BAT is read.
/// The last payload block is `ceil(virtual_size / block_size) - 1`, and
/// `data_bat_index` maps that to the highest index a read can ask for;
/// the region must hold one more entry than that index.
///
/// A length that is not a whole number of entries is refused rather
/// than rounded. `chunks_exact(8)` silently drops a trailing partial
/// entry, so a region declaring 8N+4 bytes loaded as N entries and the
/// four bytes went unexamined — a declaration nobody wrote on purpose,
/// and the kind of near-miss that is worth hearing about.
///
/// Returns how many entries the disk needs, which is what the caller
/// loads: never more than the region holds, and never more than the
/// disk's own geometry calls for.
fn bat_region_covers_the_disk(
    region_len: u32,
    virtual_size: u64,
    block_size: u32,
    chunk_ratio: u64,
) -> Result<u64> {
    if !u64::from(region_len).is_multiple_of(BAT_ENTRY_SIZE) {
        return Err(Error::Corrupt(
            "the BAT region's length is not a whole number of 8-byte entries",
        ));
    }
    if virtual_size == 0 {
        return Ok(0);
    }
    let last_block = virtual_size.div_ceil(u64::from(block_size)) - 1;
    let highest_index = crate::bat::data_bat_index(last_block, chunk_ratio);
    let required_entries = highest_index.checked_add(1).ok_or(Error::Corrupt(
        "the disk needs more BAT entries than a u64 counts",
    ))?;
    let have_entries = u64::from(region_len) / BAT_ENTRY_SIZE;
    if have_entries < required_entries {
        return Err(Error::Corrupt(
            "the BAT region is too short for the disk it describes",
        ));
    }
    Ok(required_entries)
}

/// Bytes per BAT entry.
const BAT_ENTRY_SIZE: u64 = 8;

/// Logical sector size of an image the creator writes.
const CREATE_SECTOR_SIZE: u32 = 512;

/// Where the required metadata item data lives inside its 1 MiB region.
const METADATA_ITEM_DATA_OFFSET: usize = 64 * 1024;

fn round_up_to_mib(bytes: u64) -> Result<u64> {
    bytes
        .checked_add(ONE_MIB - 1)
        .map(|v| v & !(ONE_MIB - 1))
        .ok_or(Error::Corrupt("the image layout overflows"))
}

fn write_at_file(file: &mut std::fs::File, offset: u64, bytes: &[u8]) -> Result<()> {
    std::io::Seek::seek(file, std::io::SeekFrom::Start(offset)).map_err(Error::Io)?;
    std::io::Write::write_all(file, bytes).map_err(Error::Io)?;
    Ok(())
}

fn create_seed() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (u64::from(std::process::id()) << 32)
}

fn next_guid(state: &mut u64) -> [u8; 16] {
    let mut out = [0u8; 16];
    for i in 0..2 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        out[i * 8..i * 8 + 8].copy_from_slice(&z.to_le_bytes());
    }
    if out.iter().all(|&b| b == 0) {
        out[0] = 1;
    }
    out
}

fn encode_region_table(
    bat_offset: u64,
    bat_length: u32,
    metadata_offset: u64,
    metadata_length: u32,
) -> Vec<u8> {
    let entries = [
        crate::region_table::RegionEntry {
            guid: guids::BAT,
            file_offset: bat_offset,
            length: bat_length,
            required: false,
        },
        crate::region_table::RegionEntry {
            guid: guids::METADATA,
            file_offset: metadata_offset,
            length: metadata_length,
            required: false,
        },
    ];
    encode_region_table_entries(&entries)
}

fn encode_region_table_entries(entries: &[crate::region_table::RegionEntry]) -> Vec<u8> {
    let mut table = vec![0u8; REGION_TABLE_SIZE];
    table[0..4].copy_from_slice(REGION_TABLE_SIGNATURE);
    table[8..12].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    for (i, entry) in entries.iter().enumerate() {
        let at = 16 + i * 32;
        table[at..at + 16].copy_from_slice(&entry.guid);
        table[at + 16..at + 24].copy_from_slice(&entry.file_offset.to_le_bytes());
        table[at + 24..at + 28].copy_from_slice(&entry.length.to_le_bytes());
        let required = u32::from(entry.required);
        table[at + 28..at + 32].copy_from_slice(&required.to_le_bytes());
    }
    let crc = crate::region_table::compute_crc(&table)
        .expect("the encoded region table is a full 64 KiB");
    table[4..8].copy_from_slice(&crc.to_le_bytes());
    table
}

fn encode_metadata(virtual_size: u64, page_83_data: [u8; 16]) -> Vec<u8> {
    let mut region = vec![0u8; ONE_MIB as usize];
    region[0..8].copy_from_slice(crate::metadata::METADATA_SIGNATURE);
    region[10..12].copy_from_slice(&5u16.to_le_bytes());
    let data = METADATA_ITEM_DATA_OFFSET;
    let items = [
        (item_ids::FILE_PARAMETERS, data as u32, 8u32, 0x4u32),
        (item_ids::VIRTUAL_DISK_SIZE, data as u32 + 8, 8u32, 0x6u32),
        (item_ids::PAGE_83_DATA, data as u32 + 16, 16u32, 0x6u32),
        (
            item_ids::LOGICAL_SECTOR_SIZE,
            data as u32 + 32,
            4u32,
            0x6u32,
        ),
        (
            item_ids::PHYSICAL_SECTOR_SIZE,
            data as u32 + 36,
            4u32,
            0x6u32,
        ),
    ];
    for (i, (item_id, offset, length, flags)) in items.into_iter().enumerate() {
        let at = 32 + i * 32;
        region[at..at + 16].copy_from_slice(&item_id);
        region[at + 16..at + 20].copy_from_slice(&offset.to_le_bytes());
        region[at + 20..at + 24].copy_from_slice(&length.to_le_bytes());
        region[at + 24..at + 28].copy_from_slice(&flags.to_le_bytes());
    }
    region[data..data + 4].copy_from_slice(&MIN_BLOCK_SIZE.to_le_bytes());
    region[data + 4..data + 8].copy_from_slice(&0u32.to_le_bytes());
    region[data + 8..data + 16].copy_from_slice(&virtual_size.to_le_bytes());
    region[data + 16..data + 32].copy_from_slice(&page_83_data);
    region[data + 32..data + 36].copy_from_slice(&CREATE_SECTOR_SIZE.to_le_bytes());
    region[data + 36..data + 40].copy_from_slice(&CREATE_SECTOR_SIZE.to_le_bytes());
    region
}

/// Encode a `Header` into the 4 KiB on-disk representation with a
/// fresh CRC-32C in the checksum field.
pub fn encode_header(h: &Header) -> Vec<u8> {
    let mut buf = vec![0u8; HEADER_SIZE];
    buf[0..4].copy_from_slice(b"head");
    buf[8..16].copy_from_slice(&h.sequence_number.to_le_bytes());
    buf[16..32].copy_from_slice(&h.file_write_guid);
    buf[32..48].copy_from_slice(&h.data_write_guid);
    buf[48..64].copy_from_slice(&h.log_guid);
    // The file's own declared log version, not a constant: a rewrite
    // must not quietly reset the format a file says it is in. The value
    // can only ever be LOG_VERSION_V0 here, because `open_inner` refuses
    // anything else before a `Header` reaches this function -- but
    // encoding what we parsed is what keeps that true if the refusal
    // ever moves.
    buf[64..66].copy_from_slice(&h.log_version.to_le_bytes());
    buf[66..68].copy_from_slice(&h.version.to_le_bytes());
    buf[68..72].copy_from_slice(&h.log_length.to_le_bytes());
    buf[72..80].copy_from_slice(&h.log_offset.to_le_bytes());
    let crc = crate::header::compute_crc(&buf)
        .expect("encode_header builds the buffer at HEADER_SIZE, so the CRC cannot refuse it");
    buf[4..8].copy_from_slice(&crc.to_le_bytes());
    buf
}

// ---------------------------------------------------------------------------
// fs_core::BlockRead / BlockDevice bridge
// ---------------------------------------------------------------------------

impl fs_core::BlockRead for VhdxReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        VhdxReader::read_at(self, offset, buf).map_err(vhdx_to_fs_core_error)
    }
    fn size_bytes(&self) -> u64 {
        self.virtual_size()
    }
}

impl fs_core::BlockDevice for VhdxReader {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        VhdxReader::write_at(self, offset, buf).map_err(vhdx_to_fs_core_error)
    }
    fn flush(&self) -> fs_core::Result<()> {
        VhdxReader::flush(self).map_err(vhdx_to_fs_core_error)
    }
    fn is_writable(&self) -> bool {
        VhdxReader::is_writable(self)
    }
    /// SPELLED OUT RATHER THAN DEFAULTED, so the answer is a decision and
    /// not an omission.
    ///
    /// A guest disk exposed through this device is `virtual_size()` long,
    /// and that number is in the image's metadata region — growing it means
    /// rewriting that region and the BAT sized from it, which is not
    /// something a caller can ask for by writing past the end. `set_len`
    /// keeps its default, `Err(ReadOnly)`, and a filesystem layered on a
    /// VHDX is told up front that this device does not grow.
    fn can_grow(&self) -> bool {
        false
    }
}

fn vhdx_to_fs_core_error(e: Error) -> fs_core::Error {
    match e {
        Error::Io(io) => fs_core::Error::Io(io),
        Error::OutOfBounds { offset, len, size } => {
            fs_core::Error::OutOfBounds { offset, len, size }
        }
        Error::ReadOnly => fs_core::Error::ReadOnly,
        // Both mean "this needs a writable device", which is the only
        // thing a `BlockDevice` consumer can act on, so the distinction
        // this crate draws between the opener and the file does not
        // survive the narrower vocabulary -- and should not cost a
        // caller the actionable code.
        Error::LogNeedsReplay => fs_core::Error::ReadOnly,
        other => fs_core::Error::Custom(other.to_string()),
    }
}

fn fs_core_to_vhdx_error(e: fs_core::Error) -> Error {
    match e {
        fs_core::Error::Io(io) => Error::Io(io),
        fs_core::Error::ShortRead { offset, want, got } => Error::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("short read at {offset}: wanted {want} got {got}"),
        )),
        fs_core::Error::ReadOnly => Error::ReadOnly,
        fs_core::Error::OutOfBounds { offset, len, size } => {
            Error::OutOfBounds { offset, len, size }
        }
        fs_core::Error::Custom(s) => Error::LogReplay(s),
    }
}

#[cfg(test)]
mod shared_helper_tests {
    use super::*;

    /// The required entry count counts the sector-bitmap entries the
    /// BAT interleaves, not just the payload blocks.
    ///
    /// Every `chunk_ratio` payload entries are followed by one
    /// sector-bitmap entry, so a disk spanning several chunks needs
    /// more entries than it has blocks. Deriving the count from the
    /// block number alone under-counts by one entry per chunk boundary
    /// crossed, and the region that is short by exactly that much is
    /// then accepted.
    ///
    /// It is checked here rather than through an image because
    /// crossing a chunk boundary takes 4,097 blocks — over 4 GiB at the
    /// smallest legal block size — and a fixture that large would not
    /// be built. `chunk_ratio` is a parameter of the function, so the
    /// arithmetic can be asked the question directly.
    #[test]
    fn the_required_bat_length_counts_the_interleaved_bitmap_entries() {
        const BLOCK: u32 = 1 << 20;
        const RATIO: u64 = 4;

        // Nine blocks at a chunk ratio of four: blocks 0..3 in chunk 0,
        // 4..7 in chunk 1, block 8 in chunk 2, with a bitmap entry
        // after each full chunk. `data_bat_index(8, 4)` is 10, so
        // eleven entries.
        let virtual_size = 9 * u64::from(BLOCK);
        assert_eq!(crate::bat::data_bat_index(8, RATIO), 10);

        bat_region_covers_the_disk(11 * 8, virtual_size, BLOCK, RATIO)
            .expect("eleven entries is what this disk needs");
        match bat_region_covers_the_disk(10 * 8, virtual_size, BLOCK, RATIO) {
            Err(Error::Corrupt(m)) => assert!(
                m.contains("too short"),
                "refused, but not for its length: {m}"
            ),
            other => panic!("ten entries for a disk needing eleven gave {other:?}"),
        }

        // And the count a reader ignoring the interleave would compute
        // — nine, one per block — is refused, which is the mistake this
        // test exists for.
        assert!(
            bat_region_covers_the_disk(9 * 8, virtual_size, BLOCK, RATIO).is_err(),
            "a region sized by block count alone was accepted"
        );
    }

    /// A disk of no size needs no entries.
    ///
    /// `virtual_size / block_size - 1` underflows at zero, and the
    /// subtraction is unguarded arithmetic on a value that comes off
    /// the image. A zero-sized disk is refused elsewhere, so this is
    /// about the function being total rather than about the image.
    #[test]
    fn a_zero_length_disk_needs_no_bat_entries() {
        bat_region_covers_the_disk(0, 0, 1 << 20, 4).expect("nothing to cover");
    }

    /// `encode_header` used to write a literal `0` for `log_version`,
    /// so any image this crate rewrote — which every replay does, via
    /// `rewrite_header_clear_log` — had its declared log format silently
    /// reset. A rewrite must not change what format a file says it is
    /// in, and the round trip is what pins that.
    #[test]
    fn encoding_a_header_preserves_the_log_version_it_carries() {
        let mut h = Header {
            sequence_number: 9,
            file_write_guid: [0xAA; 16],
            data_write_guid: [0xBB; 16],
            log_guid: [0xCC; 16],
            log_version: LOG_VERSION_V0,
            version: 1,
            log_length: 1 << 20,
            log_offset: 4 << 20,
        };
        let round_tripped = Header::parse(&encode_header(&h)).unwrap();
        assert_eq!(round_tripped.log_version, LOG_VERSION_V0);
        assert_eq!(round_tripped.version, 1);

        // A value this crate refuses to open still has to survive an
        // encode unchanged: silently rewriting it to 0 would turn a file
        // we could not read into one we would read wrongly.
        h.log_version = 7;
        assert_eq!(Header::parse(&encode_header(&h)).unwrap().log_version, 7);
    }

    /// The sequence number lands on bytes 8..16, and nowhere else.
    ///
    /// Not any UUID algorithm — VHDX asks only that the value *change*
    /// when the file is opened for writing, so a reader with a cached
    /// copy knows it is stale. These pin which bytes move and which do
    /// not, because "the top eight stay put" is what keeps the value
    /// recognisable as descended from the original.
    #[test]
    fn stirring_touches_only_the_bottom_eight_bytes() {
        let mut g = [0xAAu8; 16];
        stir_sequence_into_guid(&mut g, 0x0102_0304_0506_0708);
        assert_eq!(&g[..8], &[0xAA; 8], "the top eight are untouched");
        assert_eq!(
            &g[8..],
            &[0xA2, 0xAD, 0xAC, 0xAF, 0xAE, 0xA9, 0xA8, 0xAB],
            "little-endian sequence, XORed over the bottom eight"
        );
    }

    /// A distinct sequence always gives a distinct GUID.
    ///
    /// This is why XOR: it is reversible, so two consecutive writes
    /// cannot land on the same value from the same input — which is the
    /// entire requirement the format places on these fields.
    #[test]
    fn consecutive_sequences_cannot_collide() {
        let base = [0x11u8; 16];
        let mut seen = std::collections::HashSet::new();
        for seq in 0..64u64 {
            let mut g = base;
            stir_sequence_into_guid(&mut g, seq);
            assert!(seen.insert(g), "sequence {seq} repeated an earlier GUID");
        }
    }

    /// All-zero is the spec's "no write in progress" sentinel, so a
    /// derived GUID must never land on it — a zero `log_guid` tells the
    /// next opener there is no log to replay.
    #[test]
    fn the_result_is_never_the_all_zero_sentinel() {
        let seq = 0x0102_0304_0506_0708u64;
        // The one input that would XOR to zero.
        let mut g = [0u8; 16];
        g[8..].copy_from_slice(&seq.to_le_bytes());
        stir_sequence_into_guid(&mut g, seq);
        assert!(g.iter().any(|b| *b != 0), "must not be the zero sentinel");
    }

    /// `write_zeros` writes the whole range, in bounded pieces.
    #[test]
    fn write_zeros_covers_the_range_it_is_given() {
        // On disk, like every test's volume: two chunks and a little, so the
        // range crosses a chunk boundary.
        let volume = crate::test_volume::filled((ZERO_CHUNK * 2 + 64) as u64, 0xAA);
        let dev: Arc<dyn BlockDevice> = volume.device();
        // Dirty the range first so zeroing is observable.
        dev.write_at(0, &[0xFFu8; 128]).unwrap();
        write_zeros(&dev, 0, (ZERO_CHUNK + 32) as u64).expect("zero");
        let mut buf = vec![0xAAu8; 128];
        dev.read_at(0, &mut buf).unwrap();
        assert!(buf.iter().all(|b| *b == 0), "the head was zeroed");
        let mut tail = vec![0xAAu8; 8];
        dev.read_at((ZERO_CHUNK + 24) as u64, &mut tail).unwrap();
        assert!(
            tail.iter().all(|b| *b == 0),
            "past one chunk was zeroed too"
        );
    }
}
