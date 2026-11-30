//! Disk images stay on disk: a test reads and changes an image file where it
//! is, one structure at a time.
//!
//! A test holds a header slot, a region table or a sector, never the whole
//! image. A whole-file `std::fs::read` of the 64 MiB fixture is 64 MiB of the
//! test process's own memory, held for as long as the test runs and
//! multiplied by every test libtest runs at once. On disk the same bytes are
//! the page cache's, which the kernel gives back under pressure.
//! `tests/scripts/test-disk-images-on-disk.sh` refuses the whole-file read
//! and the in-memory image device coming back.
//!
//! The suites that use the fixture builders reach this as `common::on_disk`.
//! `qemu_validation.rs` and `fuzz_decoders.rs` reach it with `#[path]`, as
//! `qemu_validation.rs` reaches `temp_path.rs`, so it names nothing else in
//! `tests/common/`.

#![allow(dead_code)] // not every consumer uses every helper

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

/// How much of a file a comparison or a generated write holds at once.
pub const CHUNK: usize = 1 << 20;

/// The most [`read_region`] returns: a structure, never an image.
pub const READ_LIMIT: usize = 16 << 20;

/// The file's length in bytes.
pub fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("stat {}: {e}", path.display()))
        .len()
}

/// The `len` bytes at `offset` in the file: a structure to inspect, at most
/// [`READ_LIMIT`].
pub fn read_region(path: &Path, offset: u64, len: usize) -> Vec<u8> {
    assert!(
        len <= READ_LIMIT,
        "read {len} bytes: a test reads structures, never an image"
    );
    let mut file = File::open(path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    file.seek(SeekFrom::Start(offset)).unwrap();
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)
        .unwrap_or_else(|e| panic!("read {len} bytes at {offset} of {}: {e}", path.display()));
    buf
}

/// The little-endian `u64` at `offset` in the file.
pub fn read_u64(path: &Path, offset: u64) -> u64 {
    u64::from_le_bytes(read_region(path, offset, 8).try_into().unwrap())
}

/// Write `bytes` at `offset` in the file, in place.
pub fn write_region(path: &Path, offset: u64, bytes: &[u8]) {
    let mut file = OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap_or_else(|e| panic!("open {} to write: {e}", path.display()));
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(bytes).unwrap_or_else(|e| {
        panic!(
            "write {} bytes at {offset} of {}: {e}",
            bytes.len(),
            path.display()
        )
    });
    file.flush().unwrap();
}

/// Whether two files hold exactly the same bytes: the same length, then
/// compared a mebibyte at a time.
pub fn same_bytes(a: &Path, b: &Path) -> bool {
    let len = file_len(a);
    if len != file_len(b) {
        return false;
    }
    let mut left = File::open(a).unwrap_or_else(|e| panic!("open {}: {e}", a.display()));
    let mut right = File::open(b).unwrap_or_else(|e| panic!("open {}: {e}", b.display()));
    let (mut x, mut y) = (vec![0u8; CHUNK], vec![0u8; CHUNK]);
    let mut at = 0u64;
    while at < len {
        let n = CHUNK.min((len - at) as usize);
        left.read_exact(&mut x[..n]).unwrap();
        right.read_exact(&mut y[..n]).unwrap();
        if x[..n] != y[..n] {
            return false;
        }
        at += n as u64;
    }
    true
}

/// A new file at `path` of `len` bytes, the byte at `i` being `byte_at(i)`,
/// written a mebibyte at a time.
pub fn write_generated(path: &Path, len: u64, byte_at: impl Fn(u64) -> u8) {
    let mut file = File::create(path).unwrap_or_else(|e| panic!("create {}: {e}", path.display()));
    let mut chunk = vec![0u8; CHUNK];
    let mut at = 0u64;
    while at < len {
        let n = CHUNK.min((len - at) as usize);
        for (i, b) in chunk[..n].iter_mut().enumerate() {
            *b = byte_at(at + i as u64);
        }
        file.write_all(&chunk[..n]).unwrap();
        at += n as u64;
    }
    file.flush().unwrap();
}

/// A source the reader can be opened on, read-only: `BlockDevice`'s
/// defaults refuse every write, as a source handed to a salvage check or a
/// fuzz case must.
pub struct ReadOnly(pub Arc<dyn fs_core::BlockRead>);

impl fs_core::BlockRead for ReadOnly {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.0.read_at(offset, buf)
    }

    fn size_bytes(&self) -> u64 {
        self.0.size_bytes()
    }
}

impl fs_core::BlockDevice for ReadOnly {}
