use crate::common;

use std::sync::Arc;

use common::on_disk::{ReadOnly, CHUNK};
use common::{
    encode_header, encode_metadata, encode_metadata_with_flags, encode_region_table, ONE_MIB,
};
use fs_core::layers::conformance::salvage::{
    run_sources, DamagedSource, Evidence, Overlay, SourceDriver,
};
use fs_core::layers::{DamageKind, Extent, SalvageError};
use fs_core::test_support::FileVolume;
use fs_core::BlockRead;
use img_vhdx::header::{HEADER1_OFFSET, HEADER2_OFFSET};
use img_vhdx::log::{encode_entry, PendingWrite, LOG_SECTOR_SIZE};
use img_vhdx::region_table::{REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET};
use img_vhdx::salvage::VhdxSalvage;
use img_vhdx::VhdxReader;

const BLOCK: u64 = ONE_MIB;
const GUEST: u64 = 4 * BLOCK;
const LOG: u64 = BLOCK;
const META: u64 = 2 * BLOCK;
const BAT: u64 = 3 * BLOCK;
const DATA0: u64 = 4 * BLOCK;
const DATA2: u64 = 5 * BLOCK;
const FILE_SIZE: u64 = 6 * BLOCK;

fn set_bat(image: &FileVolume, index: u64, raw: u64) {
    image.write(BAT + index * 8, &raw.to_le_bytes());
}

/// Flip the lowest bit of the byte at `offset`, in place.
fn flip(image: &FileVolume, offset: u64) {
    let byte = image.read(offset, 1)[0] ^ 1;
    image.write(offset, &[byte]);
}

/// The healthy image, on disk, in a new volume of `len` bytes: `FILE_SIZE`,
/// or more for a test that adds to the image. Past `FILE_SIZE` it reads as
/// zeros.
fn healthy(len: u64) -> FileVolume {
    let image = FileVolume::new("vhdx-salvage", len);
    image.write(0, b"vhdxfile");
    for (offset, seq) in [(HEADER1_OFFSET, 2), (HEADER2_OFFSET, 1)] {
        image.write(offset, &encode_header(seq, [0; 16], BLOCK as u32, LOG));
    }
    for offset in [REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET] {
        image.write(offset, &encode_region_table(BAT, BLOCK as u32, META));
    }
    image.write(META, &encode_metadata(BLOCK as u32, GUEST, 512));
    set_bat(&image, 0, DATA0 | 6);
    set_bat(&image, 2, DATA2 | 6);
    image.write(DATA0, &vec![0x30; (DATA2 - DATA0) as usize]);
    image.write(DATA2, &vec![0x31; (FILE_SIZE - DATA2) as usize]);
    image
}

/// An image on disk as a test reads it: cut short of its end, or with bytes
/// whose reads fail, as on failing media. Nothing is copied.
struct View {
    base: Arc<dyn BlockRead>,
    len: u64,
    unreadable: Option<Extent>,
}

impl View {
    fn of(base: Arc<dyn BlockRead>) -> Self {
        let len = base.size_bytes();
        Self {
            base,
            len,
            unreadable: None,
        }
    }

    fn over(image: &FileVolume) -> Self {
        Self::of(image.read_only())
    }

    /// The first `len` bytes only: the image truncated.
    fn cut(mut self, len: u64) -> Self {
        self.len = len;
        self
    }

    fn unreadable(mut self, area: Extent) -> Self {
        self.unreadable = Some(area);
        self
    }
}

impl BlockRead for View {
    fn read_at(&self, offset: u64, output: &mut [u8]) -> fs_core::Result<()> {
        let len = output.len() as u64;
        let Some(end) = offset
            .checked_add(len)
            .filter(|&end| end <= self.size_bytes())
        else {
            return Err(fs_core::Error::OutOfBounds {
                offset,
                len,
                size: self.size_bytes(),
            });
        };
        if self
            .unreadable
            .is_some_and(|area| offset < area.offset + area.length && area.offset < end)
        {
            return Err(fs_core::Error::Custom("unreadable test bytes".into()));
        }
        self.base.read_at(offset, output)
    }

    fn size_bytes(&self) -> u64 {
        self.len
    }
}

struct Vhdx {
    healthy: FileVolume,
}

impl SourceDriver for Vhdx {
    type Adapter = VhdxSalvage;
    type StrictError = String;

    fn salvage(&self, _source: &dyn BlockRead) -> VhdxSalvage {
        VhdxSalvage
    }

    fn strict(&self, source: Arc<dyn BlockRead>) -> Result<(), String> {
        let reader =
            VhdxReader::open_on_device(Arc::new(ReadOnly(source))).map_err(|e| e.to_string())?;
        // The whole virtual disk, a mebibyte at a time.
        let size = reader.virtual_size();
        let mut disk = vec![0; CHUNK];
        let mut at = 0u64;
        while at < size {
            let n = CHUNK.min((size - at) as usize);
            reader
                .read_at(at, &mut disk[..n])
                .map_err(|e| e.to_string())?;
            at += n as u64;
        }
        Ok(())
    }

