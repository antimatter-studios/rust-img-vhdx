# `img.vhdx <image> set <KEY> <VALUE>` changes mutable VHDX metadata,
# reflects it through info/get, keeps qemu-img and guest data intact, and
# refuses unknown, malformed and immutable settings without touching the
# image.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1

# -- virtual_size goes through resize and keeps guest data.
img.vhdx size.vhdx create 8M
qemu-io -f vhdx -c "write -P 0x5a 4096 8192" size.vhdx >/dev/null
qemu-img convert -f vhdx -O raw size.vhdx size.before.raw
check "set virtual_size exits 0" img.vhdx size.vhdx set virtual_size 16M
img.vhdx size.vhdx info >size.info.json
jq_check "info reports the new virtual size" '.virtual_size == 16777216' size.info.json
img.vhdx size.vhdx get virtual_size --text >size.size.txt
check "get --text reports the new virtual size" test "$(cat size.size.txt)" = "16777216"
qemu-img info -f vhdx --output=json size.vhdx >size.qemu.json
jq_check "qemu sees the new virtual size" '."virtual-size" == 16777216' size.qemu.json
qemu-img check -f vhdx size.vhdx >size.check 2>&1
check "qemu-img check exits 0 after set virtual_size" test $? -eq 0
qemu-img convert -f vhdx -O raw size.vhdx size.raw
head -c 8388608 size.raw >size.head.raw
same "set virtual_size left guest data unchanged" size.head.raw size.before.raw

# -- physical_sector_size updates the metadata item and survives info/get.
check "set physical_sector_size exits 0" \
    img.vhdx size.vhdx set vhdx.physical_sector_size 4096
img.vhdx size.vhdx info >phys.info.json
jq_check "info reports the new physical sector size" \
    '.vhdx.physical_sector_size == 4096' phys.info.json
img.vhdx size.vhdx get vhdx.physical_sector_size --text >phys.size.txt
check "get --text reports the new physical sector size" test "$(cat phys.size.txt)" = "4096"
qemu-img check -f vhdx size.vhdx >phys.check 2>&1
check "qemu-img check exits 0 after set physical_sector_size" test $? -eq 0
qemu-img info -f vhdx --output=json size.vhdx >phys.qemu.json
jq_check "qemu still sees the virtual size" '."virtual-size" == 16777216' phys.qemu.json
qemu-img convert -f vhdx -O raw size.vhdx phys.raw
head -c 8388608 phys.raw >phys.head.raw
same "set physical_sector_size left guest data unchanged" phys.head.raw size.before.raw

# -- --text is accepted and does not change the value.
check "set --text exits 0" img.vhdx size.vhdx set virtual_size 20M --text
img.vhdx size.vhdx info >text.info.json
jq_check "set --text updated the virtual size" '.virtual_size == 20971520' text.info.json

# -- refusals leave the image byte-for-byte unchanged.
img.vhdx refuse.vhdx create 8M
img.vhdx refuse.vhdx write --offset $((5 * 1048576)) <<<"allocated tail" >/dev/null
# Replay the pending log with qemu-img so a refused set sees a clean image.
qemu-img check -f vhdx -r all refuse.vhdx >/dev/null 2>&1
cp refuse.vhdx refuse.before

expect_error "set refuses an unknown key" 2 \
    img.vhdx refuse.vhdx set no_such_key 4096
same "unknown key left the image alone" refuse.vhdx refuse.before
expect_error "set refuses a malformed virtual_size" 2 \
    img.vhdx refuse.vhdx set virtual_size nonsense
same "malformed virtual_size left the image alone" refuse.vhdx refuse.before
expect_error "set refuses a malformed physical sector size" 2 \
    img.vhdx refuse.vhdx set vhdx.physical_sector_size nonsense
same "malformed physical sector size left the image alone" refuse.vhdx refuse.before
expect_error "set refuses a bad physical sector size" 1 \
    img.vhdx refuse.vhdx set vhdx.physical_sector_size 1000
same "bad physical sector size left the image alone" refuse.vhdx refuse.before
expect_error "set refuses immutable block_size" 1 \
    img.vhdx refuse.vhdx set block_size 2M
same "immutable block_size left the image alone" refuse.vhdx refuse.before
expect_error "set refuses immutable logical sector size" 1 \
    img.vhdx refuse.vhdx set vhdx.logical_sector_size 512
same "immutable logical sector size left the image alone" refuse.vhdx refuse.before
expect_error "set refuses format" 1 img.vhdx refuse.vhdx set format raw
same "immutable format left the image alone" refuse.vhdx refuse.before
expect_error "set refuses a virtual_size above 64 TiB" 1 \
    img.vhdx refuse.vhdx set virtual_size 65T
same "above-64-TiB virtual_size left the image alone" refuse.vhdx refuse.before
expect_error "set refuses a shrink that cuts allocated data" 1 \
    img.vhdx refuse.vhdx set virtual_size 4M
same "refused shrink left the image alone" refuse.vhdx refuse.before
qemu-img check -f vhdx refuse.vhdx >refuse.check 2>&1
check "qemu-img check passes after refused sets" test $? -eq 0

# -- a read-only image file is refused, not changed behind its mode.
cp refuse.before locked.vhdx
chmod 0444 locked.vhdx
cp locked.vhdx locked.before
expect_error "set refuses a read-only image" 1 \
    img.vhdx locked.vhdx set virtual_size 16M
same "the read-only image is as it was" locked.vhdx locked.before
chmod 0644 locked.vhdx

finish
