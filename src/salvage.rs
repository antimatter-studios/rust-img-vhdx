//! Read-only VHDX map recovery, independent of the strict reader.
//!
//! The recovered block device can be passed directly to a filesystem
//! parser. Candidate locations and raw extent reads refer to the source
//! image. The virtual disk also sees validated log writes in memory.

mod replay;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use fs_core::layers::{
    Candidate, CandidateKind, CandidateState, Capabilities, Damage, DamageKind, DamageReport,
    Extent, ExtentWalk, Feature, Integrity, Parent, ParentClaim, SalvageAdapter, SalvageError,
    ScanReport, Severity, Sink, Tree, TreeNode, WalkEnd, WalkExtent,
};
use fs_core::BlockRead;
use serde::{Deserialize, Serialize};

use crate::bat::{chunk_ratio, data_bat_index, BatEntry, PayloadState};
use crate::endian::read_u64_le;
use crate::header::{Header, HEADER1_OFFSET, HEADER2_OFFSET, HEADER_SIZE};
use crate::metadata::{
    item_ids, read_sector_size, read_virtual_disk_size, FileParameters, MetadataTable,
    METADATA_ENTRY_SIZE, METADATA_FLAG_IS_REQUIRED, METADATA_HEADER_SIZE, RECOGNISED_ITEMS,
};
use crate::region_table::{
    guids, RegionEntry, RegionTable, REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET, REGION_TABLE_SIZE,
};
use crate::Error;

use self::replay::Replay;

const MIB: u64 = 1 << 20;
const MAX_VIRTUAL_SIZE: u64 = 64 << 40;
const ENTRY: u64 = 8;
const REGION_COPIES: [u64; 2] = [REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET];
const PARENT_LOCATOR: [u8; 16] = [
    0x2d, 0x5f, 0xd3, 0xa8, 0x0b, 0xb3, 0x4d, 0x45, 0xab, 0xf7, 0xd3, 0xd8, 0x48, 0x34, 0xab, 0x0c,
];

/// The structure identified by a candidate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "structure")]
pub enum VhdxDetail {
    Header,
    RegionTable,
    Metadata,
    BlockEntry { index: u64 },
}

/// Stateless adapter. Each operation reads the supplied source.
#[derive(Clone, Copy, Debug, Default)]
pub struct VhdxSalvage;

impl VhdxSalvage {
    /// Reconstructs the guest disk from surviving metadata and the BAT.
    ///
    /// A usable geometry is required. Missing mappings, sectors inherited
    /// from an unavailable parent, and ambiguous mappings are unknown.
    /// If the active log cannot be validated, the entire guest is unknown.
    /// Use this view for guest reads that must distinguish holes from
    /// unknown bytes in an incomplete candidate walk.
    pub fn virtual_disk<'a>(
        &self,
        source: &'a dyn BlockRead,
    ) -> Result<VirtualDisk<'a>, SalvageError> {
        Probe::read(source).disk.ok_or(SalvageError::NoGeometry)
    }
}

#[derive(Clone, Copy)]
struct Geometry {
    size: u64,
    block: u64,
    sector: u64,
    ratio: u64,
    parent: bool,
}

struct Probe<'a> {
    disk: Option<VirtualDisk<'a>>,
    candidates: Vec<Candidate<VhdxDetail>>,
    parents: BTreeMap<u64, Vec<u64>>,
    walks: BTreeMap<u64, ExtentWalk>,
    damage: Vec<Damage>,
    unreadable: Vec<Extent>,
}

impl<'a> Probe<'a> {
    fn read(source: &'a dyn BlockRead) -> Self {
        let mut probe = Self {
            disk: None,
            candidates: Vec::new(),
            parents: BTreeMap::new(),
            walks: BTreeMap::new(),
            damage: Vec::new(),
            unreadable: Vec::new(),
        };
        probe.inspect(source);
        probe
            .candidates
            .sort_unstable_by_key(|item| item.location.offset);
        probe.unreadable.sort_unstable_by_key(|item| item.offset);
        probe
    }

    fn finding(&mut self, location: Extent, structure: &str, kind: DamageKind, detail: &str) {
        if kind == DamageKind::Unreadable {
            self.unreadable.push(location);
        }
        self.damage.push(Damage {
            kind,
            location,
            structure: structure.into(),
            detail: detail.into(),
            severity: Severity::Warning,
        });
    }

