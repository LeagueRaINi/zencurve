#!/usr/bin/env bash
# Builds image/out/zencurve-<version>.img, a raw GPT disk image for Rufus/dd/Etcher.
# Run as root in the WSL builder:
#   wsl.exe -d co-builder -u root -e bash /mnt/c/Users/RaINi/zencurve/image/build.sh
#
# Steps: install pinned mkosi and its host tools if missing, build the zencurved release
# binary, copy the mkosi config to a Linux filesystem (mkosi needs real modes, ownership
# and special files; /mnt/c has none of that) with the binary staged in mkosi.extra, run
# mkosi, copy the image back to image/out/.
set -euo pipefail

MKOSI_VERSION=27.1
MKOSI_COMMIT=ecf7f5702bb2052b7a69cab3fe7d37bc3b9ad77b
MKOSI_DIR=/opt/mkosi-v$MKOSI_VERSION
# glibc of Debian trixie. zencurved is linked on the builder host, so it must not require
# newer symbol versions than the image provides.
IMAGE_GLIBC=2.41
HOST_DEPS=(
    apt dpkg debian-archive-keyring git ca-certificates python3 python3-pefile binutils
    systemd-repart systemd-ukify erofs-utils dosfstools mtools cpio zstd xz-utils kmod gdisk fdisk
)

image_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(dirname "$image_dir")
work=${ZC_IMAGE_WORK:-/root/zc-image-build}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/root/zc-target-image}

log() { printf '==> %s\n' "$*" >&2; }
die() { printf 'build.sh: %s\n' "$*" >&2; exit 1; }

[[ $(id -u) == 0 ]] || die "must run as root"

missing=()
for p in "${HOST_DEPS[@]}"; do
    dpkg-query -W -f '${Status}' "$p" 2>/dev/null | grep -q 'ok installed' || missing+=("$p")
