//! Pure-Rust VHDX (Microsoft VHD's modern successor) reader. Used by
//! Hyper-V and WSL2.
//!
//! Implements [`fs_core::BlockRead`] and [`fs_core::BlockDevice`] so a
//! `VhdxReader` plugs into the partition probe + filesystem driver
//! stack — and can be exposed as a generic
//! `fs_core::ffi::FsCoreDevice` handle through the C ABI the `ffi`
//! feature builds.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod bat;
#[cfg(feature = "ffi")]
pub mod capi;
/// Little-endian field reads, shared by every parser here.
mod endian;
pub mod error;
pub mod header;
pub mod log;
pub mod metadata;
pub mod reader;
pub mod region_table;
pub mod salvage;

pub use error::{Error, Result};
pub use reader::VhdxReader;

/// The unit tests' volumes, on disk.
///
/// A test that applies a log or zeroes a range needs a device to do it to,
/// and that device is a file (`Scratch`, over
/// `fs_core::test_support::FileVolume`), never a
/// `Vec` held for the length of the test and multiplied by every test
/// libtest runs at once.
#[cfg(test)]
pub(crate) mod test_volume {
    use std::sync::Arc;

    use fs_core::test_support::{FileVolume, ImageDevice};
    use fs_core::{BlockDevice, FileDevice};

    /// How much of a volume one fill writes at a time.
    const CHUNK: usize = 1 << 20;

    /// A test's disk image: a sparse file beside the test executable (a
    /// disk-backed directory, never tmpfs), removed when the last handle on it
    /// closes. rust-fs-core's `FileVolume` owns the file; this keeps the one
    /// writer the fixtures write through.
    pub(crate) struct Scratch {
        volume: FileVolume,
        writer: ImageDevice,
    }

    impl Scratch {
        /// A zero-filled image of `len` bytes.
        pub(crate) fn new(len: u64) -> Self {
            let root = std::env::current_exe()
                .expect("locate the test executable")
                .parent()
                .expect("the test executable has a parent directory")
                .to_owned();
            let volume = FileVolume::new_sparse(&root, len).expect("create the test image");
            let writer = volume.open_device().expect("open the test image to write");
            Self { volume, writer }
        }

        /// Writes `bytes` at `offset`.
        pub(crate) fn write(&self, offset: u64, bytes: &[u8]) {
            self.writer
                .write_at(offset, bytes)
                .expect("write the test image");
        }

        /// The image, read and written through a handle of its own.
        pub(crate) fn device(&self) -> Arc<FileDevice> {
            Arc::new(FileDevice::open_rw(self.volume.path()).expect("open the test image"))
        }
    }

    /// A new volume of `len` bytes, every one of them `fill`, written a
    /// mebibyte at a time.
    pub(crate) fn filled(len: u64, fill: u8) -> Scratch {
        let volume = Scratch::new(len);
        let chunk = vec![fill; CHUNK];
        let mut at = 0u64;
        while at < len {
            let n = CHUNK.min((len - at) as usize);
            volume.write(at, &chunk[..n]);
            at += n as u64;
        }
        volume
    }
}

// DOES THIS BUILD ACTUALLY TRAP AN ARITHMETIC OVERFLOW?
//
// Inline in `lib.rs` rather than a module of its own, for the reason
// `tests/ci_profile.rs` explains at length: a separate file under `src/`
// hangs off one `mod` line, and losing that line leaves the file present,
// uncompiled, and asserting nothing, with no lint to say so. Inline,
// there is no declaration to lose. It cannot live in `tests/` at all --
// it has to be part of the library target that the debug step builds,
// because the question it answers is about that build.
#[cfg(test)]
mod overflow_checks {
    /// Set by the debug step in `ci.yml`, and by nothing else.
    ///
    /// The release step must NOT set it: overflow checks are off there
    /// deliberately, because that is what ships.
    const HANDSHAKE: &str = "EXPECT_OVERFLOW_CHECKS";

    /// Perform an overflow and report whether the program was stopped.
    ///
    /// This is the only question that matters and the only one that
    /// cannot be answered by reading a file. `overflow-checks` can be
    /// turned off by a manifest key in four spellings, by a
    /// `CARGO_PROFILE_TEST_OVERFLOW_CHECKS` variable set at step or job
    /// level, by `.cargo/config.toml`, and by whatever cargo adds next.
    /// Each of those was found separately, all the same shape: a scanner
    /// asking whether a known spelling of "disabled" appears in the text
    /// it happens to read. This asks the build instead.
    fn this_build_traps_an_overflow() -> bool {
        // The hook is silenced so a deliberate panic does not print a
        // scary backtrace into a passing job's log. `set_hook` is
        // process-wide, so for the moment this is installed another
        // thread's panic message would be swallowed too -- it would
        // still fail, just less legibly. Narrow, and worth it against a
        // log line that reads as a failure on every green run.
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let trapped = std::panic::catch_unwind(|| {
            // `black_box` keeps this out of const evaluation, where it
            // would be a compile error rather than a runtime trap.
            let big = std::hint::black_box(u64::MAX);
            std::hint::black_box(big + 1);
        })
        .is_err();
        std::panic::set_hook(previous);
        trapped
    }

    /// When the gate says it built a profile that traps, check that it
    /// did.
    ///
    /// # What guards this test's own relevance
    ///
    /// With `HANDSHAKE` unset this asserts nothing, which is the shape
    /// of a test that passes because its fixture is missing. It is not
    /// guarded here, because it cannot be: a build cannot tell whether
    /// it was supposed to be the checking one. It is guarded in
    /// `tests/ci_profile.rs`, which reads `ci.yml` and refuses if no
    /// `cargo test` there runs without `--release` while setting this
    /// variable. Delete the step, or drop the variable from it, and that
    /// test fails.
    ///
    /// The two are not redundant. A runtime check cannot notice its own
    /// absence; a text scan cannot tell whether the build it describes
    /// works. One proves the step is there, this proves it can see.
    #[test]
    fn the_build_the_gate_asked_to_check_does_check() {
        let asked = match std::env::var(HANDSHAKE) {
            Ok(value) if !value.is_empty() => value,
            _ => return,
        };

        assert!(
            this_build_traps_an_overflow(),
            "{HANDSHAKE}={asked} was set, so this run is the one that is \
             supposed to panic on arithmetic overflow -- and it did not. \
             The checks are off in the profile the gate built. Something \
             turned them off where nothing reading Cargo.toml can see it: \
             a CARGO_PROFILE_TEST_OVERFLOW_CHECKS variable at step or job \
             level, a .cargo/config.toml, or a cargo mechanism newer than \
             this comment. The debug step is running and blind, which is \
             the exact state it exists to rule out."
        );
    }
}
