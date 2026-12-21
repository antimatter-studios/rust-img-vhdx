# Every core verb is implemented now: create, resize and set. This file
# stays so the unsupported-verb suite keeps its place, and checks that no
# implemented verb reports `not implemented`.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1
qemu-img create -q -f vhdx disk.vhdx 8M

check "info works on a qemu image" img.vhdx disk.vhdx info
check "set is not reported as not implemented" \
    sh -c '! img.vhdx disk.vhdx set virtual_size 16M 2>&1 | grep -q "not implemented"'

finish
