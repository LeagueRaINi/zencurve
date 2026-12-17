#!/bin/bash
# Updates a zencurve disk (USB stick or SSD) in place to a new image and KEEPS its data
# partition, zencurve-data: sessions and results, paired devices, the stock-check proof,
# the downloaded stress tools and the journal stay; the ESP and the root are replaced.
# Flashing tools (Rufus, Etcher, dd) erase the whole disk instead.
#
# The image is written to the start of the disk and read back; then the partition table is
# rebuilt from the new image's partitions plus the data partition's entry exactly as it
# was (sectors, type, PARTUUID, name, attributes) and the disk's last usable sector, so at
# the next boot systemd-repart finds the data partition and neither creates nor formats
# one. Before anything is written, the old partition table is saved to the current
# directory. The image's own partitions are replaced with what the image holds, the visible
# zencurve-exchange partition included (its tool archives and readable copies are gone;
# zencurved writes the copies again). Run as root, on a Linux system that does not run from
# that disk:
#   update.sh --device /dev/sdX zencurve-<version>.img <sha256 of the .img>
set -euo pipefail
LABEL=zencurve-data
die() { echo "UPDATE: $*" >&2; exit 1; }
usage() {
    echo "usage: update.sh --device /dev/sdX zencurve-<version>.img <sha256 of the .img>" >&2
    exit 2
}
flash="flash the image instead (README.md, Flashing), which erases the whole disk"

dev=
while [ $# -gt 0 ]; do
    case $1 in
        --device) [ $# -ge 2 ] || usage; dev=$2; shift 2 ;;
        --device=*) dev=${1#--device=}; shift ;;
        --) shift; break ;;
        -*) usage ;;
        *) break ;;
    esac
done
[ -n "$dev" ] && [ $# -eq 2 ] || usage
img=$1
want=$(tr A-F a-f <<<"$2")

[ "$(id -u)" = 0 ] || die "run as root"
for t in sfdisk blkid lsblk findmnt blockdev e2fsck sha256sum dd; do
    command -v "$t" >/dev/null || die "$t not found (util-linux, e2fsprogs and coreutils are needed)"
done
[ -f "$img" ] || die "no image at $img"
size=$(stat -c %s "$img")
have=$(sha256sum "$img" | cut -d' ' -f1)
[ "$have" = "$want" ] || die "image sha256 is $have, expected $want"
echo "image: $img ($size bytes)"

[ -b "$dev" ] || die "$dev is not a block device"
dev=$(readlink -f "$dev")
case $(lsblk -dno TYPE "$dev") in
    disk | loop) ;;
    *) die "$dev is not a whole disk: give the disk (/dev/sdX, /dev/nvme0n1), not a partition" ;;
esac
# The disks under the running system's / (through partitions, LVM, RAID, encryption).
root_dev=$(findmnt -no SOURCE / | sed 's/\[.*//')
[ -b "$root_dev" ] ||
    root_dev=$(lsblk -nlpo NAME,MAJ:MIN | awk -v m="$(findmnt -no MAJ:MIN /)" '$2 == m { print $1 }')
if [ -n "$root_dev" ] && lsblk -nslpo NAME "$root_dev" | grep -qxF "$dev"; then
    die "$dev holds the running system's root file system: run this from another system"
fi
if lsblk -nlo MOUNTPOINT "$dev" | grep -q .; then
    die "$dev has a partition in use: $(lsblk -nlpo NAME,MOUNTPOINT "$dev" | awk 'NF > 1' | tr -s ' ' | paste -sd ,) (unmount it first)"
fi
echo "target: $dev"

ss=$(blockdev --getss "$dev")
[ "$ss" = 512 ] || die "$dev has $ss-byte sectors; the image is made for 512-byte sectors"
old=$(sfdisk -d "$dev" 2>/dev/null) || die "$dev has no partition table: not a zencurve disk; $flash"
grep -qx 'label: gpt' <<<"$old" || die "$dev has no GPT: not a zencurve disk; $flash"
data_line=$(grep -E " : start=.*name=\"$LABEL\"" <<<"$old") ||
    die "no $LABEL partition on $dev: not a zencurve disk, or one that has never booted; $flash"
[ "$(wc -l <<<"$data_line")" -eq 1 ] || die "more than one $LABEL partition on $dev"
part=${data_line%% *}
[ -b "$part" ] || die "$part does not exist: let the kernel read the partition table (blockdev --rereadpt $dev)"
old_last_lba=$(sed -n 's/^last-lba: *//p' <<<"$old")
data_start=$(sed -E 's/.*start= *([0-9]+).*/\1/' <<<"$data_line")
data_uuid=$(sed -E 's/.*uuid=([0-9A-Fa-f-]+).*/\1/' <<<"$data_line")
[ "$(blkid -p -o value -s TYPE "$part")" = ext4 ] || die "$part holds no ext4 file system; $flash"
fs_uuid=$(blkid -p -o value -s UUID "$part")
echo "keeping: $data_line"
echo "disk last usable sector $old_last_lba, data file system $fs_uuid"
e2fsck -fn "$part" >/dev/null 2>&1 || die "$part does not check clean (e2fsck -fn): not updating over it"

