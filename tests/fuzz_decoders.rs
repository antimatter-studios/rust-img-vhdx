//! The stable-toolchain half of the fuzzing setup: replay the corpus,
//! then mutate it, and refuse if a decoder panics, hangs, or if the
//! suite quietly stopped doing any work.
//!
//! # Why there are two halves
//!
//! `fuzz/` holds `cargo-fuzz` targets. Those are the explorer: they run
//! for as long as you give them and find inputs nobody thought of. They
//! cannot be a required check, because how long they ran decides what
//! they found, and a fresh discovery would fail whichever unrelated
//! pull request happened to be open.
//!
//! This suite is the gate. Deterministic, on the stable toolchain, in
//! every pull request, reading the same `fuzz/corpus/` the explorer
//! does. Anything the explorer finds is committed there and replayed
//! here from then on.
//!
//! # Why the corpus is mostly sections, and only one whole image
//!
//! VHDX has more attacker-controlled indirection than any other format
//! in this family: the region table points at the metadata table, which
//! declares the block size and virtual disk size, which the BAT is then
//! indexed with. Each hop is an offset and a length read out of the
//! image.
//!
//! A VHDX is also 8 MB before it holds anything -- a 1 MB log region,
//! the metadata and BAT regions, and alignment between them -- and that
//! is the format's floor rather than a choice. So the header, region
//! table, metadata region and log region are cut out of three images
//! and seeded on their own at 64 KiB each, and exactly ONE whole image
//! is committed for the target that has to open one. Git stores it in
//! about 17 KB because it is nearly all zeros.
//!
//! That image gets a much smaller case budget than the section targets,
//! which is what `cases` on each target is for: every case opens and
//! reads a whole image, and a whole image per case at the section
//! targets' rate would be minutes rather than seconds.
//!
//! # The image seed stays on disk
//!
//! A section seed is a structure of at most 64 KiB, and its cases are
//! mutated copies of it in memory. The image seed is not copied: it is
//! opened read-only from its file, and each case's mutations are patches
//! laid over it, so only the bytes a case changed are held.
//!
//! # The corpus is an oracle
//!
//! `qemu-io` wrote `A` at offset 0 and `B` at 512 KiB, both inside
//! block 0, and left block 1 unallocated. `the_corpus_reads_back_what_qemu_img_wrote` checks
//! that this crate returns exactly that, so the reference
//! implementation is the standard on every pull request -- on a machine
//! with no `qemu-img` installed.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

// The bounded walk, shared verbatim with the explorer. See
// fuzz/shared/walk.rs for why it is included rather than depended on. The
// gate uses only `walk_device`; `walk` and its in-memory `Bytes` are the
// explorer's, which libFuzzer hands its cases as bytes.
#[allow(dead_code)]
mod shared {
    include!("../fuzz/shared/walk.rs");
}
use shared::walk_device;

// Seeds are read and patched where they are, by the one file of helpers
// every suite uses.
#[path = "common/on_disk.rs"]
mod on_disk;
use on_disk::{file_len, read_region, ReadOnly};

use fs_core::layers::conformance::salvage::Overlay;
use fs_core::{BlockDevice, BlockRead};

/// Distinct starting points for the mutation stream. Fixed, so a
/// failure reproduces from the message alone.
const SEEDS: u64 = 6;

/// Below this, the suite is not doing its job.
const CASE_FLOOR: usize = 6_000;

/// Long enough that a loaded machine is never the reason, short enough
/// that a genuine hang is reported rather than left to the job timeout.
const DEADLINE: Duration = Duration::from_secs(180);

// ---------------------------------------------------------------- targets

struct Target {
    corpus: &'static str,
    name: &'static str,
    /// Mutated cases per (seed, starting point) pair.
    ///
    /// Per target rather than one constant, because a case costs what
    /// its seed costs to mutate and to run. A 64 KiB region table is
    /// cheap; a 9 MB image opened and read is not, and giving both the
    /// same budget would mean either a slow gate or a shallow one.
    cases: usize,
    run: Run,
}

/// How a target is handed a case.
enum Run {
    /// A structure: the seed's bytes, mutated in memory.
    Section(fn(&[u8])),
    /// A whole image: the seed's file, opened read-only, with the case's
    /// mutations laid over it.
    Image(fn(Arc<dyn BlockDevice>)),
}

