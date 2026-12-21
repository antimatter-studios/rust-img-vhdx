# `img.vhdx <image> resize SIZE` grows and shrinks a dynamic image,
# updates info, and leaves qemu-img able to check and read it.
source "$(dirname "$0")/lib.sh"

cd "$SANDBOX" || exit 1
MiB=1048576

# Grow an image with data in its old tail; the old bytes stay and the new
# tail reads as zeros.
img.vhdx grow.vhdx create 8M
qemu-io -f vhdx -c "write -P 0x5a 4096 8192" grow.vhdx >/dev/null
qemu-img convert -f vhdx -O raw grow.vhdx grow.before.raw
img.vhdx grow.vhdx resize 16M
check "grow exits 0" test $? -eq 0
img.vhdx grow.vhdx info >grow.info.json
jq_check "grow reports the new virtual size" '.virtual_size == 16777216' grow.info.json
qemu-img info -f vhdx --output=json grow.vhdx >grow.qemu.json
jq_check "qemu sees the grown virtual size" '."virtual-size" == 16777216' grow.qemu.json
qemu-img check -f vhdx grow.vhdx >grow.check 2>&1
check "qemu-img check exits 0 after grow" test $? -eq 0
qemu-img convert -f vhdx -O raw grow.vhdx grow.raw
head -c 8388608 grow.raw >grow.head.raw
same "grow left the old bytes unchanged" grow.head.raw grow.before.raw
tail -c 8388608 grow.raw >grow.tail.raw
head -c 8388608 /dev/zero >zeros8.raw
same "the grown tail is zeros" grow.tail.raw zeros8.raw

# --text is accepted by resize too.
img.vhdx grow.vhdx resize 20M --text
check "resize --text exits 0" test $? -eq 0
img.vhdx grow.vhdx info >grow.text.json
jq_check "the --text resize updated the size" '.virtual_size == 20971520' grow.text.json

# Shrink an image whose tail is unallocated, checking our info and qemu.
img.vhdx shrink.vhdx create 16M
img.vhdx shrink.vhdx write --offset 4096 <<<"hello" >/dev/null
img.vhdx shrink.vhdx resize 8M
check "shrink exits 0" test $? -eq 0
img.vhdx shrink.vhdx info >shrink.info.json
jq_check "shrink reports the new virtual size" '.virtual_size == 8388608' shrink.info.json
img.vhdx shrink.vhdx get virtual_size --text >shrink.size.txt
check "get virtual_size --text reports the shrunk size" test "$(cat shrink.size.txt)" = "8388608"
qemu-img info -f vhdx --output=json shrink.vhdx >shrink.qemu.json
jq_check "qemu sees the shrunk virtual size" '."virtual-size" == 8388608' shrink.qemu.json
qemu-img check -f vhdx shrink.vhdx >shrink.check 2>&1
check "qemu-img check exits 0 after shrink" test $? -eq 0
qemu-img convert -f vhdx -O raw shrink.vhdx shrink.raw
check "qemu convert made the shrunk raw image" test -f shrink.raw
check "qemu reads 8 MiB after shrink" test "$(wc -c <shrink.raw)" -eq 8388608
check "the remaining data survived shrink" \
    test "$(dd if=shrink.raw bs=1 skip=4096 count=5 2>/dev/null)" = "hello"

# A shrink that would cut off allocated data is refused, and leaves the
# image byte-for-byte unchanged.
img.vhdx refuse.vhdx create 8M
img.vhdx refuse.vhdx write --offset $((5 * MiB)) <<<"tail data" >/dev/null
# Let qemu-img replay the pending log, so the refused shrink is tried on
# an image with no dirty log to replay before the refusal.
qemu-img check -f vhdx -r all refuse.vhdx >/dev/null 2>&1
cp refuse.vhdx refuse.before
expect_error "shrink refuses allocated data" 1 img.vhdx refuse.vhdx resize 4M
same "the refused shrink left the image alone" refuse.vhdx refuse.before
qemu-img check -f vhdx refuse.vhdx >refuse.check 2>&1
check "qemu-img check still passes after the refused shrink" test $? -eq 0

# Zero, non-512-byte-aligned and above-64-TiB sizes are refused without
# modifying the image.
cp shrink.vhdx bad.before
expect_error "resize refuses zero" 1 img.vhdx shrink.vhdx resize 0
same "zero left the image alone" shrink.vhdx bad.before
expect_error "resize refuses 1000" 1 img.vhdx shrink.vhdx resize 1000
same "misaligned left the image alone" shrink.vhdx bad.before
expect_error "resize refuses above 64 TiB" 1 img.vhdx shrink.vhdx resize 65T
same "above 64 TiB left the image alone" shrink.vhdx bad.before

# A read-only image file is refused, not resized behind its mode.
cp shrink.vhdx locked.vhdx
chmod 0444 locked.vhdx
cp locked.vhdx locked.before
expect_error "resize refuses a read-only image" 1 img.vhdx locked.vhdx resize 16M
same "the read-only image is as it was" locked.vhdx locked.before
chmod 0644 locked.vhdx

finish
