//! A crafted log must not amplify a small image into unbounded replay
//! work: writes, growth, or driver calls.
//!
//! The "zero" descriptor carries an attacker-chosen length. Replaying a
//! chain of them used to write every descriptor over the whole extent the
//! chain was allowed to reach, so a few hundred tiny descriptors turned a
//! 64 MiB image into gigabytes of writes. The chain is refused before the
//! first descriptor lands, and the refusal names the replay limit.

use crate::common;

use std::fs::OpenOptions;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use common::{
    build_big_vhdx, encode_header, file_len, pattern_block, tmp_path, WriteAt, BIG_LOG_LENGTH,
    BIG_LOG_OFFSET, BIG_TOTAL_FILE_SIZE, HEADER2_OFFSET,
};
use fs_core::{BlockDevice, BlockRead, Error as CoreError, FileDevice, Result as CoreResult};
use img_vhdx::{Error, VhdxReader};

const SECTOR: usize = 4096;
const ENTRY_HEADER: usize = 64;
const DESCRIPTOR: usize = 32;

/// A log entry holding `count` "zero" descriptors, each zeroing `length`
/// bytes from offset 0. The descriptors tile the entry from its header
/// onward; no data sectors are needed.
fn zero_descriptor_entry(
    seq: u64,
    guid: &[u8; 16],
    count: usize,
    length: u64,
    last_file_offset: u64,
) -> Vec<u8> {
    let descriptors_end = ENTRY_HEADER + count * DESCRIPTOR;
    let entry_length = descriptors_end.div_ceil(SECTOR) * SECTOR;
    let mut buf = vec![0u8; entry_length];
    buf[0..4].copy_from_slice(b"loge");
    buf[8..12].copy_from_slice(&(entry_length as u32).to_le_bytes());
    buf[16..24].copy_from_slice(&seq.to_le_bytes());
    buf[24..28].copy_from_slice(&(count as u32).to_le_bytes());
    buf[32..48].copy_from_slice(guid);
    buf[48..56].copy_from_slice(&BIG_TOTAL_FILE_SIZE.to_le_bytes());
    buf[56..64].copy_from_slice(&last_file_offset.to_le_bytes());
    for i in 0..count {
        let at = ENTRY_HEADER + i * DESCRIPTOR;
        buf[at..at + 4].copy_from_slice(b"zero");
        buf[at + 8..at + 16].copy_from_slice(&length.to_le_bytes());
        buf[at + 16..at + 24].copy_from_slice(&0u64.to_le_bytes());
        buf[at + 24..at + 32].copy_from_slice(&seq.to_le_bytes());
    }
    let crc = {
        let mut tmp = buf.clone();
        tmp[4..8].fill(0);
        crc32c::crc32c(&tmp)
    };
    buf[4..8].copy_from_slice(&crc.to_le_bytes());
    buf
}

/// A file-backed device that counts writes and refuses to accept more
/// than `cap` bytes in total, so a replay that runs away fails promptly
/// instead of filling a disk.
struct BoundedWrites {
    inner: Arc<FileDevice>,
    cap: u64,
    written: Arc<AtomicU64>,
    set_lens: Arc<AtomicU64>,
}

impl BlockRead for BoundedWrites {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> CoreResult<()> {
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }
}

impl BlockDevice for BoundedWrites {
    fn write_at(&self, offset: u64, buf: &[u8]) -> CoreResult<()> {
        let already = self.written.load(Ordering::SeqCst);
        if already.saturating_add(buf.len() as u64) > self.cap {
            return Err(CoreError::Custom(
                "the bounded test device refused a write past its cap".into(),
            ));
        }
        self.inner.write_at(offset, buf)?;
        self.written.fetch_add(buf.len() as u64, Ordering::SeqCst);
        Ok(())
    }
    fn flush(&self) -> CoreResult<()> {
        self.inner.flush()
    }
    fn is_writable(&self) -> bool {
        true
    }
    fn set_len(&self, new_len: u64) -> CoreResult<()> {
        self.set_lens.fetch_add(1, Ordering::SeqCst);
        self.inner.set_len(new_len)
    }
    fn can_grow(&self) -> bool {
        true
    }
}

#[test]
fn many_zero_descriptors_are_refused_before_any_replay_write() {
    const WRITE_CAP: u64 = 1024 * 1024;
    let path = tmp_path("bounded_zero_chain");
    build_big_vhdx(&path, &pattern_block(4));

    let guid = [0x71u8; 16];
    // The mixture the audit found: descriptors whose individual spans fit
    // inside the extent the chain is allowed to reach, but whose total is
    // 255 * 64 MiB = ~16 GiB. `last_file_offset` is the file's current
    // size, so the old bound was the current size and every span fitted.
    let count = 255;
    let span = BIG_TOTAL_FILE_SIZE;
    let entry = zero_descriptor_entry(2, &guid, count, span, BIG_TOTAL_FILE_SIZE);
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        f.write_all_at(&entry, BIG_LOG_OFFSET).unwrap();
        f.write_all_at(
            &encode_header(5, guid, BIG_LOG_LENGTH, BIG_LOG_OFFSET),
            HEADER2_OFFSET,
        )
        .unwrap();
    }

    let before = file_len(&path);
    let written = Arc::new(AtomicU64::new(0));
    let set_lens = Arc::new(AtomicU64::new(0));
    let dev = Arc::new(BoundedWrites {
        inner: Arc::new(FileDevice::open_rw(&path).unwrap()),
        cap: WRITE_CAP,
        written: written.clone(),
        set_lens: set_lens.clone(),
    });

    let result = VhdxReader::open_rw_on_device(dev.clone());
    match result {
        Err(Error::LogReplay(message)) => assert!(
            message.contains("replay limit"),
            "refused, but not for the replay limit: {message}"
        ),
        Err(other) => panic!("refused, but not as LogReplay: {other:?}"),
        Ok(_) => panic!(
            "a chain of {count} zero descriptors totalling {} bytes opened",
            count as u64 * span
        ),
    }
    assert_eq!(
        written.load(Ordering::SeqCst),
        0,
        "the refused chain still wrote bytes to the device"
    );
    assert_eq!(
        set_lens.load(Ordering::SeqCst),
        0,
        "the refused chain still asked the device to grow"
    );
    assert_eq!(
        file_len(&path),
        before,
        "the refused open changed the image file's length"
    );
}
