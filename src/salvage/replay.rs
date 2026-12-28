//! A source view over validated log descriptors. Unwritten growth has no
//! source bytes, so the view never supplies zeros for it.

use std::collections::BTreeSet;

use fs_core::layers::{DamageKind, Extent, ExtentWalk, WalkEnd, WalkExtent};
use fs_core::{BlockRead, Error, Result};

use crate::header::{Header, LOG_VERSION_V0};
use crate::log::{self, Descriptor, LOG_SECTOR_SIZE};
use crate::region_table::{REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET, REGION_TABLE_SIZE};

use super::{overlaps, MIB};

const SECTOR: u64 = LOG_SECTOR_SIZE as u64;
// The strict log decoder takes a contiguous buffer. Bound it independently
// of the apparent size of a potentially sparse image.
const MAX_LOG_BYTES: u64 = 64 * MIB;

pub(super) struct Replay<'a> {
    base: &'a dyn BlockRead,
    size: u64,
    writes: Vec<Write>,
    spans: Vec<(Extent, usize)>,
}

struct Write {
    area: Extent,
    data: Option<Vec<u8>>,
}

impl<'a> Replay<'a> {
    pub(super) fn new(base: &'a dyn BlockRead) -> Self {
        Self {
            base,
            size: base.size_bytes(),
            writes: Vec::new(),
            spans: Vec::new(),
        }
    }

    pub(super) fn replay(&mut self, header: &Header) -> std::result::Result<bool, String> {
        if header.log_version != LOG_VERSION_V0 {
            return Err("unrecognized log version".into());
        }
        let length = u64::from(header.log_length);
        let start = header.log_offset;
        let pending = header.log_guid != [0; 16];
        if length == 0 && !pending {
            return Ok(false);
        }
        let log = Extent::new(start, length);
        if length == 0
            || start < MIB
            || !start.is_multiple_of(MIB)
            || !length.is_multiple_of(MIB)
            || log.end().is_none_or(|end| end > self.size)
        {
            return Err("log region is misaligned, missing, or outside the image".into());
        }
        if !pending {
            return Ok(false);
        }
        if length > MAX_LOG_BYTES {
            return Err("log region exceeds the in-memory replay limit (64 MiB)".into());
        }

        let mut bytes = vec![0; length as usize];
        self.base
            .read_at(start, &mut bytes)
            .map_err(|error| error.to_string())?;
        let chain = log::collect_salvage_chain(&bytes, &header.log_guid)
            .map_err(|error| error.to_string())?;
        if chain.is_empty() {
            return Ok(false);
        }
        if chain
            .last()
            .is_some_and(|head| head.header.flushed_file_offset > self.size)
        {
            return Err("image is shorter than the flushed extent recorded in its log".into());
        }
        let size = log::plan_replay(self.size, &chain).map_err(|error| error.to_string())?;
        let mut writes = Vec::new();
        for entry in chain {
            if entry.header.last_file_offset > size {
                return Err("log describes growth beyond the replay limit".into());
            }
            for descriptor in entry.descriptors {
                let (offset, length, data) = match descriptor {
                    Descriptor::Zero {
                        file_offset,
                        zero_length,
                        ..
                    } => (file_offset, zero_length, None),
                    Descriptor::Data {
                        file_offset,
                        sector,
                        ..
                    } => (file_offset, sector.len() as u64, Some(sector)),
                };
                if length == 0 {
                    continue;
                }
                let area = Extent::new(offset, length);
                let inside_tables =
                    [REGION_TABLE1_OFFSET, REGION_TABLE2_OFFSET]
                        .iter()
                        .any(|&table| {
                            offset >= table
                                && area
                                    .end()
                                    .is_some_and(|end| end <= table + REGION_TABLE_SIZE as u64)
                        });
                if !offset.is_multiple_of(SECTOR)
                    || !length.is_multiple_of(SECTOR)
                    || area.end().is_none_or(|end| end > size)
                    || (offset < MIB && !inside_tables)
                    || overlaps(area, log)
                {
                    return Err("log descriptor targets an invalid span".into());
                }
                writes.push(Write { area, data });
            }
        }
        // Commit the view only after every descriptor has been checked.
        self.spans = last_writes(&writes);
        self.writes = writes;
        self.size = size;
        Ok(true)
    }