    fn candidate(
        &mut self,
        location: Extent,
        name: &str,
        detail: VhdxDetail,
        integrity: Integrity,
        size: u64,
    ) {
        self.candidates.push(Candidate {
            location,
            name: Some(name.into()),
            detail,
            integrity,
            size: Some(size),
            kind: CandidateKind::Structure,
            state: CandidateState::Live,
        });
    }

    fn copy<T>(
        &mut self,
        source: &dyn BlockRead,
        location: Extent,
        name: &str,
        parse: impl FnOnce(&[u8]) -> crate::Result<T>,
    ) -> Option<T> {
        let mut bytes = vec![0; location.length as usize];
        if source.read_at(location.offset, &mut bytes).is_err() {
            let length = location
                .length
                .min(source.size_bytes().saturating_sub(location.offset));
            let kind = if length == location.length {
                DamageKind::Unreadable
            } else {
                DamageKind::Missing
            };
            self.finding(
                Extent::new(location.offset, length),
                name,
                kind,
                "copy could not be read",
            );
            return None;
        }
        match parse(&bytes) {
            Ok(value) => Some(value),
            Err(error) => {
                let kind = match error {
                    Error::BadChecksum { .. } => DamageKind::Checksum,
                    Error::NotVhdx => DamageKind::Signature,
                    Error::Corrupt(message) if message.contains("signature") => {
                        DamageKind::Signature
                    }
                    _ => DamageKind::Malformed,
                };
                self.finding(location, name, kind, &error.to_string());
                None
            }
        }
    }

