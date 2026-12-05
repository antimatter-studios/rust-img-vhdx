//! The order in which a write reaches the disk, saves included.
//!
//! A power cut is survived because each step is saved before the next one needs it.
//! These tests keep that order: leaving out, adding or moving a save changes it.
//! They do not prove that the order is the right one, only that it has not changed.

use crate::common;

use common::{
    build_big_vhdx, inject_dirty_log, pattern_block, tmp_path, TempPath, BIG_BAT_OFFSET,
    BIG_BLOCK_SIZE, BIG_DATA_BLOCK0_OFFSET, BIG_LOG_LENGTH, BIG_LOG_OFFSET, BIG_TOTAL_FILE_SIZE,
    HEADER1_OFFSET, HEADER2_OFFSET,
};
use fs_core::{BlockDevice, BlockRead, FileDevice, Result};
use img_vhdx::VhdxReader;
use std::sync::{Arc, Mutex};

const DATA: [u8; 4096] = [0xC7; 4096];

/// Writes the file, makes no save, and names each step.
struct Steps {
    inner: FileDevice,
    seen: Mutex<Vec<&'static str>>,
}

impl Steps {
    fn step(&self, name: &'static str) {
        let mut seen = self.seen.lock().unwrap();
        // A run of zeros may be written in any number of pieces.
        if name != "zeros" || seen.last() != Some(&name) {
            seen.push(name);
        }
    }
}

impl BlockRead for Steps {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }
}

impl BlockDevice for Steps {
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        self.inner.write_at(offset, buf)?;
        let log = BIG_LOG_OFFSET..BIG_LOG_OFFSET + u64::from(BIG_LOG_LENGTH);
        self.step(match offset {
            HEADER1_OFFSET => "header 1",
            HEADER2_OFFSET => "header 2",
            BIG_BAT_OFFSET => "block table",
            o if log.contains(&o) && buf.iter().all(|b| *b == 0) => "zeros",
            o if log.contains(&o) => "log entry",
            o if o == BIG_DATA_BLOCK0_OFFSET + 8192 => "replayed sector",
            o if o >= BIG_TOTAL_FILE_SIZE && buf == DATA => "data",
            o if o >= BIG_TOTAL_FILE_SIZE && buf.iter().all(|b| *b == 0) => "zeros",
            _ => "somewhere else",
        });
        Ok(())
    }
    fn set_len(&self, len: u64) -> Result<()> {
        self.inner.set_len(len)?;
        self.step("grow");
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        self.step("SAVE");
        Ok(())
    }
    fn is_writable(&self) -> bool {
        true
    }
    fn can_grow(&self) -> bool {
        true
    }
}

fn watched(path: &TempPath) -> Arc<Steps> {
    Arc::new(Steps {
        inner: FileDevice::open_rw(path).unwrap(),
        seen: Mutex::default(),
    })
}

fn steps(dev: &Steps) -> String {
    dev.seen.lock().unwrap().join(", ")
}

#[test]
fn an_allocating_write_saves_each_step_before_the_next() {
    let path = tmp_path("save_order_write");
    build_big_vhdx(&path, &pattern_block(9));
    let dev = watched(&path);
    let disk = VhdxReader::open_rw_on_device(dev.clone()).unwrap();
    disk.write_at(u64::from(BIG_BLOCK_SIZE) + 12 * 1024, &DATA)
        .unwrap();
    disk.flush().unwrap();
    // The last save is the flush.
    assert_eq!(
        steps(&dev),
        "grow, zeros, SAVE, log entry, SAVE, header 2, SAVE, \
         block table, SAVE, data, SAVE, SAVE"
    );
}

#[test]
fn a_replayed_log_is_saved_before_it_is_marked_done() {
    let path = tmp_path("save_order_replay");
    build_big_vhdx(&path, &pattern_block(9));
    inject_dirty_log(&path, [0x77; 16]);
    let dev = watched(&path);
    drop(VhdxReader::open_rw_on_device(dev.clone()).unwrap());
    assert_eq!(
        steps(&dev),
        "replayed sector, SAVE, zeros, SAVE, header 1, SAVE"
    );
}