    fn healthy(&self) -> Arc<dyn BlockRead> {
        self.healthy.read_only()
    }

    fn damaged(&self, healthy: &Arc<dyn BlockRead>) -> Vec<DamagedSource> {
        // The byte at `offset` of the healthy image, its lowest bit flipped.
        let flipped = |offset: u64| {
            let mut byte = [0u8];
            healthy.read_at(offset, &mut byte).unwrap();
            [byte[0] ^ 1]
        };
        let over = || Overlay::new(Arc::clone(healthy));
        let no_header = over()
            .patch(HEADER1_OFFSET + 4, flipped(HEADER1_OFFSET + 4))
            .patch(HEADER2_OFFSET + 4, flipped(HEADER2_OFFSET + 4));
        let no_table = over()
            .patch(REGION_TABLE1_OFFSET, flipped(REGION_TABLE1_OFFSET))
            .patch(REGION_TABLE2_OFFSET, flipped(REGION_TABLE2_OFFSET));
        let bad_entry = over().patch(BAT + 8, 0x4u64.to_le_bytes());
        let short = View::of(Arc::clone(healthy)).cut(DATA2 + BLOCK / 2);
        vec![
            DamagedSource::new(
                "both header CRCs fail",
                Arc::new(no_header),
                Evidence::Damage(DamageKind::Checksum),
            ),
            DamagedSource::new(
                "both region tables lost",
                Arc::new(no_table),
                Evidence::Damage(DamageKind::Signature),
            ),
            DamagedSource::new(
                "reserved BAT state",
                Arc::new(bad_entry),
                Evidence::BrokenWalk,
            ),
            DamagedSource::new("truncated payload", Arc::new(short), Evidence::BrokenWalk),
            DamagedSource::new(
                "one unreadable BAT entry",
                Arc::clone(healthy),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(BAT + 8, 8)),
        ]
    }
}

#[test]
fn the_salvage_adapter_conforms() {
    run_sources(&Vhdx {
        healthy: healthy(FILE_SIZE),
    })
    .assert_conforms();
}

fn assert_block(disk: &dyn BlockRead, block: u64, value: u8) {
    let mut output = vec![0xff; BLOCK as usize];
    disk.read_at(block * BLOCK, &mut output).unwrap();
    assert!(output.iter().all(|&byte| byte == value), "block {block}");
}

#[test]
fn either_header_and_either_region_table_survive_independent_io_failures() {
    for (header, table) in [
        (HEADER1_OFFSET, REGION_TABLE2_OFFSET),
        (HEADER2_OFFSET, REGION_TABLE1_OFFSET),
    ] {
        let image = healthy(FILE_SIZE);
        flip(&image, table + 4);
        let source = View::over(&image).unreadable(Extent::new(header, 1));
        let disk = VhdxSalvage.virtual_disk(&source).unwrap();
        assert_eq!(disk.size_bytes(), GUEST);
        assert!(disk.unknown().is_empty());
        assert_block(&disk, 0, 0x30);
        assert_block(&disk, 1, 0);
        assert_block(&disk, 2, 0x31);
    }
}

#[test]
fn a_missing_bat_word_does_not_hide_its_neighbors_or_read_as_zeros() {
    let image = healthy(FILE_SIZE);
    let source = View::over(&image).unreadable(Extent::new(BAT + 8, 8));
    let disk = VhdxSalvage.virtual_disk(&source).unwrap();
    assert_eq!(disk.unknown(), &[Extent::new(BLOCK, BLOCK)]);
    assert_block(&disk, 0, 0x30);
    assert_block(&disk, 2, 0x31);
    let mut bytes = [0xa5; 2];
    assert!(disk.read_at(BLOCK - 1, &mut bytes).is_err());
    assert_eq!(bytes, [0xa5; 2]);
}

#[test]
fn short_payload_and_short_bat_leave_separate_unknown_ranges() {
    let image = healthy(FILE_SIZE);
    for offset in [REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET] {
        image.write(offset, &encode_region_table(BAT, 3 * 8, META));
    }
    let source = View::over(&image).cut(DATA2 + 512);
    let disk = VhdxSalvage.virtual_disk(&source).unwrap();
    assert_eq!(
        disk.unknown(),
        &[Extent::new(2 * BLOCK + 512, 2 * BLOCK - 512)]
    );
    assert_block(&disk, 0, 0x30);
    assert_block(&disk, 1, 0);
    let mut output = [0; 512];
    disk.read_at(2 * BLOCK, &mut output).unwrap();
    assert_eq!(output, [0x31; 512]);
}

#[test]
fn ambiguous_or_reserved_host_allocations_are_unknown() {
    let image = healthy(FILE_SIZE);
    set_bat(&image, 1, DATA0 | 6);
    set_bat(&image, 3, META | 6);
    let source = View::over(&image);
    let disk = VhdxSalvage.virtual_disk(&source).unwrap();
    assert_eq!(
        disk.unknown(),
        &[Extent::new(0, 2 * BLOCK), Extent::new(3 * BLOCK, BLOCK)]
    );
    assert_block(&disk, 2, 0x31);
}