    fn inspect(&mut self, source: &'a dyn BlockRead) {
        let id = Extent::new(0, 8);
        self.copy(source, id, "file identifier", |bytes| {
            if bytes == b"vhdxfile" {
                Ok(())
            } else {
                Err(Error::NotVhdx)
            }
        });

        let mut active: Option<(Header, u64)> = None;
        for offset in [HEADER1_OFFSET, HEADER2_OFFSET] {
            let area = Extent::new(offset, HEADER_SIZE as u64);
            if let Some(header) = self.copy(source, area, "header", Header::parse) {
                self.candidate(
                    area,
                    "header",
                    VhdxDetail::Header,
                    Integrity::Verified,
                    area.length,
                );
                if active
                    .as_ref()
                    .is_none_or(|(old, _)| header.sequence_number > old.sequence_number)
                {
                    active = Some((header, offset));
                } else if active.as_ref().is_some_and(|(old, _)| {
                    old.sequence_number == header.sequence_number
                        && (old.log_guid != header.log_guid
                            || old.log_offset != header.log_offset
                            || old.log_length != header.log_length
                            || old.log_version != header.log_version)
                }) {
                    self.finding(
                        area,
                        "header",
                        DamageKind::Mismatch,
                        "equal sequences disagree on the log",
                    );
                    active = None;
                }
            }
        }

        let mut trusted = active.is_some();
        let mut log_region = None;
        let mut view = Replay::new(source);
        if let Some((header, offset)) = &active {
            if header.log_length != 0 {
                log_region = Some(Extent::new(header.log_offset, u64::from(header.log_length)));
            }
            let overlaps_raw_region = header.log_guid != [0; 16]
                && log_region.is_some_and(|log| {
                    REGION_COPIES.iter().any(|&offset| {
                        let mut bytes = vec![0; REGION_TABLE_SIZE];
                        source.read_at(offset, &mut bytes).is_ok()
                            && RegionTable::parse(&bytes)
                                .is_ok_and(|table| region_overlaps_log(&table, log))
                    })
                });
            let replay = if overlaps_raw_region {
                Err("log overlaps a region named by the image".into())
            } else {
                view.replay(header)
            };
            match replay {
                Ok(true) => self.finding(
                    log_region.expect("a replay has a log region"),
                    "log",
                    DamageKind::Recorded,
                    "pending writes replayed in memory",
                ),
                Ok(false) => {}
                Err(detail) => {
                    self.finding(
                        Extent::new(*offset, HEADER_SIZE as u64),
                        "log",
                        DamageKind::Broken,
                        &detail,
                    );
                    trusted = false;
                }
            }
        }

        let mut tables = Vec::new();
        for offset in REGION_COPIES {
            let area = Extent::new(offset, REGION_TABLE_SIZE as u64);
            if let Some(table) = self.copy(&view, area, "region table", RegionTable::parse) {
                if view.unchanged(area) {
                    self.candidate(
                        area,
                        "region table",
                        VhdxDetail::RegionTable,
                        Integrity::Verified,
                        area.length,
                    );
                    if let Some((_, parent)) = &active {
                        self.parents.insert(offset, vec![*parent]);
                    }
                }
                if table.unknown_required().is_some() {
                    self.finding(
                        area,
                        "region table",
                        DamageKind::Malformed,
                        "unrecognized required region",
                    );
                    trusted = false;
                }
                if log_region.is_some_and(|log| region_overlaps_log(&table, log)) {
                    self.finding(
                        area,
                        "region table",
                        DamageKind::Mismatch,
                        "log overlaps a declared region",
                    );
                    trusted = false;
                }
                if !valid_regions(&table) {
                    self.finding(
                        area,
                        "region table",
                        DamageKind::Malformed,
                        "regions overlap or have invalid offsets",
                    );
                    continue;
                }
                tables.push((offset, table));
            }
        }
        let Some((table_offset, table)) = tables.first() else {
            return;
        };
        if let Some((offset, other)) = tables.get(1) {
            if [guids::METADATA, guids::BAT].iter().any(|id| {
                match (table.find(id), other.find(id)) {
                    (Some(a), Some(b)) => (a.file_offset, a.length) != (b.file_offset, b.length),
                    _ => false,
                }
            }) {
                self.finding(
                    Extent::new(*offset, REGION_TABLE_SIZE as u64),
                    "region table",
                    DamageKind::Mismatch,
                    "copies disagree on map regions",
                );
                return;
            }
        }

        let Some(metadata) = tables
            .iter()
            .find_map(|(_, table)| table.find(&guids::METADATA))
        else {
            self.finding(
                Extent::new(*table_offset, REGION_TABLE_SIZE as u64),
                "region table",
                DamageKind::Missing,
                "metadata region missing",
            );
            return;
        };
        let Some((geometry, metadata_size)) = self.geometry(&view, metadata) else {
            return;
        };
        let metadata_table = Extent::new(metadata.file_offset, metadata_size);
        if view.unchanged(metadata_table) {
            self.candidate(
                metadata_table,
                "metadata table",
                VhdxDetail::Metadata,
                Integrity::Unchecked,
                metadata_size,
            );
        }
        self.parents.insert(
            metadata.file_offset,
            tables
                .iter()
                .filter_map(|(offset, table)| table.find(&guids::METADATA).map(|_| *offset))
                .collect(),
        );

        let bat = tables.iter().find_map(|(_, table)| table.find(&guids::BAT));
        if bat.is_some_and(|bat| overlaps(region_extent(bat), region_extent(metadata))) {
            self.finding(
                metadata_table,
                "region table",
                DamageKind::Mismatch,
                "BAT and metadata overlap across copies",
            );
            trusted = false;
        }
        let mut map = GuestMap::default();
        if let (true, Some(bat)) = (trusted, bat) {
            let mut reserved = vec![Extent::new(0, MIB)];
            reserved.extend(log_region);
            reserved.extend(
                tables
                    .iter()
                    .flat_map(|(_, table)| table.entries.iter().map(region_extent)),
            );
            let parent = tables
                .iter()
                .filter_map(|(offset, table)| table.find(&guids::BAT).map(|_| *offset))
                .collect::<Vec<_>>();
            self.map_blocks(&view, geometry, bat, &reserved, &parent, &mut map);
        } else {
            if bat.is_none() {
                self.finding(
                    Extent::new(*table_offset, REGION_TABLE_SIZE as u64),
                    "region table",
                    DamageKind::Missing,
                    "BAT region missing",
                );
            }
            map.unknown(0, geometry.size);
        }
        self.disk = Some(VirtualDisk {
            view,
            size: geometry.size,
            map,
        });
    }

    fn geometry(&mut self, view: &Replay<'_>, region: &RegionEntry) -> Option<(Geometry, u64)> {
        let area = region_extent(region);
        let result = read_geometry(view, area);
        match result {
            Ok(geometry) => Some(geometry),
            Err((kind, location, detail)) => {
                self.finding(location, "metadata", kind, detail);
                None
            }
        }
    }
}

fn region_extent(entry: &RegionEntry) -> Extent {
    Extent::new(entry.file_offset, u64::from(entry.length))
}

fn overlaps(a: Extent, b: Extent) -> bool {
    a.offset < b.offset.saturating_add(b.length) && b.offset < a.offset.saturating_add(a.length)
}