# The image, and every partition in it, must end before the data partition starts.
[ $(( (size + 511) / 512 )) -le "$data_start" ] || die "the image ($size bytes) reaches the data partition at sector $data_start"
new=$(sfdisk -d "$img")
new_end=$(grep -E ' : start=' <<<"$new" |
    sed -E 's/.*start= *([0-9]+), size= *([0-9]+).*/\1 \2/' | awk '{e=$1+$2; if (e>m) m=e} END {print m+0}')
[ "$new_end" -gt 0 ] && [ "$new_end" -le "$data_start" ] || die "the image's partitions end at sector $new_end, past the data partition at $data_start"
# The image's first MiB is only its protective MBR, its partition table and zeros: skipping
# it keeps the disk's old table (with the data partition) valid until sfdisk replaces it.
new_first=$(sed -n 's/^first-lba: *//p' <<<"$new")
[ "$new_first" = 2048 ] || die "the image's first usable sector is $new_first, not 2048"
# Every other partition carries the name of one of the image's: their entries are replaced,
# so a partition of anything else would be dropped from the table.
names=$(grep -E ' : start=' <<<"$new" | sed -nE 's/.*name="([^"]*)".*/\1/p')
while IFS= read -r line; do
    [ "$line" = "$data_line" ] && continue
    name=$(sed -nE 's/.*name="([^"]*)".*/\1/p' <<<"$line")
    grep -qxF -- "$name" <<<"$names" ||
        die "partition ${line%% *} (\"$name\") is not zencurve's: not updating, its entry would be dropped"
done < <(grep -E ' : start=' <<<"$old")
# The data entry takes the slot after the image's partitions: its old slot may be one of
# theirs now (the exchange partition took slot 3); only the slot changes, not the entry.
partname() { case $dev in *[0-9]) echo "${dev}p$1" ;; *) echo "$dev$1" ;; esac; }
partnum() { sed -E 's#^[^ ]*[^0-9 ]([0-9]+) :.*#\1#'; }
data_part=$(partname $(( $(grep -E ' : start=' <<<"$new" | partnum | sort -n | tail -n 1) + 1 )))
echo "the data partition stays where it is, as $data_part"

saved=$PWD/zencurve-$(basename "$dev")-table-$(date +%Y%m%d-%H%M%S).sfdisk
printf '%s\n' "$old" >"$saved" || die "cannot save the partition table to $saved: run this from a writable directory"
echo "old partition table saved to $saved (restore: sfdisk $dev < $saved)"

echo "writing (from 1 MiB on)"
dd if="$img" of="$dev" bs=1M skip=1 seek=1 oflag=direct conv=fsync status=progress
sync
echo "reading back (from 1 MiB on)"
want_tail=$(tail -c +1048577 "$img" | sha256sum | cut -d' ' -f1)
got=$(head -c "$size" "$dev" | tail -c +1048577 | sha256sum | cut -d' ' -f1)
[ "$got" = "$want_tail" ] || die "read-back sha256 of the image after its first MiB is $got, expected $want_tail (the old table is in $saved)"

# New table: the image's header and partitions, the disk's last usable sector, the data entry.
table=$(mktemp)
trap 'rm -f "$table"' EXIT
{
    grep -vE '^(device|last-lba):' <<<"$new" | grep -vE ' : start=' | sed '/^$/d'
    echo "last-lba: $old_last_lba"
    echo
    while IFS= read -r line; do
        echo "$(partname "$(partnum <<<"$line")") :${line#* :}"
    done < <(grep -E ' : start=' <<<"$new")
    echo "$data_part :${data_line#* :}"
} >"$table"
cat "$table"
sfdisk --no-reread --no-tell-kernel --wipe never --wipe-partitions never -q "$dev" <"$table"
sync
blockdev --rereadpt "$dev" 2>/dev/null || partx -u "$dev" 2>/dev/null || true
sleep 1

[ -b "$data_part" ] || die "$data_part does not appear after the update"
[ "$(blkid -p -o value -s PART_ENTRY_UUID "$data_part" | tr a-f A-F)" = "$(tr a-f A-F <<<"$data_uuid")" ] || die "the data entry does not read back"
[ "$(blkid -p -o value -s UUID "$data_part")" = "$fs_uuid" ] || die "the data file system is not where it was"
e2fsck -fn "$data_part" >/dev/null 2>&1 || die "$data_part does not check clean after the update"
# The image's partitions match the image byte for byte.
for n in $(grep -E ' : start=' <<<"$new" | partnum); do
    line=$(grep -E "[^0-9]$n : start=" <<<"$new")
    s=$(sed -E 's/.*start= *([0-9]+).*/\1/' <<<"$line")
    z=$(sed -E 's/.*size= *([0-9]+).*/\1/' <<<"$line")
    a=$(dd if="$img" bs=512 skip="$s" count="$z" status=none | sha256sum | cut -d' ' -f1)
    b=$(dd if="$dev" bs=512 skip="$s" count="$z" status=none | sha256sum | cut -d' ' -f1)
    [ "$a" = "$b" ] || die "partition $n differs from the image"
done
sfdisk --verify "$dev"
sfdisk -d "$dev"
echo "UPDATE: OK, $dev holds the image ($want) and keeps its data partition ($data_part)"