fn targets() -> Vec<Target> {
    vec![
        Target {
            corpus: "image",
            name: "image",
            cases: 12,
            run: Run::Image(walk_device),
        },
        Target {
            corpus: "header",
            name: "header",
            cases: 256,
            run: Run::Section(|b| {
                let _ = img_vhdx::header::Header::parse(b);
                let _ = img_vhdx::header::compute_crc(b);
            }),
        },
        Target {
            corpus: "region_table",
            name: "region_table",
            cases: 128,
            run: Run::Section(|b| {
                if let Ok(table) = img_vhdx::region_table::RegionTable::parse(b) {
                    let _ = table.unknown_required();
                    let _ = table.find(&[0u8; 16]);
                }
                let _ = img_vhdx::region_table::compute_crc(b);
            }),
        },
        Target {
            corpus: "metadata",
            name: "metadata",
            cases: 128,
            run: Run::Section(|b| {
                if let Ok(table) = img_vhdx::metadata::MetadataTable::parse(b.to_vec()) {
                    let _ = table.unknown_required();
                    if let Some(item) = table.item_data(&[0u8; 16]) {
                        let _ = img_vhdx::metadata::FileParameters::parse(item);
                    }
                }
                let _ = img_vhdx::metadata::FileParameters::parse(b);
            }),
        },
        Target {
            corpus: "log",
            name: "log",
            cases: 128,
            run: Run::Section(|b| {
                // NOT an all-zero GUID: `collect_replay_chain`
                // returns an empty chain immediately for one, which is
                // how a cleanly-closed image says "nothing to replay".
                // Passing zeros would exercise one `if` and stop.
                let mut guid = [1u8; 16];
                let take = b.len().min(16);
                guid[..take].copy_from_slice(&b[..take]);
                if guid.iter().all(|x| *x == 0) {
                    guid[0] = 1;
                }
                let _ = img_vhdx::log::collect_replay_chain(b, &guid);
                let _ = img_vhdx::log::collect_replay_chain(b, &guid);
            }),
        },
    ]
}

// ---------------------------------------------------------------- corpus

fn corpus_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus")
}

/// Every seed of a corpus, by name, and the file that holds it.
fn seeds(corpus: &str) -> Vec<(String, PathBuf)> {
    let dir = corpus_root().join(corpus);
    let mut out: Vec<(String, PathBuf)> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("reading the corpus directory {}: {e}", dir.display()))
        .map(|entry| {
            let path = entry.expect("corpus directory entry").path();
            let name = path
                .file_name()
                .expect("seed file name")
                .to_string_lossy()
                .into_owned();
            (name, path)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The most a section seed may hold: it is one structure, and its cases
/// are copies of it in memory.
const SECTION_LIMIT: u64 = 64 << 10;

/// A section seed's bytes.
fn section(path: &Path) -> Vec<u8> {
    let len = file_len(path);
    assert!(
        len <= SECTION_LIMIT,
        "the section seed {} is {len} bytes, more than a structure's {SECTION_LIMIT}; \
         a whole image belongs in fuzz/corpus/image, opened from its file",
        path.display()
    );
    read_region(path, 0, len as usize)
}

/// An image seed, opened read-only from its file.
fn image(path: &Path) -> Arc<dyn BlockRead> {
    Arc::new(
        fs_core::FileDevice::open(path)
            .unwrap_or_else(|e| panic!("opening the seed {}: {e}", path.display())),
    )
}

// ---------------------------------------------------------------- mutation

/// xorshift64*. Small, deterministic, and not a dependency.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next() % bound as u64) as usize
        }
    }
}

/// One mutation of a real structure or a real image, preserving length.
///
/// Length is preserved because a device answers a read past its end
/// with `ShortRead` before any of this code is reached -- a hostile
/// image controls what is in a block, not how many bytes the device
/// hands back.
///
/// The `header` bias exists because an image is mostly file data: a
/// uniformly random offset in a 48 KiB image lands in somebody's text
/// file nine times out of ten, where nothing parses it. Half the
/// mutations are aimed at the first two blocks, which is where the
/// superblock, the inode table and the directory blocks are.
/// What a mutation changes: a section's bytes in memory, or an image on
/// disk with patches laid over it. The same mutations, drawn from the same
/// stream, either way.
trait Mutable {
    fn len(&self) -> usize;
    fn get(&self, at: usize, out: &mut [u8]);
    fn set(&mut self, at: usize, bytes: &[u8]);
}

impl Mutable for Vec<u8> {
    fn len(&self) -> usize {
        Vec::len(self)
    }

    fn get(&self, at: usize, out: &mut [u8]) {
        out.copy_from_slice(&self[at..at + out.len()]);
    }