fn region_overlaps_log(table: &RegionTable, log: Extent) -> bool {
    table
        .entries
        .iter()
        .any(|region| overlaps(region_extent(region), log))
}

fn valid_regions(table: &RegionTable) -> bool {
    let mut ids = BTreeSet::new();
    let mut spans = Vec::new();
    for entry in &table.entries {
        let area = region_extent(entry);
        if area.offset < MIB
            || !area.offset.is_multiple_of(MIB)
            || area.length == 0
            || area.end().is_none()
            || !ids.insert(entry.guid)
        {
            return false;
        }
        spans.push(area);
    }
    spans.sort_unstable_by_key(|area| area.offset);
    spans.windows(2).all(|pair| !overlaps(pair[0], pair[1]))
}

type GeometryFault = (DamageKind, Extent, &'static str);

fn read_geometry(view: &Replay<'_>, area: Extent) -> Result<(Geometry, u64), GeometryFault> {
    let malformed = |detail| (DamageKind::Malformed, area, detail);
    let read = |offset, bytes: &mut [u8]| {
        let location = Extent::new(offset, bytes.len() as u64);
        if location.end().is_none_or(|end| end > view.size_bytes()) {
            return Err((
                DamageKind::Broken,
                location,
                "metadata extends past the image",
            ));
        }
        view.read_at(offset, bytes)
            .map_err(|_| (DamageKind::Unreadable, location, "could not read metadata"))
    };
    if area.length < METADATA_HEADER_SIZE as u64 {
        return Err(malformed("metadata region cannot hold a table header"));
    }
    let mut header = [0; METADATA_HEADER_SIZE];
    read(area.offset, &mut header)?;
    let count = usize::from(u16::from_le_bytes([header[10], header[11]]));
    let length = METADATA_HEADER_SIZE + count * METADATA_ENTRY_SIZE;
    if count > 2047 || length as u64 > area.length {
        return Err(malformed("metadata table is too large for its region"));
    }
    let mut bytes = vec![0; length];
    bytes[..METADATA_HEADER_SIZE].copy_from_slice(&header);
    read(
        area.offset + METADATA_HEADER_SIZE as u64,
        &mut bytes[METADATA_HEADER_SIZE..],
    )?;
    let table = MetadataTable::parse(bytes).map_err(|_| malformed("invalid metadata table"))?;

    let item = |id: [u8; 16], buf: &mut [u8]| {
        let mut matches = table.entries.iter().filter(|entry| entry.item_id == id);
        let entry = matches
            .next()
            .ok_or_else(|| malformed("geometry item missing"))?;
        let start = u64::from(entry.offset);
        if matches.next().is_some()
            || start < length as u64
            || u64::from(entry.length) != buf.len() as u64
            || start + u64::from(entry.length) > area.length
        {
            return Err(malformed("invalid or duplicate geometry item"));
        }
        read(area.offset + start, buf)
    };
    let mut params = [0; 8];
    let mut size = [0; 8];
    let mut sector = [0; 4];
    item(item_ids::FILE_PARAMETERS, &mut params)?;
    item(item_ids::VIRTUAL_DISK_SIZE, &mut size)?;
    item(item_ids::LOGICAL_SECTOR_SIZE, &mut sector)?;
    let params =
        FileParameters::parse(&params).map_err(|_| malformed("invalid file parameters"))?;
    let size = read_virtual_disk_size(&size).map_err(|_| malformed("invalid virtual size"))?;
    let sector = read_sector_size(&sector).map_err(|_| malformed("invalid sector size"))?;
    let block = u64::from(params.block_size);
    if !block.is_power_of_two()
        || !(MIB..=256 * MIB).contains(&block)
        || !matches!(sector, 512 | 4096)
        || size > MAX_VIRTUAL_SIZE
        || !size.is_multiple_of(u64::from(sector))
    {
        return Err(malformed("invalid disk geometry"));
    }
    if table.entries.iter().any(|e| {
        e.flags & METADATA_FLAG_IS_REQUIRED != 0
            && !(RECOGNISED_ITEMS.contains(&e.item_id)
                || params.has_parent() && e.item_id == PARENT_LOCATOR)
    }) {
        return Err(malformed("unrecognized required metadata item"));
    }
    Ok((
        Geometry {
            size,
            block,
            sector: u64::from(sector),
            ratio: chunk_ratio(params.block_size, sector),
            parent: params.has_parent(),
        },
        length as u64,
    ))
}

#[derive(Default)]
struct GuestMap {
    mapped: Vec<(u64, Extent)>,
    unknown: Vec<Extent>,
}

impl GuestMap {
    fn unknown(&mut self, offset: u64, length: u64) {
        push_range(&mut self.unknown, Extent::new(offset, length));
    }

    fn stored(&mut self, guest: u64, host: u64, length: u64) {
        if length == 0 {
            return;
        }
        if let Some((at, span)) = self.mapped.last_mut() {
            if *at + span.length == guest && span.end() == Some(host) {
                span.length += length;
                return;
            }
        }
        self.mapped.push((guest, Extent::new(host, length)));
    }
}

fn push_range(ranges: &mut Vec<Extent>, next: Extent) {
    if next.length == 0 {
        return;
    }
    if let Some(last) = ranges.last_mut() {
        if last.end().is_some_and(|end| end >= next.offset) {
            last.length = last.length.max(next.offset - last.offset + next.length);
            return;
        }
    }
    ranges.push(next);
}

impl Probe<'_> {
    fn map_blocks(
        &mut self,
        view: &Replay<'_>,
        geometry: Geometry,
        bat: &RegionEntry,
        reserved: &[Extent],
        parents: &[u64],
        map: &mut GuestMap,
    ) {
        let count = geometry.size.div_ceil(geometry.block);
        let entries =
            u64::from(bat.length).min(view.size_bytes().saturating_sub(bat.file_offset)) / ENTRY;
        let records_end = count
            .checked_sub(1)
            .map_or(0, |last| data_bat_index(last, geometry.ratio) + 1);
        let covered = entries.min(records_end);
        let mut raw = [0u8; 4096];
        let mut records = Vec::new();
        let mut unreadable = Vec::new();
        let mut bitmaps = BTreeMap::new();
        if geometry.parent {
            for chunk in 0..count.div_ceil(geometry.ratio) {
                let bitmap_index = chunk * (geometry.ratio + 1) + geometry.ratio;
                if bitmap_index >= entries {
                    break;
                }
                let offset = bat.file_offset + bitmap_index * ENTRY;
                let location = Extent::new(offset, ENTRY);
                match read_entry(view, offset) {
                    Some(entry) if entry.state == PayloadState::FullyPresent => {
                        bitmaps.insert(chunk, Extent::new(entry.file_offset, MIB));
                    }
                    Some(entry) if entry.state == PayloadState::NotPresent => {}
                    Some(_) => self.finding(
                        location,
                        "BAT",
                        DamageKind::Malformed,
                        "invalid bitmap state",
                    ),
                    None => self.finding(
                        location,
                        "BAT",
                        view.missing_kind(location),
                        "bitmap entry could not be read",
                    ),
                }
            }
        }
        for first in (0..covered).step_by(raw.len() / ENTRY as usize) {
            let end = covered.min(first + raw.len() as u64 / ENTRY);
            let start = bat.file_offset + first * ENTRY;
            let batch = view
                .read_at(start, &mut raw[..((end - first) * ENTRY) as usize])
                .is_ok();
            for index in first..end {
                let in_chunk = index % (geometry.ratio + 1);
                if in_chunk == geometry.ratio {
                    continue;
                }
                let location = Extent::new(bat.file_offset + index * ENTRY, ENTRY);
                let at = ((index - first) * ENTRY) as usize;
                let bytes = &mut raw[at..at + ENTRY as usize];
                if !batch && view.read_at(location.offset, bytes).is_err() {
                    push_range(&mut unreadable, location);
                    records.push((index, None));
                    continue;
                }
                let entry = BatEntry::from_u64(read_u64_le(bytes, 0));
                if entry.state == PayloadState::NotPresent && entry.file_offset == 0 {
                    continue;
                }
                records.push((index, Some(entry)));
            }
        }
        for range in unreadable {
            self.finding(
                range,
                "BAT",
                view.missing_kind(range),
                "entries could not be read",
            );
        }

        let mut allocations: Vec<_> = records
            .iter()
            .filter_map(|(index, entry)| {
                entry
                    .filter(|entry| entry.state.block_on_disk())
                    .map(|entry| {
                        (
                            Extent::new(entry.file_offset, geometry.block),
                            Owner::Block(*index),
                        )
                    })
            })
            .collect();
        allocations.extend(
            bitmaps
                .iter()
                .map(|(&chunk, &span)| (span, Owner::Bitmap(chunk))),
        );
        allocations
            .retain(|(area, _)| clear_of(*area, reserved) && area.offset < view.size_bytes());
        let conflicts = conflicting_owners(&mut allocations);

        let mut next = 0;
        for (index, entry) in records {
            let block = index - index / (geometry.ratio + 1);
            let guest = block * geometry.block;
            let length = geometry.block.min(geometry.size - guest);
            if geometry.parent {
                map.unknown(next, guest - next);
            }
            next = guest + length;
            let location = Extent::new(bat.file_offset + index * ENTRY, ENTRY);
            let Some(entry) = entry else {
                map.unknown(guest, length);
                continue;
            };
            let chunk = index / (geometry.ratio + 1);
            let bitmap = bitmaps.get(&chunk).copied().filter(|&area| {
                clear_of(area, reserved) && !conflicts.contains(&Owner::Bitmap(chunk))
            });
            let mut walk = ExtentWalk {
                extents: Vec::new(),
                claimed: length,
                end: WalkEnd::Complete,
            };
            if conflicts.contains(&Owner::Block(index)) {
                self.finding(
                    location,
                    "BAT",
                    DamageKind::Mismatch,
                    "allocated blocks or bitmaps overlap",
                );
                walk.end = WalkEnd::Broken;
                map.unknown(guest, length);
            } else if entry.state.block_on_disk() {
                let area = Extent::new(entry.file_offset, geometry.block);
                if !clear_of(area, reserved) || entry.file_offset >= view.size_bytes() {
                    self.finding(
                        location,
                        "BAT",
                        DamageKind::Malformed,
                        "payload is outside the data area",
                    );
                    walk.end = WalkEnd::OutOfRange;
                    map.unknown(guest, length);
                } else if entry.state == PayloadState::FullyPresent {
                    map_payload(view, guest, entry.file_offset, length, 0, map, &mut walk);
                    if walk.end == WalkEnd::OutOfRange {
                        self.finding(location, "BAT", DamageKind::Broken, "payload is cut short");
                    }
                } else if let Some(bitmap) = bitmap {
                    map_partial(
                        view,
                        geometry,
                        Extent::new(guest, length),
                        entry.file_offset,
                        bitmap,
                        map,
                        &mut walk,
                    );
                    if walk.end != WalkEnd::Complete {
                        self.finding(
                            location,
                            "BAT",
                            DamageKind::Broken,
                            "bitmap or parent data is incomplete",
                        );
                    }
                } else {
                    self.finding(
                        location,
                        "BAT",
                        DamageKind::Broken,
                        "no trustworthy sector bitmap",
                    );
                    walk.end = WalkEnd::Broken;
                    map.unknown(guest, length);
                }
            } else {
                match entry.state {
                    PayloadState::Zero | PayloadState::Unmapped => {}
                    PayloadState::NotPresent if !geometry.parent && entry.file_offset == 0 => {}
                    state => {
                        if matches!(state, PayloadState::Reserved(_) | PayloadState::NotPresent) {
                            self.finding(
                                location,
                                "BAT",
                                DamageKind::Malformed,
                                "invalid payload state or offset",
                            );
                        }
                        map.unknown(guest, length);
                        walk.end = WalkEnd::Broken;
                    }
                }
            }
            if view.unchanged(location) {
                let integrity = if matches!(walk.end, WalkEnd::OutOfRange) {
                    Integrity::Failed
                } else {
                    Integrity::Unchecked
                };
                self.candidate(
                    location,
                    "payload BAT entry",
                    VhdxDetail::BlockEntry { index: block },
                    integrity,
                    length,
                );
                self.parents.insert(location.offset, parents.to_vec());
                self.walks.insert(location.offset, walk);
            }
        }
        // The covered prefix ends just before the first absent payload entry,
        // even when the last BAT slot was a sector bitmap.
        let blocks = covered - covered / (geometry.ratio + 1);
        let covered_size = (blocks * geometry.block).min(geometry.size);
        if geometry.parent {
            map.unknown(next, covered_size - next);
        }
        if covered_size < geometry.size {
            self.finding(
                region_extent(bat),
                "BAT",
                DamageKind::Broken,
                "BAT is cut short",
            );
            map.unknown(covered_size, geometry.size - covered_size);
        }
    }
}