#[test]
fn a_differencing_child_keeps_full_blocks_explicit_zeros_and_bitmap_sectors() {
    let image = healthy(FILE_SIZE + BLOCK);
    image.write(
        META,
        &encode_metadata_with_flags(BLOCK as u32, GUEST, 512, 2),
    );
    set_bat(&image, 0, DATA0 | 7);
    set_bat(&image, 3, 2);
    set_bat(&image, 4096, FILE_SIZE | 6); // end of the first 512-byte-sector chunk
    image.write(FILE_SIZE, &[0b0000_0101]);
    let source = View::over(&image);
    let disk = VhdxSalvage.virtual_disk(&source).unwrap();
    assert_eq!(
        disk.unknown(),
        &[Extent::new(512, 512), Extent::new(1536, 2 * BLOCK - 1536)]
    );
    let mut output = [0; 512];
    for start in [0, 1024] {
        disk.read_at(start, &mut output).unwrap();
        assert_eq!(output, [0x30; 512]);
    }
    assert_block(&disk, 2, 0x31);
    assert_block(&disk, 3, 0);
}

#[test]
fn the_payload_after_a_chunk_skips_its_bitmap_slot() {
    let image = healthy(FILE_SIZE);
    let chunk_size = 4096 * BLOCK;
    image.write(
        META,
        &encode_metadata(BLOCK as u32, chunk_size + BLOCK, 512),
    );
    set_bat(&image, 2, 0);
    set_bat(&image, 4096, 4); // reserved bitmap slot, not a payload state
    set_bat(&image, 4097, DATA2 | 6);
    let source = View::over(&image);
    let disk = VhdxSalvage.virtual_disk(&source).unwrap();
    assert!(disk.unknown().is_empty());
    assert_block(&disk, 4095, 0);
    assert_block(&disk, 4096, 0x31);
}

fn dirty(writes: &[PendingWrite], last: u64) -> FileVolume {
    let image = healthy(FILE_SIZE);
    let guid = [0x53; 16];
    image.write(HEADER2_OFFSET, &encode_header(3, guid, BLOCK as u32, LOG));
    image.write(LOG, &encode_entry(10, 0, &guid, FILE_SIZE, last, writes));
    image
}

#[test]
fn valid_log_replaces_bat_and_payload_in_memory_and_growth_stays_unknown() {
    let mut bat = vec![0; LOG_SECTOR_SIZE];
    bat[..8].copy_from_slice(&(DATA0 | 6).to_le_bytes());
    bat[8..16].copy_from_slice(&(FILE_SIZE | 6).to_le_bytes());
    bat[16..24].copy_from_slice(&(DATA2 | 6).to_le_bytes());
    let image = dirty(
        &[
            PendingWrite {
                file_offset: BAT,
                sector: bat,
            },
            PendingWrite {
                file_offset: FILE_SIZE + 4096,
                sector: vec![0xe7; LOG_SECTOR_SIZE],
            },
        ],
        FILE_SIZE + BLOCK,
    );
    let source = View::over(&image);
    let disk = VhdxSalvage.virtual_disk(&source).unwrap();
    assert_eq!(
        disk.unknown(),
        &[
            Extent::new(BLOCK, 4096),
            Extent::new(BLOCK + 8192, BLOCK - 8192)
        ]
    );
    assert_block(&disk, 0, 0x30);
    assert_block(&disk, 2, 0x31);
    let mut output = [0; 4096];
    disk.read_at(BLOCK + 4096, &mut output).unwrap();
    assert_eq!(output, [0xe7; 4096]);
    assert_eq!(image.read(BAT + 8, 8), [0u8; 8]);
    assert_eq!(source.size_bytes(), FILE_SIZE);
}

#[test]
fn a_corrupt_log_or_a_descriptor_targeting_the_header_leaves_the_map_unknown() {
    let writes = [PendingWrite {
        file_offset: DATA0,
        sector: vec![0xf4; LOG_SECTOR_SIZE],
    }];
    let torn = dirty(&writes, FILE_SIZE);
    flip(&torn, LOG + 4);
    let forbidden = dirty(
        &[PendingWrite {
            file_offset: HEADER1_OFFSET,
            sector: vec![0; LOG_SECTOR_SIZE],
        }],
        FILE_SIZE,
    );
    for image in [torn, forbidden] {
        let source = View::over(&image);
        let disk = VhdxSalvage.virtual_disk(&source).unwrap();
        assert_eq!(disk.unknown(), &[Extent::new(0, GUEST)]);
        assert!(disk.read_at(0, &mut [0]).is_err());
    }
}

#[test]
fn destroying_both_region_tables_leaves_no_geometry() {
    let image = healthy(FILE_SIZE);
    flip(&image, REGION_TABLE1_OFFSET);
    flip(&image, REGION_TABLE2_OFFSET);
    let source = View::over(&image);
    assert!(matches!(
        VhdxSalvage.virtual_disk(&source),
        Err(SalvageError::NoGeometry)
    ));
}
