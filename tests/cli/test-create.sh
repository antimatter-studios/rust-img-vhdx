# `img.vhdx <image> create <size>` creates an empty dynamic VHDX for a
# positive sector-aligned virtual size, and the newest qemu-img on PATH
# reads, checks and converts the image it wrote.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1

check "create 8M exits 0" img.vhdx new.vhdx create 8M
check "create made the image" test -f new.vhdx

qemu-img info -f vhdx --output=json new.vhdx >qemu.json
jq_check "qemu sees vhdx" '.format == "vhdx"' qemu.json
jq_check "qemu sees the virtual size" '."virtual-size" == 8388608' qemu.json
jq_check "qemu sees 1 MiB blocks" '."cluster-size" == 1048576' qemu.json
jq_check "qemu sees a clean image" '."dirty-flag" == false' qemu.json

qemu-img check -f vhdx new.vhdx >check.txt
check "qemu-img check exits 0" test $? -eq 0
check "qemu-img check reports no errors" grep -q 'No errors were found' check.txt

check "qemu-img convert reads the image" \
    qemu-img convert -f vhdx -O raw new.vhdx new.raw
head -c 8388608 /dev/zero >zeros.raw
same "the empty disk converted to 8 MiB of zeros" new.raw zeros.raw

# The library opens the new image through the installed tool, and info
# agrees with qemu-img info.
img.vhdx new.vhdx info >info.json
check "info exits 0" test $? -eq 0
jq_check "info format is vhdx" '.format == "vhdx"' info.json
jq_check "info virtual_size matches qemu-img" \
    --slurpfile q qemu.json '.virtual_size == $q[0]."virtual-size"' info.json
jq_check "info block_size matches qemu-img" \
    --slurpfile q qemu.json '.block_size == $q[0]."cluster-size"' info.json
jq_check "info dirty matches qemu-img" \
    --slurpfile q qemu.json '.dirty == $q[0]."dirty-flag"' info.json
jq_check "info logical sector is 512" '.vhdx.logical_sector_size == 512' info.json
jq_check "info physical sector is 512" '.vhdx.physical_sector_size == 512' info.json

# Existing files are refused rather than clobbered.
cp new.vhdx existing.vhdx
cp existing.vhdx existing.before
expect_error "create refuses an existing image" 1 img.vhdx existing.vhdx create 8M
same "the refused create left the existing image alone" existing.vhdx existing.before

printf 'keep me' >plain.txt
expect_error "create refuses an existing file" 1 img.vhdx plain.txt create 8M
check "the refused create left the existing file alone" \
    test "$(cat plain.txt)" = "keep me"

# Zero and non-sector-multiple sizes are refused, and leave no file.
expect_error "create refuses a zero size" 1 img.vhdx zero.vhdx create 0
check "the zero size made no file" test ! -e zero.vhdx
expect_error "create refuses a non-sector-multiple size" 1 img.vhdx odd.vhdx create 1000
check "the misaligned size made no file" test ! -e odd.vhdx

# The format's maximum virtual size is 64 TiB; qemu-img refuses anything
# larger, and so does the creator rather than writing it.
expect_error "create refuses a size above 64 TiB" 1 img.vhdx too-big.vhdx create 65T
check "the size above 64 TiB made no file" test ! -e too-big.vhdx

finish