fn read_entry(view: &Replay<'_>, offset: u64) -> Option<BatEntry> {
    let mut bytes = [0; ENTRY as usize];
    view.read_at(offset, &mut bytes).ok()?;
    Some(BatEntry::from_u64(u64::from_le_bytes(bytes)))
}

fn clear_of(area: Extent, reserved: &[Extent]) -> bool {
    area.end().is_some() && !reserved.iter().any(|&other| overlaps(area, other))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Owner {
    Block(u64),
    Bitmap(u64),
}

fn conflicting_owners(allocations: &mut [(Extent, Owner)]) -> BTreeSet<Owner> {
    allocations.sort_unstable_by_key(|(area, _)| area.offset);
    let mut conflicts = BTreeSet::new();
    let mut furthest = 0;
    let mut previous = None;
    for &(area, owner) in allocations.iter() {
        if area.offset < furthest {
            conflicts.insert(owner);
            conflicts.extend(previous);
        }
        let end = area.offset + area.length;
        if end > furthest {
            furthest = end;
            previous = Some(owner);
        }
    }
    conflicts
}

fn map_partial(
    view: &Replay<'_>,
    geometry: Geometry,
    guest: Extent,
    host: u64,
    bitmap: Extent,
    map: &mut GuestMap,
    walk: &mut ExtentWalk,
) {
    let sectors = guest.length.div_ceil(geometry.sector);
    let block_in_chunk = (guest.offset / geometry.block) % geometry.ratio;
    let first_byte = bitmap.offset + block_in_chunk * (geometry.block / geometry.sector / 8);
    let mut flags = vec![0; sectors.div_ceil(8) as usize];
    let bulk = view.read_at(first_byte, &mut flags).is_ok();
    for (index, flag) in flags.iter_mut().enumerate() {
        let readable = bulk
            || view
                .read_at(first_byte + index as u64, std::slice::from_mut(flag))
                .is_ok();
        for bit in 0..8 {
            let offset = (index as u64 * 8 + bit) * geometry.sector;
            if offset >= guest.length {
                break;
            }
            let span = geometry.sector.min(guest.length - offset);
            if readable && *flag & (1 << bit) != 0 {
                map_payload(
                    view,
                    guest.offset + offset,
                    host + offset,
                    span,
                    offset,
                    map,
                    walk,
                );
            } else {
                map.unknown(guest.offset + offset, span);
                walk.end = WalkEnd::Broken;
            }
        }
    }
}

fn map_payload(
    view: &Replay<'_>,
    guest: u64,
    host: u64,
    length: u64,
    walk_offset: u64,
    map: &mut GuestMap,
    walk: &mut ExtentWalk,
) {
    let mut at = host;
    for area in view.available(host, host + length) {
        if at < area.offset {
            map.unknown(guest + (at - host), area.offset - at);
            walk.end = WalkEnd::OutOfRange;
        }
        map.stored(guest + (area.offset - host), area.offset, area.length);
        view.raw_walk(walk, walk_offset + (area.offset - host), area);
        at = area.offset + area.length;
    }
    if at < host + length {
        map.unknown(guest + (at - host), host + length - at);
        walk.end = WalkEnd::OutOfRange;
    }
}

/// A guest disk over the original image and any validated in-memory replay.
pub struct VirtualDisk<'a> {
    view: Replay<'a>,
    size: u64,
    map: GuestMap,
}