    fn patches(&self, start: u64, end: u64) -> impl Iterator<Item = (Extent, &Write)> {
        let first = self
            .spans
            .partition_point(|(area, _)| area.offset + area.length <= start);
        self.spans[first..]
            .iter()
            .take_while(move |(area, _)| area.offset < end)
            .map(move |(area, index)| {
                let from = area.offset.max(start);
                let to = (area.offset + area.length).min(end);
                (Extent::new(from, to - from), &self.writes[*index])
            })
    }

    pub(super) fn unchanged(&self, area: Extent) -> bool {
        area.end().is_some_and(|end| {
            end <= self.base.size_bytes() && self.patches(area.offset, end).next().is_none()
        })
    }

    pub(super) fn missing_kind(&self, area: Extent) -> DamageKind {
        if area.end().is_some_and(|end| end <= self.base.size_bytes()) {
            DamageKind::Unreadable
        } else {
            DamageKind::Missing
        }
    }

    pub(super) fn available(&self, start: u64, end: u64) -> impl Iterator<Item = Extent> + '_ {
        let base_end = self.base.size_bytes().min(end);
        (start < base_end)
            .then(|| Extent::new(start, base_end - start))
            .into_iter()
            .chain(self.patches(start.max(base_end), end).map(|(area, _)| area))
    }

    // Walks have raw source provenance. A logged sector may merge bytes
    // from two log records, so leave it to the virtual disk's decoded view.
    pub(super) fn raw_walk(&self, walk: &mut ExtentWalk, guest: u64, area: Extent) {
        let end = area.offset + area.length;
        let mut at = area.offset;
        let mut add = |start, end| {
            if start < end {
                let offset = guest + (start - area.offset);
                if let Some(last) = walk.extents.last_mut() {
                    if last.end() == Some(offset) && last.source.end() == Some(start) {
                        last.source.length += end - start;
                        return;
                    }
                }
                walk.extents
                    .push(WalkExtent::stored(offset, Extent::new(start, end - start)));
            }
        };
        let mut replayed = false;
        for (patch, _) in self.patches(area.offset, end) {
            add(at, patch.offset);
            at = patch.offset + patch.length;
            replayed = true;
        }
        add(at, end);
        if replayed && walk.end == WalkEnd::Complete {
            walk.end = WalkEnd::Broken;
        }
    }
}

// Sweep the descriptor boundaries in host order. At any byte, the latest
// descriptor in chain order wins. Zero descriptors cost space for two
// boundaries even when they cover many sectors.
fn last_writes(writes: &[Write]) -> Vec<(Extent, usize)> {
    let mut edges: Vec<_> = writes
        .iter()
        .enumerate()
        .flat_map(|(index, write)| {
            [
                (write.area.offset, true, index),
                (write.area.offset + write.area.length, false, index),
            ]
        })
        .collect();
    edges.sort_unstable();

    let mut spans = Vec::new();
    let mut active = BTreeSet::new();
    let mut at = 0;
    for (edge, starts, index) in edges {
        if at < edge {
            if let Some(&last) = active.last() {
                spans.push((Extent::new(at, edge - at), last));
            }
        }
        if starts {
            active.insert(index);
        } else {
            active.remove(&index);
        }
        at = edge;
    }
    spans
}

impl BlockRead for Replay<'_> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let len = buf.len() as u64;
        let bounds = || Error::OutOfBounds {
            offset,
            len,
            size: self.size,
        };
        let end = offset
            .checked_add(len)
            .filter(|&end| end <= self.size)
            .ok_or_else(bounds)?;
        if len == 0 {
            return Ok(());
        }
        let mut at = offset;
        let read_base = |start: u64, end: u64, buf: &mut [u8]| {
            if start < end {
                if end > self.base.size_bytes() {
                    return Err(bounds());
                }
                self.base.read_at(
                    start,
                    &mut buf[(start - offset) as usize..(end - offset) as usize],
                )?;
            }
            Ok(())
        };
        for (area, write) in self.patches(offset, end) {
            read_base(at, area.offset, buf)?;
            at = area.offset + area.length;
            let output = &mut buf[(area.offset - offset) as usize..(at - offset) as usize];
            match &write.data {
                Some(data) => {
                    let start = (area.offset - write.area.offset) as usize;
                    output.copy_from_slice(&data[start..start + output.len()]);
                }
                None => output.fill(0),
            }
        }
        read_base(at, end, buf)
    }

    fn size_bytes(&self) -> u64 {
        self.size
    }
}
