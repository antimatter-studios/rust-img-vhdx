#!/usr/bin/env bash
# Disk images stay on disk: no test holds a whole image in memory.
#
# Using memory is fine; holding a whole image, or a copy of it, after its use
# ends is waste, and libtest multiplies it by every test running at once. A
# 64 MiB fixture read whole for a before-and-after comparison is 128 MiB of
# the test process's own memory; on disk the same bytes are the page cache's,
# which the kernel gives back. So the tests read and patch image files where
# they are, a structure at a time (tests/common/on_disk.rs), keep volumes in
# files (fs_core::test_support::FileVolume), and give the salvage conformance
# set sources rather than Vec images (SourceDriver, run_sources).
#
# This refuses the three ways a whole image comes back:
#
#   1. A whole-file read in tests/: `fs::read(` or `.read_to_end(`.
#   2. A block device over a Vec: a type that implements `BlockRead` and
#      keeps its bytes in a `Vec<u8>`, bare or behind a lock. Anywhere,
#      src/ and fuzz/ included.
#   3. The salvage conformance set's Vec form: `impl Driver for` or
#      `Damaged::new(`.
#
# A buffer small enough to model one structure may stay in memory, and says
# why: a comment holding "in memory on purpose:" on the line itself or the
# line above it excuses that line.
#
#   bash tests/scripts/test-disk-images-on-disk.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

fail() { echo "FAIL  $*" >&2; exit 1; }

# Every line of the tracked Rust files under <root> (a git work tree) that
# brings a whole image into memory, as `path:line: why`.
scan() {
    git -C "$1" ls-files -z -- '*.rs' | (cd "$1" && xargs -0 perl -e '
        use strict;
        use warnings;
        my $mark = qr/in memory on purpose:/;
        for my $file (@ARGV) {
            open my $fh, "<", $file or die "$file: $!";
            my @l = <$fh>;
            close $fh;
            my $excused = sub {
                my $i = shift;
                return $l[$i] =~ $mark || ($i > 0 && $l[$i - 1] =~ $mark);
            };
            my %reads;
            for (@l) {
                $reads{$1} = 1
                    if /\bimpl(?:<[^>]*>)?\s+(?:fs_core::)?BlockRead\s+for\s+(\w+)/;
            }
            for my $i (0 .. $#l) {
                my $line = $l[$i];
                my $at = "$file:" . ($i + 1) . ":";
                next if $excused->($i);
                if ($file =~ m{^tests/} && $line =~ /\bfs::read\(|\.read_to_end\(/) {
                    print "$at a whole-file read; read the structure (read_region) or compare a mebibyte at a time (same_bytes)\n";
                }
                if ($line =~ /\bimpl\s+Driver\s+for\b|\bDamaged::new\(/) {
                    print "$at the salvage conformance set over Vec images; use SourceDriver and run_sources\n";
                }
                if ($line =~ /\bstruct\s+(\w+)/ && $reads{$1}) {
                    my ($body, $j) = ($line, $i);
                    if ($line =~ /\{\s*$/) {
                        while ($j < $#l && $l[$j] !~ /^\s*\}/) {
                            $j++;
                            $body .= $l[$j];
                        }
                    }
                    if ($body =~ /(?:\(|:)\s*(?:pub\s+)?(?:(?:std::sync::)?(?:Mutex|RwLock)<)?Vec<u8>/) {
                        print "$at a block device over a Vec; keep the image in a file (FileVolume)\n";
                    }
                }
            }
        }
    ')
}

mkdir -p "$REPO/tmp"
SANDBOX="$(mktemp -d "$REPO/tmp/disk-images-on-disk.XXXXXX")"
trap 'rm -rf "$SANDBOX"' EXIT HUP INT TERM

# --- 1. The scan recognises everything it refuses, and nothing else. ------
#
# Without this a pattern that matched nothing -- a typo, a perl that reads
# the expression differently -- would pass the real tree having checked
# nothing.
git -C "$SANDBOX" init -q
mkdir -p "$SANDBOX/tests" "$SANDBOX/src" "$SANDBOX/fuzz"
cat > "$SANDBOX/tests/reads.rs" <<'EOF'
fn whole() {
    let before = std::fs::read(&path).unwrap();
    f.read_to_end(&mut all).unwrap();
    let text = std::fs::read_to_string(&yml).unwrap();
    for e in std::fs::read_dir(&dir).unwrap() {}
    // in memory on purpose: a 4 KiB seed.
    let seed = std::fs::read(&small).unwrap();
}
EOF
cat > "$SANDBOX/tests/devices.rs" <<'EOF'
struct Memory {
    bytes: Vec<u8>,
    unreadable: Option<Extent>,
}
impl BlockRead for Memory {}
struct Mem(std::sync::Mutex<Vec<u8>>);
impl fs_core::BlockRead for Mem {}
struct Recording {
    inner: FileDevice,
    reads: Mutex<Vec<(u64, usize)>>,
}
impl BlockRead for Recording {}
struct NotADevice(Vec<u8>);
struct Vhdx;
impl Driver for Vhdx {}
fn cases() { Damaged::new("x", image, evidence); }
EOF
cat > "$SANDBOX/src/lib.rs" <<'EOF'
struct Grow {
    bytes: std::sync::Mutex<Vec<u8>>,
}
impl fs_core::BlockRead for Grow {}
fn production() { std::fs::read(&config).unwrap(); }
EOF
cat > "$SANDBOX/fuzz/walk.rs" <<'EOF'
// in memory on purpose: libFuzzer hands its input over as bytes.
pub struct Bytes(pub Vec<u8>);
impl BlockRead for Bytes {}
pub struct Copied(pub Vec<u8>);
impl BlockRead for Copied {}
EOF
git -C "$SANDBOX" add tests src fuzz

found="$(scan "$SANDBOX")"
expect=(
    "tests/reads.rs:2: a whole-file read"
    "tests/reads.rs:3: a whole-file read"
    "tests/devices.rs:1: a block device over a Vec"
    "tests/devices.rs:6: a block device over a Vec"
    "tests/devices.rs:15: the salvage conformance set"
    "tests/devices.rs:16: the salvage conformance set"
    "src/lib.rs:1: a block device over a Vec"
    "fuzz/walk.rs:4: a block device over a Vec"
)
for e in "${expect[@]}"; do
    grep -qF "$e" <<<"$found" || fail "the scan missed $e:"$'\n'"$found"
done
count="$(grep -c . <<<"$found")"
[[ "$count" -eq ${#expect[@]} ]] ||
    fail "the scan found $count lines, expected ${#expect[@]}:"$'\n'"$found"

# --- 2. The repository holds no whole image in memory. --------------------
found="$(scan "$REPO")"
if [[ -n "$found" ]]; then
    echo "FAIL  these hold a whole disk image in memory; keep it on disk:" >&2
    printf '%s\n' "$found" >&2
    exit 1
fi

echo "PASS  no test holds a disk image in memory"