impl VirtualDisk<'_> {
    /// Guest ranges without a trusted mapping, sorted and merged. Physical
    /// read errors in mapped data also propagate when those bytes are read.
    pub fn unknown(&self) -> &[Extent] {
        &self.map.unknown
    }
}

impl BlockRead for VirtualDisk<'_> {
    fn read_at(&self, offset: u64, output: &mut [u8]) -> fs_core::Result<()> {
        let len = output.len() as u64;
        let Some(end) = offset.checked_add(len).filter(|&end| end <= self.size) else {
            return Err(fs_core::Error::OutOfBounds {
                offset,
                len,
                size: self.size,
            });
        };
        if len == 0 {
            return Ok(());
        }
        let first = self
            .map
            .unknown
            .partition_point(|u| u.offset + u.length <= offset);
        if self.map.unknown.get(first).is_some_and(|u| u.offset < end) {
            return Err(fs_core::Error::Custom(format!(
                "VHDX salvage: the read at {offset} for {len} bytes crosses an unknown range"
            )));
        }
        output.fill(0);
        let first = self
            .map
            .mapped
            .partition_point(|(at, held)| at + held.length <= offset);
        for (at, held) in &self.map.mapped[first..] {
            if *at >= end {
                break;
            }
            let from = offset.max(*at);
            let to = end.min(at + held.length);
            self.view.read_at(
                held.offset + (from - at),
                &mut output[(from - offset) as usize..(to - offset) as usize],
            )?;
        }
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        self.size
    }
}

