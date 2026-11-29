mod common;

use std::sync::Arc;

use common::{
    encode_header, encode_metadata, encode_metadata_with_flags, encode_region_table, ONE_MIB,
};
use fs_core::layers::conformance::salvage::{run, Damaged, Driver, Evidence};
use fs_core::layers::{DamageKind, Extent, SalvageError};
use fs_core::{BlockDevice, BlockRead};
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

fn put(image: &mut [u8], offset: u64, bytes: &[u8]) {
    let start = offset as usize;
    image[start..start + bytes.len()].copy_from_slice(bytes);
}

fn set_bat(image: &mut [u8], index: u64, raw: u64) {
    put(image, BAT + index * 8, &raw.to_le_bytes());
}

fn healthy() -> Vec<u8> {
    let mut image = vec![0; FILE_SIZE as usize];
    put(&mut image, 0, b"vhdxfile");
    for (offset, seq) in [(HEADER1_OFFSET, 2), (HEADER2_OFFSET, 1)] {
        put(
            &mut image,
            offset,
            &encode_header(seq, [0; 16], BLOCK as u32, LOG),
        );
    }
    for offset in [REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET] {
        put(
            &mut image,
            offset,
            &encode_region_table(BAT, BLOCK as u32, META),
        );
    }
    put(&mut image, META, &encode_metadata(BLOCK as u32, GUEST, 512));
    set_bat(&mut image, 0, DATA0 | 6);
    set_bat(&mut image, 2, DATA2 | 6);
    image[DATA0 as usize..DATA2 as usize].fill(0x30);
    image[DATA2 as usize..].fill(0x31);
    image
}

struct Memory {
    bytes: Vec<u8>,
    unreadable: Option<Extent>,
}

impl Memory {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            unreadable: None,
        }
    }
}

impl BlockRead for Memory {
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
        output.copy_from_slice(&self.bytes[offset as usize..end as usize]);
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        self.bytes.len() as u64
    }
}

impl BlockDevice for Memory {}

struct Vhdx;

impl Driver for Vhdx {
    type Adapter = VhdxSalvage;
    type StrictError = String;

    fn salvage(&self, _source: &dyn BlockRead) -> VhdxSalvage {
        VhdxSalvage
    }

    fn strict(&self, source: &dyn BlockRead) -> Result<(), String> {
        let mut bytes = vec![0; source.size_bytes() as usize];
        source.read_at(0, &mut bytes).map_err(|e| e.to_string())?;
        let reader =
            VhdxReader::open_on_device(Arc::new(Memory::new(bytes))).map_err(|e| e.to_string())?;
        let mut disk = vec![0; reader.virtual_size() as usize];
        reader.read_at(0, &mut disk).map_err(|e| e.to_string())
    }

    fn healthy(&self) -> Vec<u8> {
        healthy()
    }

    fn damaged(&self) -> Vec<Damaged> {
        let mut no_header = healthy();
        for offset in [HEADER1_OFFSET, HEADER2_OFFSET] {
            no_header[offset as usize + 4] ^= 1;
        }
        let mut no_table = healthy();
        for offset in [REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET] {
            no_table[offset as usize] ^= 1;
        }
        let mut bad_entry = healthy();
        set_bat(&mut bad_entry, 1, 0x4);
        let mut short = healthy();
        short.truncate((DATA2 + BLOCK / 2) as usize);
        vec![
            Damaged::new(
                "both header CRCs fail",
                no_header,
                Evidence::Damage(DamageKind::Checksum),
            ),
            Damaged::new(
                "both region tables lost",
                no_table,
                Evidence::Damage(DamageKind::Signature),
            ),
            Damaged::new("reserved BAT state", bad_entry, Evidence::BrokenWalk),
            Damaged::new("truncated payload", short, Evidence::BrokenWalk),
            Damaged::new(
                "one unreadable BAT entry",
                healthy(),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(BAT + 8, 8)),
        ]
    }
}