    fn set(&mut self, at: usize, bytes: &[u8]) {
        self[at..at + bytes.len()].copy_from_slice(bytes);
    }
}

/// An image seed on disk with one case's mutations laid over it: only the
/// bytes the case changed are held.
struct Patched(Option<Overlay>);

impl Patched {
    fn over(seed: &Arc<dyn BlockRead>) -> Self {
        Patched(Some(Overlay::new(Arc::clone(seed))))
    }

    fn image(&self) -> &Overlay {
        self.0
            .as_ref()
            .expect("the overlay is only taken to patch it")
    }

    /// The mutated image as the reader opens it, read-only.
    fn device(self) -> Arc<dyn BlockDevice> {
        let image = self.0.expect("the overlay is only taken to patch it");
        Arc::new(ReadOnly(Arc::new(image)))
    }
}

impl Mutable for Patched {
    fn len(&self) -> usize {
        self.image().size_bytes() as usize
    }

    fn get(&self, at: usize, out: &mut [u8]) {
        self.image()
            .read_at(at as u64, out)
            .expect("the seed image reads back");
    }

    fn set(&mut self, at: usize, bytes: &[u8]) {
        let image = self
            .0
            .take()
            .expect("the overlay is only taken to patch it");
        self.0 = Some(image.patch(at as u64, bytes.to_vec()));
    }
}

fn mutate(out: &mut impl Mutable, rng: &mut Rng) {
    let len = out.len();
    if len == 0 {
        return;
    }
    let metadata_end = len.min(8192);
    let region = if rng.next() & 1 == 0 {
        metadata_end
    } else {
        len
    };

    match rng.below(5) {
        0 => {
            for _ in 0..=rng.below(8) {
                let at = rng.below(region);
                let mut byte = [0u8];
                out.get(at, &mut byte);
                byte[0] ^= 1u8 << rng.below(8);
                out.set(at, &byte);
            }
        }
        1 => {
            let at = rng.below(region);
            let run = 1 + rng.below(16.min(len - at));
            let fill = if rng.next() & 1 == 0 { 0x00 } else { 0xff };
            out.set(at, &[fill; 16][..run]);
        }
        2 => {
            let width = [2usize, 4, 8][rng.below(3)];
            if len >= width {
                let at = rng.below(region.saturating_sub(width) + 1) & !(width - 1);
                if at + width <= len {
                    let value: u64 = match rng.below(4) {
                        0 => 0,
                        1 => 1,
                        2 => u64::MAX,
                        _ => rng.next(),
                    };
                    // Little-endian: every multi-byte field in partition table is.
                    out.set(at, &value.to_le_bytes()[..width]);
                }
            }
        }
        3 => {
            if len >= 8 {
                let a = rng.below(region / 4) * 4;
                let b = rng.below(region / 4) * 4;
                if a + 4 <= len && b + 4 <= len {
                    let (mut x, mut y) = ([0u8; 4], [0u8; 4]);
                    out.get(a, &mut x);
                    out.get(b, &mut y);
                    out.set(a, &y);
                    out.set(b, &x);
                }
            }
        }
        _ => {
            if len >= 4 {
                let at = rng.below(region / 4) * 4;
                if at + 4 <= len {
                    let mut word = [0u8; 4];
                    out.get(at, &mut word);
                    let word = u32::from_le_bytes(word);
                    let delta = [1i64, -1, 2, -2, 255, -255][rng.below(6)];
                    let changed = (i64::from(word).wrapping_add(delta)) as u32;
                    out.set(at, &changed.to_le_bytes());
                }
            }
        }
    }
}