impl SalvageAdapter for VhdxSalvage {
    type Detail = VhdxDetail;

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            missing: vec![
                Feature::DeletedCandidates,
                Feature::DeletedExtents,
                Feature::ClusterSteps,
                Feature::EncodedExtents,
                Feature::GeometryHypotheses,
            ],
        }
    }

    fn find_candidates(
        &self,
        source: &dyn BlockRead,
        range: Extent,
        sink: &mut dyn Sink<Candidate<VhdxDetail>>,
    ) -> Result<ScanReport, SalvageError> {
        let end = range
            .end()
            .filter(|&end| end <= source.size_bytes())
            .ok_or(SalvageError::Bounds)?;
        let mut report = ScanReport::default();
        if range.length == 0 {
            return Ok(report);
        }
        let probe = Probe::read(source);
        for candidate in probe.candidates {
            let at = candidate.location.offset;
            if (range.offset..end).contains(&at) {
                report.candidates += 1;
                if let ControlFlow::Break(()) = sink.accept(candidate) {
                    report.stopped_at = Some(at + 1);
                    break;
                }
            }
        }
        for area in probe.unreadable {
            let start = area.offset.max(range.offset);
            let finish = (area.offset + area.length).min(report.stopped_at.unwrap_or(end));
            push_range(
                &mut report.unreadable,
                Extent::new(start, finish.saturating_sub(start)),
            );
        }
        Ok(report)
    }

    fn walk_extents(
        &self,
        source: &dyn BlockRead,
        candidate: &Candidate<VhdxDetail>,
    ) -> Result<ExtentWalk, SalvageError> {
        if candidate.state == CandidateState::Deleted {
            return Err(SalvageError::Unsupported(Feature::DeletedExtents));
        }
        let area = candidate.location;
        if area.end().is_none_or(|end| end > source.size_bytes()) {
            return Err(SalvageError::Bounds);
        }
        if let VhdxDetail::BlockEntry { .. } = candidate.detail {
            let mut probe = Probe::read(source);
            return Ok(probe.walks.remove(&area.offset).unwrap_or(ExtentWalk {
                extents: Vec::new(),
                claimed: candidate.size.unwrap_or(0),
                end: WalkEnd::Broken,
            }));
        }
        Ok(ExtentWalk::contiguous(
            vec![area],
            area.length,
            WalkEnd::Complete,
        ))
    }

    fn rebuild_tree(
        &self,
        source: &dyn BlockRead,
        candidates: &[Candidate<VhdxDetail>],
    ) -> Result<Tree, SalvageError> {
        let mut probe = Probe::read(source);
        let ids: BTreeSet<_> = candidates.iter().map(|item| item.location.offset).collect();
        let nodes = candidates
            .iter()
            .map(|item| {
                let candidate = item.location.offset;
                let parents = if matches!(item.detail, VhdxDetail::Header) {
                    vec![ParentClaim::live(Parent::Root)]
                } else {
                    probe
                        .parents
                        .remove(&candidate)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|parent| ids.contains(parent))
                        .map(|parent| ParentClaim::live(Parent::Candidate(parent)))
                        .collect()
                };
                TreeNode { candidate, parents }
            })
            .collect();
        Ok(Tree { nodes })
    }

    fn report_damage(
        &self,
        source: &dyn BlockRead,
        sink: &mut dyn Sink<Damage>,
    ) -> Result<DamageReport, SalvageError> {
        let mut report = DamageReport::default();
        for found in Probe::read(source).damage {
            report.reported += 1;
            if sink.accept(found).is_break() {
                report.stopped = true;
                break;
            }
        }
        Ok(report)
    }

    fn read_extent(
        &self,
        source: &dyn BlockRead,
        extent: Extent,
        offset: u64,
        output: &mut [u8],
    ) -> Result<usize, SalvageError> {
        if extent.end().is_none_or(|end| end > source.size_bytes()) || offset > extent.length {
            return Err(SalvageError::Bounds);
        }
        let count = (extent.length - offset).min(output.len() as u64) as usize;
        if count != 0 {
            source
                .read_at(extent.offset + offset, &mut output[..count])
                .map_err(SalvageError::Device)?;
        }
        Ok(count)
    }
}