#[test]
fn the_salvage_adapter_conforms() {
    run(&Vhdx).assert_conforms();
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
        let mut source = Memory::new(healthy());
        source.unreadable = Some(Extent::new(header, 1));
        source.bytes[table as usize + 4] ^= 1;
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
    let mut source = Memory::new(healthy());
    source.unreadable = Some(Extent::new(BAT + 8, 8));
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
    let mut bytes = healthy();
    for offset in [REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET] {
        put(&mut bytes, offset, &encode_region_table(BAT, 3 * 8, META));
    }
    bytes.truncate((DATA2 + 512) as usize);
    let source = Memory::new(bytes);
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
    let mut bytes = healthy();
    set_bat(&mut bytes, 1, DATA0 | 6);
    set_bat(&mut bytes, 3, META | 6);
    let source = Memory::new(bytes);
    let disk = VhdxSalvage.virtual_disk(&source).unwrap();
    assert_eq!(
        disk.unknown(),
        &[Extent::new(0, 2 * BLOCK), Extent::new(3 * BLOCK, BLOCK)]
    );
    assert_block(&disk, 2, 0x31);
}

#[test]
fn a_differencing_child_keeps_full_blocks_explicit_zeros_and_bitmap_sectors() {
    let mut bytes = healthy();
    bytes.resize((FILE_SIZE + BLOCK) as usize, 0);
    put(
        &mut bytes,
        META,
        &encode_metadata_with_flags(BLOCK as u32, GUEST, 512, 2),
    );
    set_bat(&mut bytes, 0, DATA0 | 7);
    set_bat(&mut bytes, 3, 2);
    set_bat(&mut bytes, 4096, FILE_SIZE | 6); // end of the first 512-byte-sector chunk
    bytes[FILE_SIZE as usize] = 0b0000_0101;
    let source = Memory::new(bytes);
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
    let mut bytes = healthy();
    let chunk_size = 4096 * BLOCK;
    put(
        &mut bytes,
        META,
        &encode_metadata(BLOCK as u32, chunk_size + BLOCK, 512),
    );
    set_bat(&mut bytes, 2, 0);
    set_bat(&mut bytes, 4096, 4); // reserved bitmap slot, not a payload state
    set_bat(&mut bytes, 4097, DATA2 | 6);
    let source = Memory::new(bytes);
    let disk = VhdxSalvage.virtual_disk(&source).unwrap();
    assert!(disk.unknown().is_empty());
    assert_block(&disk, 4095, 0);
    assert_block(&disk, 4096, 0x31);
}

fn dirty(writes: &[PendingWrite], last: u64) -> Vec<u8> {
    let mut bytes = healthy();
    let guid = [0x53; 16];
    put(
        &mut bytes,
        HEADER2_OFFSET,
        &encode_header(3, guid, BLOCK as u32, LOG),
    );
    put(
        &mut bytes,
        LOG,
        &encode_entry(10, 0, &guid, FILE_SIZE, last, writes),
    );
    bytes
}

#[test]
fn valid_log_replaces_bat_and_payload_in_memory_and_growth_stays_unknown() {
    let mut bat = vec![0; LOG_SECTOR_SIZE];
    bat[..8].copy_from_slice(&(DATA0 | 6).to_le_bytes());
    bat[8..16].copy_from_slice(&(FILE_SIZE | 6).to_le_bytes());
    bat[16..24].copy_from_slice(&(DATA2 | 6).to_le_bytes());
    let source = Memory::new(dirty(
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
    ));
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
    assert_eq!(&source.bytes[BAT as usize + 8..BAT as usize + 16], &[0; 8]);
    assert_eq!(source.size_bytes(), FILE_SIZE);
}

#[test]
fn a_corrupt_log_or_a_descriptor_targeting_the_header_leaves_the_map_unknown() {
    let writes = [PendingWrite {
        file_offset: DATA0,
        sector: vec![0xf4; LOG_SECTOR_SIZE],
    }];
    let mut torn = dirty(&writes, FILE_SIZE);
    torn[LOG as usize + 4] ^= 1;
    let forbidden = dirty(
        &[PendingWrite {
            file_offset: HEADER1_OFFSET,
            sector: vec![0; LOG_SECTOR_SIZE],
        }],
        FILE_SIZE,
    );
    for bytes in [torn, forbidden] {
        let source = Memory::new(bytes);
        let disk = VhdxSalvage.virtual_disk(&source).unwrap();
        assert_eq!(disk.unknown(), &[Extent::new(0, GUEST)]);
        assert!(disk.read_at(0, &mut [0]).is_err());
    }
}

#[test]
fn destroying_both_region_tables_leaves_no_geometry() {
    let mut bytes = healthy();
    bytes[REGION_TABLE1_OFFSET as usize] ^= 1;
    bytes[REGION_TABLE2_OFFSET as usize] ^= 1;
    let source = Memory::new(bytes);
    assert!(matches!(
        VhdxSalvage.virtual_disk(&source),
        Err(SalvageError::NoGeometry)
    ));
}
