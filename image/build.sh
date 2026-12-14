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
    systemd-repart systemd-ukify erofs-utils dosfstools mtools cpio zstd xz-utils kmod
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

log "building zencurved $version (CARGO_TARGET_DIR=$CARGO_TARGET_DIR)"
(cd "$repo" && cargo build --release -p zencurved)
bin=$CARGO_TARGET_DIR/release/zencurved
needed=$(objdump -T "$bin" 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | cut -d_ -f2 | sort -uV | tail -n 1 || true)
if [[ -n $needed && $(printf '%s\n' "$needed" "$IMAGE_GLIBC" | sort -V | tail -n 1) != "$IMAGE_GLIBC" ]]; then
    die "zencurved requires glibc $needed but the image has $IMAGE_GLIBC"
fi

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

raw=$work/output/zencurve_$version.raw
out=$image_dir/out/zencurve-$version.img
mkdir -p "$image_dir/out"
cp "$raw" "$out"
(cd "$image_dir/out" && sha256sum "zencurve-$version.img" >"zencurve-$version.img.sha256")
cp "$work/output/zencurve_$version.manifest" "$image_dir/out/zencurve-$version.manifest.json"

kernel=$(python3 - "$work/output/zencurve_$version.manifest" <<'EOF'
import json, sys
pkgs = json.load(open(sys.argv[1]))["packages"]
print(", ".join(f'{p["name"]} {p["version"]}' for p in pkgs
                if p["name"].startswith("linux-image-") and p["name"] != "linux-image-amd64"))
EOF
)
log "image:  $out ($(du -m --apparent-size "$out" | cut -f1) MiB)"
log "kernel: $kernel"