/// The case in flight, readable even if the lock was poisoned by the
/// panic we are trying to describe.
fn describe(current: &Arc<Mutex<String>>) -> String {
    match current.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

// ---------------------------------------------------------------- tests

#[test]
fn every_target_has_a_corpus() {
    for target in targets() {
        assert!(
            !seeds(target.corpus).is_empty(),
            "the target {} reads fuzz/corpus/{}, which holds no seeds -- a target with an \
             empty corpus runs no cases and would pass in silence. Rebuild it with \
             scripts/make-fuzz-corpus.sh",
            target.name,
            target.corpus,
        );
    }
}

/// The corpus is an oracle, not just fuel.
///
/// `qemu-io` wrote `A` at offset 0 and `B` at 512 KiB and left block 1
/// unallocated, so this crate must return exactly that.
///
/// It also keeps the seed from quietly becoming unopenable: a mutation
/// of an image that no longer opens is also unopenable, so the corpus
/// would still be sitting there testing nothing.
#[test]
fn the_corpus_reads_back_what_qemu_img_wrote() {
    // The pattern scripts/make-fuzz-corpus.sh writes.
    const FIRST_AT: u64 = 0;
    const SECOND_AT: u64 = 512 << 10;
    const RUN: usize = 8_000;
    const HOLE_AT: u64 = 1 << 20;

    let images = seeds("image");
    assert!(
        !images.is_empty(),
        "the image corpus is empty; there is nothing to open"
    );

    for (name, path) in images {
        // The seed's own file, read-only: the reader is given the image where
        // it is, as a caller's file would be.
        let dev: Arc<dyn BlockDevice> = Arc::new(ReadOnly(image(&path)));
        let reader = img_vhdx::VhdxReader::open_on_device(dev)
            .unwrap_or_else(|e| panic!("{name}: an image qemu-img wrote would not open: {e}"));

        let mut buf = vec![0u8; RUN];
        reader
            .read_at(FIRST_AT, &mut buf)
            .unwrap_or_else(|e| panic!("{name}: reading the first run: {e}"));
        assert!(
            buf.iter().all(|b| *b == b'A'),
            "{name}: the run at {FIRST_AT} is not the one qemu-io wrote"
        );

        reader
            .read_at(SECOND_AT, &mut buf)
            .unwrap_or_else(|e| panic!("{name}: reading the second run: {e}"));
        assert!(
            buf.iter().all(|b| *b == b'B'),
            "{name}: the run at {SECOND_AT} is not the one qemu-io wrote"
        );

        // The hole reads as zeros rather than as whatever was last in
        // that block, which is the property an unallocated BAT entry has
        // and the one a BAT indexing error breaks.
        let mut hole = vec![0xffu8; 4096];
        reader
            .read_at(HOLE_AT, &mut hole)
            .unwrap_or_else(|e| panic!("{name}: reading the hole: {e}"));
        assert!(
            hole.iter().all(|b| *b == 0),
            "{name}: the hole at {HOLE_AT} did not read as zeros"
        );
    }
}

#[test]
fn deterministic_mutations_of_real_images_are_survived() {
    let cases = Arc::new(AtomicUsize::new(0));
    let current = Arc::new(Mutex::new(String::from("(not started)")));
    let (done_tx, done_rx) = mpsc::channel();

    let hook_current = Arc::clone(&current);
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        eprintln!("\nfuzz gate: panicked at {}", describe(&hook_current));
        previous_hook(info);
    }));

    let worker_cases = Arc::clone(&cases);
    let worker_current = Arc::clone(&current);
    let worker = std::thread::spawn(move || {
        for target in targets() {
            for (seed_name, path) in seeds(target.corpus) {
                // A section is read once and copied per case; an image is
                // opened once and patched per case.
                let bytes = matches!(target.run, Run::Section(_)).then(|| section(&path));
                let seed = matches!(target.run, Run::Image(_)).then(|| image(&path));
                for start in 0..SEEDS {
                    let mut rng = Rng::new(start);
                    for case in 0..target.cases {
                        *worker_current.lock().expect("progress lock") =
                            format!("{} / {seed_name} / seed {start} / case {case}", target.name);
                        match (&target.run, &bytes, &seed) {
                            (Run::Section(run), Some(bytes), _) => {
                                let mut mutated = bytes.clone();
                                mutate(&mut mutated, &mut rng);
                                run(&mutated);
                            }
                            (Run::Image(run), _, Some(seed)) => {
                                let mut mutated = Patched::over(seed);
                                mutate(&mut mutated, &mut rng);
                                run(mutated.device());
                            }
                            _ => unreachable!("each run has its seed"),
                        }
                        worker_cases.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        let _ = done_tx.send(());
    });

    // A timeout means the worker is still running: a hang. A disconnect
    // means it panicked, and the panic is what is worth reporting.
    match done_rx.recv_timeout(DEADLINE) {
        Ok(()) => {}
        Err(mpsc::RecvTimeoutError::Disconnected) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Written to the process's stderr rather than through
            // `eprintln!`, which the harness captures into a buffer it
            // only prints when a test finishes -- and exiting here means
            // it never finishes.
            let _ = writeln!(
                std::io::stderr(),
                "\nhung: no progress for {:?} at {}\n\
                 A decoder did not return. A log chain whose entries point back at one \
                 another looks exactly like this.",
                DEADLINE,
                describe(&current),
            );
            let _ = std::io::stderr().flush();
            std::process::exit(1);
        }
    }

    let outcome = worker.join();
    let _ = std::panic::take_hook();
    if outcome.is_err() {
        panic!("a decoder panicked at {}", describe(&current));
    }

    let total = cases.load(Ordering::Relaxed);
    assert!(
        total >= CASE_FLOOR,
        "only {total} mutated cases ran, below the floor of {CASE_FLOOR} -- the target \
         list or the corpus has collapsed, and a suite that runs nothing passes quickly",
    );
    eprintln!("{total} mutated cases");
}

#[test]
fn the_gate_covers_every_explorer_target() {
    // The two tiers drift apart the moment somebody adds a cargo-fuzz
    // target and forgets that nothing gates it on the stable toolchain.
    let manifest =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/Cargo.toml"))
            .expect("reading fuzz/Cargo.toml");

    let explorer: Vec<String> = manifest
        .lines()
        .filter_map(|line| line.strip_prefix("name = \""))
        .filter_map(|rest| rest.strip_suffix('"'))
        .map(str::to_owned)
        .skip(1) // the package name is the first `name =` in the file
        .collect();

    assert!(
        !explorer.is_empty(),
        "fuzz/Cargo.toml declares no [[bin]] targets",
    );

    let gated: Vec<&str> = targets().iter().map(|t| t.name).collect();
    for name in &explorer {
        assert!(
            gated.contains(&name.as_str()),
            "fuzz/fuzz_targets/{name}.rs has no counterpart in this suite, so nothing \
             replays its corpus on the stable toolchain and anything it finds would only \
             stay fixed for as long as somebody keeps running the fuzzer by hand",
        );
    }
}

// ---------------------------------------------------------------------------
// The fuzz crate is for THIS crate, which means the same core (qcow2#118)
// ---------------------------------------------------------------------------

/// `fuzz/Cargo.toml` AND `Cargo.toml` NAME ONE VERSION OF `rust-fs-core`.
///
/// The fuzz crate is a separate package with its own manifest and lockfile, so
/// nothing about bumping the parent's dependency points at the child's. Across
/// the four image crates the two had drifted in four different ways — the
/// parent at `0.2.13` and the children at `0.2.10` or `0.2.12` — while every
/// `fuzz.yml` already checked core out at `v0.2.13`.
///
/// It was green the whole time, which is the problem: `version = "0.2.10"` is
/// a caret requirement that `0.2.13` satisfies, the `path` source is what
/// cargo really uses, and `cargo fuzz run` is not passed `--locked`, so the
/// stale lockfile is rewritten in place. The day core reaches `0.3.0` the
/// parent resolves and the fuzz crate does not, and the failure surfaces in a
/// nightly cron naming a version requirement rather than the bump behind it.
///
/// A CONSTRAINT, NOT A LOCKFILE ENTRY. What is compared is the `version` field
/// in the two manifests; the lockfiles follow from them, and `fuzz/Cargo.lock`
/// is rewritten by any `cargo fuzz` invocation anyway.
#[test]
fn the_fuzz_crate_requires_the_same_core_as_this_one() {
    fn core_requirement(manifest: &str, what: &str) -> String {
        let table: toml::Table = std::fs::read_to_string(manifest)
            .unwrap_or_else(|e| panic!("read {manifest}: {e}"))
            .parse()
            .unwrap_or_else(|e| panic!("{manifest} parses as TOML: {e}"));
        let dependencies = table
            .get("dependencies")
            .and_then(toml::Value::as_table)
            .unwrap_or_else(|| panic!("{what} has no [dependencies]"));
        let entry = dependencies
            .get("rust-fs-core")
            .unwrap_or_else(|| panic!("{what} does not depend on rust-fs-core"));
        entry
            .get("version")
            .and_then(toml::Value::as_str)
            .unwrap_or_else(|| {
                panic!(
                    "{what}'s rust-fs-core entry has no `version` field. A bare \
                     `path` dependency passes every check in this file while \
                     saying nothing about which core it is for."
                )
            })
            .to_owned()
    }

    let root = env!("CARGO_MANIFEST_DIR");
    let parent = core_requirement(&format!("{root}/Cargo.toml"), "Cargo.toml");
    let fuzz = core_requirement(&format!("{root}/fuzz/Cargo.toml"), "fuzz/Cargo.toml");

    assert_eq!(
        fuzz, parent,
        "fuzz/Cargo.toml requires rust-fs-core {fuzz:?} and Cargo.toml requires \
         {parent:?}. Caret matching hides this until core's minor moves, and \
         then it fails inside a nightly cron rather than in a pull request. \
         Move both together, and refresh fuzz/Cargo.lock."
    );
}