done
if ((${#missing[@]})); then
    log "installing host packages: ${missing[*]}"
    apt-get update -q
    DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends "${missing[@]}"
fi
if [[ ! -d $MKOSI_DIR ]]; then
    log "installing mkosi v$MKOSI_VERSION to $MKOSI_DIR"
    git -c advice.detachedHead=false clone --quiet --depth 1 --branch "v$MKOSI_VERSION" \
        https://github.com/systemd/mkosi "$MKOSI_DIR"
fi
[[ $(git -C "$MKOSI_DIR" rev-parse HEAD) == "$MKOSI_COMMIT" ]] ||
    die "$MKOSI_DIR is not mkosi v$MKOSI_VERSION ($MKOSI_COMMIT)"
[[ -d $HOME/.cargo/bin ]] && PATH=$HOME/.cargo/bin:$PATH
command -v cargo >/dev/null || die "cargo not found (install rustup for root)"

version=$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["workspace"]["package"]["version"])' \
    "$repo/Cargo.toml")

log "building zencurved, zc-torture and zencurve-console $version (CARGO_TARGET_DIR=$CARGO_TARGET_DIR)"
(cd "$repo" && cargo build --release -p zencurved -p zc-torture -p zc-console)
bin=$CARGO_TARGET_DIR/release/zencurved
torture=$CARGO_TARGET_DIR/release/zc-torture
console=$CARGO_TARGET_DIR/release/zencurve-console
for b in "$bin" "$torture" "$console"; do
    needed=$(objdump -T "$b" 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | cut -d_ -f2 | sort -uV | tail -n 1 || true)
    if [[ -n $needed && $(printf '%s\n' "$needed" "$IMAGE_GLIBC" | sort -V | tail -n 1) != "$IMAGE_GLIBC" ]]; then
        die "$(basename "$b") requires glibc $needed but the image has $IMAGE_GLIBC"
    fi
done

log "staging mkosi config in $work/src"
rm -rf "$work/src"
mkdir -p "$work/src" "$work/workspace" "$work/cache/packages" "$work/output"
cp -r "$image_dir"/{mkosi.conf,mkosi.extra,mkosi.repart,mkosi.sandbox,mkosi.postinst.chroot,mkosi.finalize} "$work/src/"
find "$work/src" -type d -exec chmod 0755 {} +
find "$work/src" -type f -exec chmod 0644 {} +
chmod 0755 "$work/src/mkosi.postinst.chroot" "$work/src/mkosi.finalize" \
    "$work/src/mkosi.extra/usr/lib/zencurve/kernel-option"
if crlf=$(grep -rlI $'\r' "$work/src"); then
    die "CRLF line endings (check git core.autocrlf / image/.gitattributes): $crlf"
fi
install -D -m 0755 "$bin" "$work/src/mkosi.extra/usr/bin/zencurved"
# zencurve's own load-transition workload; the daemon's `zencurve` stress backend runs it.
install -D -m 0755 "$torture" "$work/src/mkosi.extra/usr/bin/zc-torture"
# The keyboard UI on tty1 (zencurve-console.service); it reaches zencurved over its local
# socket.
install -D -m 0755 "$console" "$work/src/mkosi.extra/usr/bin/zencurve-console"
# mkosi's sandbox binds /etc/resolv.conf without following it. WSL makes it a symlink to
# /mnt/wsl/resolv.conf, which the sandbox lacks: provide the target through the sandbox tree.
resolv=$(readlink -f /etc/resolv.conf)
if [[ $resolv != /etc/resolv.conf && $resolv != /run/systemd/resolve/* ]]; then
    install -D -m 0644 "$resolv" "$work/src/mkosi.sandbox$resolv"
fi

log "running mkosi $("$MKOSI_DIR/bin/mkosi" --version)"
(cd "$work/src" && "$MKOSI_DIR/bin/mkosi" --force \
    --image-version="$version" \
    --workspace-directory="$work/workspace" \
    --cache-directory="$work/cache" \
    --package-cache-directory="$work/cache/packages" \
    --output-directory="$work/output" \
    build)

log "checking the kernel for the SMN debugfs parameter"
python3 - "$work/output/zencurve_$version.vmlinuz" <<'EOF'
# bzImage: the compressed kernel starts payload_offset bytes into the protected-mode code.
import lzma, struct, sys
img = open(sys.argv[1], "rb").read()
setup_sects = img[0x1F1] or 4
offset, length = struct.unpack_from("<II", img, 0x248)
payload = img[(setup_sects + 1) * 512 + offset:][:length]
if payload.startswith(b"\x28\xb5\x2f\xfd"):
    from compression import zstd
    kernel = zstd.ZstdDecompressor().decompress(payload)
elif payload.startswith(b"\xfd7zXZ\x00"):
    kernel = lzma.LZMADecompressor().decompress(payload)
else:
    sys.exit(f"unknown kernel compression {payload[:6].hex()}")
if b"amd_smn_debugfs_enable" not in kernel:
    sys.exit("kernel lacks the amd_smn_debugfs_enable parameter (amd_node SMN debugfs)")
EOF

log "checking the initrd for the root disk drivers"
python3 - "$work/output/zencurve_$version.efi" <<'EOF'
# The UKI's .initrd is concatenated (zstd-compressed) newc cpio archives; list the kernel
# modules in it. The root must be reachable on USB, NVMe and SATA disks.
import sys
from compression import zstd
import pefile
pe = pefile.PE(sys.argv[1], fast_load=True)
data = next(s.get_data() for s in pe.sections if s.Name.rstrip(b"\0") == b".initrd")
names = set()
while data:
    if data.startswith(b"\x28\xb5\x2f\xfd"):
        d = zstd.ZstdDecompressor()
        chunk, data = d.decompress(data), d.unused_data
    elif data.startswith(b"070701"):
        chunk, data = data, b""
    elif data[:1] == b"\0":
        data = data.lstrip(b"\0")
        continue
    else:
        sys.exit(f"unknown initrd member {data[:6].hex()}")
    i = 0
    while i + 110 <= len(chunk) and chunk[i:i + 6] == b"070701":
        size, namesize = int(chunk[i + 54:i + 62], 16), int(chunk[i + 94:i + 102], 16)
        name = chunk[i + 110:i + 110 + namesize - 1].decode()
        names.add(name.rsplit("/", 1)[-1].split(".ko")[0].replace("_", "-"))
        i = (i + 110 + namesize + 3) & ~3
        i = (i + size + 3) & ~3
need = ["nvme", "nvme-core", "vmd", "ahci", "libahci", "sd-mod", "usb-storage", "uas",
        "xhci-pci", "xhci-hcd", "ehci-pci", "erofs"]
missing = [m for m in need if m not in names]
if missing:
    sys.exit(f"initrd lacks {missing}")
print("initrd has " + " ".join(need))
EOF

raw=$work/output/zencurve_$version.raw
# The visible exchange partition (mkosi.repart/20-exchange.conf, left empty by mkosi): FAT32
# with 512-byte sectors and clusters, label ZENCURVE, holding README.txt and tools/README.txt.
# The tool list is filled in from crates/zc-stress/src/tools.rs, so it names exactly the
# archives zencurved accepts (file name = the last segment of the pinned URL).
log "formatting and filling the exchange partition"
read -r ex_start ex_sectors ex_uuid < <(sfdisk --json "$raw" | python3 -c '
import json, sys
p = [x for x in json.load(sys.stdin)["partitiontable"]["partitions"] if x.get("name") == "zencurve-exchange"]
print(p[0]["start"], p[0]["size"], p[0]["uuid"]) if len(p) == 1 else sys.exit("no single zencurve-exchange partition")')
rm -rf "$work/exchange"
mkdir -p "$work/exchange/tools"
python3 - "$repo/crates/zc-stress/src/tools.rs" "$image_dir/exchange" "$work/exchange" <<'EOF'
import re, sys
src = open(sys.argv[1]).read()
names = ("MPRIME_VERSION", "MPRIME_URL", "MPRIME_SHA256", "Y_CRUNCHER_VERSION", "Y_CRUNCHER_URL", "Y_CRUNCHER_SHA256")
values = {n.lower(): re.search(n + r': &str =\s*"([^"]+)"', src).group(1) for n in names}
values["mprime_file"] = values["mprime_url"].rsplit("/", 1)[1]
values["y_cruncher_file"] = values["y_cruncher_url"].rsplit("/", 1)[1]
# Plain text for any PC: CRLF line ends (old Notepad shows LF files as one line).
for rel in ("README.txt", "tools/README.txt"):
    text = open(f"{sys.argv[2]}/{rel}").read().format(**values)
    open(f"{sys.argv[3]}/{rel}", "w", newline="\r\n").write(text)
EOF
# The volume ID from the partition's UUID, so every build has its own (--invariant would
# make it 1234-ABCD on every stick).
mkfs.fat -F 32 -S 512 -s 1 -n ZENCURVE -i "${ex_uuid:0:8}" -h "$ex_start" \
    --offset "$ex_start" "$raw" $((ex_sectors / 2)) >/dev/null
ex="$raw@@$((ex_start * 512))"
MTOOLS_SKIP_CHECK=1 mmd -i "$ex" ::tools
MTOOLS_SKIP_CHECK=1 mcopy -i "$ex" "$work/exchange/README.txt" ::README.txt
MTOOLS_SKIP_CHECK=1 mcopy -i "$ex" "$work/exchange/tools/README.txt" ::tools/README.txt
# For imaging tools and firmware: the length a whole number of MiB (Win32 Disk Imager needs
# whole 512-byte sectors), the backup GPT at the very end of the file, a valid GPT, and a
# FAT32 ESP with the disk's 512-byte sectors.
log "finishing and checking the disk image"
size=$(stat -c %s "$raw")
mib=$(((size + 1048575) / 1048576 * 1048576))
if ((mib != size)); then
    truncate -s "$mib" "$raw"
    # (sgdisk -e refuses here with a bogus overlap error; sfdisk moves the backup GPT and
    # fixes the protective MBR's size.)
    sfdisk --quiet --relocate gpt-bak-std "$raw"
fi
verify=$(sgdisk -v "$raw")
grep -q '^No problems found' <<<"$verify" || die "GPT check failed: $verify"
python3 - "$raw" <<'EOF'
import struct, sys
f = open(sys.argv[1], "rb")
f.seek(512 + 72)
entries_lba, = struct.unpack("<Q", f.read(8))
f.seek(entries_lba * 512)
entry = f.read(128)
esp = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
import uuid
if str(uuid.UUID(bytes_le=entry[:16])) != esp:
    sys.exit("GPT entry 1 is not the EFI system partition")
start, = struct.unpack("<Q", entry[32:40])
f.seek(start * 512)
bpb = f.read(512)
if bpb[510:512] != b"\x55\xaa" or struct.unpack("<H", bpb[11:13])[0] != 512 or bpb[82:90] != b"FAT32   ":
    sys.exit("ESP is not FAT32 with 512-byte sectors")
# Entry 3: the exchange partition, a basic data partition without attribute bits (Windows
# gives it a drive letter), FAT32 labelled ZENCURVE.
f.seek(entries_lba * 512 + 2 * 128)
entry = f.read(128)
if str(uuid.UUID(bytes_le=entry[:16])) != "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7" \
        or entry[56:].decode("utf-16-le").rstrip("\0") != "zencurve-exchange" \
        or struct.unpack("<Q", entry[48:56])[0] != 0:
    sys.exit("GPT entry 3 is not the zencurve-exchange basic data partition without attributes")
start, = struct.unpack("<Q", entry[32:40])
f.seek(start * 512)
bpb = f.read(512)
if bpb[510:512] != b"\x55\xaa" or struct.unpack("<H", bpb[11:13])[0] != 512 or bpb[82:90] != b"FAT32   " \
        or bpb[71:82] != b"ZENCURVE   ":
    sys.exit("the exchange partition is not FAT32 with 512-byte sectors labelled ZENCURVE")
EOF
files=$(MTOOLS_SKIP_CHECK=1 mdir -i "$ex" -b -/ ::)
[[ $files == *::/README.txt* && $files == *::/tools/README.txt* ]] || die "exchange partition lacks its README files: $files"

out=$image_dir/out/zencurve-$version.img
mkdir -p "$image_dir/out"
cp "$raw" "$out"
log "compressing to $out.xz"
xz -T0 -6 -c "$raw" >"$out.xz.part"
mv "$out.xz.part" "$out.xz"
(cd "$image_dir/out" && sha256sum "zencurve-$version.img" >"zencurve-$version.img.sha256" &&
    sha256sum "zencurve-$version.img.xz" >"zencurve-$version.img.xz.sha256")
cp "$work/output/zencurve_$version.manifest" "$image_dir/out/zencurve-$version.manifest.json"

kernel=$(python3 - "$work/output/zencurve_$version.manifest" <<'EOF'
import json, sys
pkgs = json.load(open(sys.argv[1]))["packages"]
print(", ".join(f'{p["name"]} {p["version"]}' for p in pkgs
                if p["name"].startswith("linux-image-") and p["name"] != "linux-image-amd64"))
EOF
)
log "image:  $out ($(du -m --apparent-size "$out" | cut -f1) MiB; .xz $(du -m --apparent-size "$out.xz" | cut -f1) MiB)"
log "kernel: $kernel"
