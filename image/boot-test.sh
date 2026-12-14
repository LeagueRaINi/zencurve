#!/usr/bin/env bash
# Headless boot test of image/out/zencurve-<version>.img in QEMU + OVMF (Secure Boot off,
# TCG, no KVM needed). Run as root in the WSL builder after build.sh:
#   wsl.exe -d co-builder -u root -e bash /mnt/c/Users/RaINi/zencurve/image/boot-test.sh [image]
#
# The image is copied to a 4 GiB disk (a stick bigger than the image) attached as USB mass
# storage, booted twice, and inspected from inside on each boot. Test-only additions come
# in through SMBIOS (io.systemd.stub.kernel-cmdline-extra, honoured by systemd-stub with
# Secure Boot off): the serial console on ttyS0 and a debug shell on ttyS1, which the
# probe below drives. The image itself is unchanged.
# Afterwards the pinned mprime build runs in a chroot of the image's root partition.
# Evidence (serial logs, probe output, mprime) goes to image/out/boot-test/.
set -euo pipefail

image_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(dirname "$image_dir")
img=${1:-$(ls -t "$image_dir"/out/zencurve-*.img | head -n 1)}
work=${ZC_BOOT_TEST_WORK:-/root/zc-image-build/boot-test}
tool_cache=${ZC_TOOL_CACHE:-/root/zc-image-build/cache/tools}
evidence=$image_dir/out/boot-test
boot_timeout=${ZC_BOOT_TIMEOUT:-1200}

log() { printf '==> %s\n' "$*" >&2; }
die() { printf 'boot-test.sh: %s\n' "$*" >&2; exit 1; }

[[ $(id -u) == 0 ]] || die "must run as root"
[[ -f $img ]] || die "no image at $img (run build.sh first)"
missing=()
for p in qemu-system-x86 ovmf python3 curl; do
    dpkg-query -W -f '${Status}' "$p" 2>/dev/null | grep -q 'ok installed' || missing+=("$p")
done
if ((${#missing[@]})); then
    apt-get update -q
    DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends "${missing[@]}"
fi

rm -rf "$work" "$evidence"
mkdir -p "$work" "$evidence"
cp "$img" "$work/disk.img"
truncate -s 4G "$work/disk.img"
cp /usr/share/OVMF/OVMF_VARS_4M.fd "$work/vars.fd"

cat >"$work/probe.sh" <<'EOF'
export SYSTEMD_PAGER= SYSTEMD_COLORS=0
echo "## kernel"; uname -r; cat /proc/cmdline
echo "## unknown-params"; dmesg | grep -i 'unknown kernel command line' || echo none
echo "## state"; systemctl is-system-running
echo "## failed"; systemctl --failed --no-legend --plain
echo "## machine-id"; cat /etc/machine-id
echo "## mounts"
for m in / /var /var/lib/zencurve /var/log/journal /sys/kernel/debug; do
    findmnt -n -o TARGET,SOURCE,FSTYPE,OPTIONS --mountpoint "$m" || echo "$m not mounted"
done
echo "## disk"; lsblk -n -o NAME,SIZE,PARTLABEL,FSTYPE,MOUNTPOINTS
df -B1M --output=target,size /var/lib/zencurve | tail -n 1
echo "## repart"; journalctl -b -u systemd-repart --no-pager -o cat
echo "## boots"; journalctl --list-boots --no-pager
echo "## sysctl"; sysctl kernel.panic_on_oops kernel.panic kernel.softlockup_panic
echo "## watchdog"; systemctl show -p RuntimeWatchdogUSec -p RebootWatchdogUSec -p WatchdogDevice
cat /sys/class/watchdog/watchdog0/identity
journalctl -b -k -g 'watchdog' --no-pager -o cat; journalctl -b _PID=1 -g 'watchdog' --no-pager -o cat
echo "## network"; ip -4 -br addr show scope global; networkctl list --no-legend
journalctl -b -u systemd-networkd -g DHCP --no-pager -o cat
echo "## avahi"; journalctl -b -u avahi-daemon -g 'Host name|startup complete' --no-pager -o cat
echo "## zencurved"; systemctl show zencurved -p Type -p Restart -p WatchdogUSec -p NRestarts -p ControlGroup
journalctl -b -u zencurved --no-pager -o short-monotonic | tail -n 8
echo "## getty"; for t in tty1 tty2; do echo "getty@$t $(systemctl is-active getty@$t)"; done
systemctl show getty@tty2 -p ExecStart
echo "## binaries"
echo "zencurve binaries: $(ls /usr/bin /usr/sbin /usr/local/bin | grep -E '^(zencurve|zc-)' | tr '\n' ' ')"
echo "## delegation"
# The real zencurved.service (Slice=, Delegate=) with only ExecStart swapped for the
# daemon's cgroup layout: move into <cgroup>/ctl, enable cpuset, run a stressapptest
# payload in <cgroup>/test on CPUs 2-3 while ctl keeps 0-1.
cat >/run/zc-delegate.sh <<'DELEGATE'
set -eu
cg=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
echo "own cgroup $cg controllers: $(cat "$cg/cgroup.controllers")"
mkdir -p "$cg/ctl" "$cg/test"
echo $$ >"$cg/ctl/cgroup.procs"
echo +cpuset >"$cg/cgroup.subtree_control"
echo 0-1 >"$cg/ctl/cpuset.cpus"
echo 2-3 >"$cg/test/cpuset.cpus"
echo "ctl cpuset $(cat "$cg/ctl/cpuset.cpus.effective"), test cpuset $(cat "$cg/test/cpuset.cpus.effective")"
sh -c 'echo $$ >"$1/test/cgroup.procs"; exec stressapptest -s 3 -M 16 -m 2' sh "$cg" &
sleep 1
echo "payload $(grep Cpus_allowed_list "/proc/$!/status")"
wait $! && echo "payload exit 0"
echo "sys mount in the unit: $(findmnt -n -o OPTIONS /sys)"
echo DELEGATION-DONE
exec sleep infinity
DELEGATE
mkdir -p /run/systemd/system/zencurved.service.d
printf '[Service]\nType=exec\nWatchdogSec=0\nExecStart=\nExecStart=/bin/sh /run/zc-delegate.sh\n' \
    >/run/systemd/system/zencurved.service.d/zz-boot-test.conf
systemctl daemon-reload; systemctl restart zencurved
for i in $(seq 90); do journalctl -b -u zencurved -o cat | grep -q DELEGATION-DONE && break; sleep 1; done
journalctl -b -u zencurved -o cat --no-pager | sed -n '/^own cgroup/,/^DELEGATION-DONE/p'
echo "ZC-PROBE-$((6 * 7))-END"
EOF

# Waits for multi-user, lets zencurved restart a few times, runs the probe through the debug
# shell on ttyS1, then powers the VM off from inside.
drive() {
    python3 - "$@" <<'EOF'
import os, re, socket, sys, time
serial, shell, probe, out, timeout, qemu = sys.argv[1:7]
deadline = time.monotonic() + int(timeout)
ansi = re.compile(rb"\x1b\[[0-9;?]*[A-Za-z]")
def booted():
    try:
        return b"Reached target multi-user.target" in ansi.sub(b"", open(serial, "rb").read())
    except FileNotFoundError:
        return False
while not booted():
    if not os.path.exists(f"/proc/{qemu}"):
        sys.exit("qemu exited before multi-user.target")
    if time.monotonic() > deadline:
        sys.exit("multi-user.target not reached in time")
    time.sleep(2)
time.sleep(45)
s = socket.socket(socket.AF_UNIX)
s.connect(shell)
s.settimeout(120)
s.sendall(b"\nstty -echo; PS2=''\n")
time.sleep(2)
# Store the probe first, then run it: the shell keeps consuming input while it reads the
# here-document, so nothing piles up in the tty buffer while probe commands run.
s.sendall(b"cat >/run/zc-probe.sh <<'ZCPROBE'\n" + open(probe, "rb").read() + b"ZCPROBE\n")
s.sendall(b"sh /run/zc-probe.sh\n")
buf = b""
while b"ZC-PROBE-42-END" not in buf:
    chunk = s.recv(65536)
    if not chunk:
        sys.exit("debug shell closed")
    buf += chunk
open(out, "wb").write(ansi.sub(b"", buf).replace(b"\r", b""))
s.sendall(b"systemctl poweroff\n")
EOF
}

boot() {
    local n=$1
    log "boot $n"
    qemu-system-x86_64 \
        -machine q35 -accel tcg -cpu max -smp 4 -m 2048 \
        -uuid 7a1e5d0c-3c2b-4f4e-9a51-2b6e0c1d9f00 \
        -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
        -drive if=pflash,format=raw,file="$work/vars.fd" \
        -device qemu-xhci,id=xhci \
        -drive if=none,id=stick,format=raw,file="$work/disk.img" \
        -device usb-storage,bus=xhci.0,drive=stick,bootindex=1 \
        -netdev user,id=net0 -device virtio-net-pci,netdev=net0 \
        -device i6300esb \
        -smbios "type=11,value=io.systemd.stub.kernel-cmdline-extra=console=ttyS0 systemd.debug_shell=ttyS1" \
        -display none -no-reboot \
        -serial file:"$work/serial-$n.log" \
        -serial unix:"$work/shell-$n.sock",server=on,wait=off &
    local qemu=$!
    if ! drive "$work/serial-$n.log" "$work/shell-$n.sock" "$work/probe.sh" "$work/probe-$n.txt" \
        "$boot_timeout" "$qemu"; then
        kill "$qemu" 2>/dev/null || true
        sed 's/\x1b\[[0-9;?]*[A-Za-z]//g; s/\r//g' "$work/serial-$n.log" >"$evidence/serial-$n.log" || true
        die "boot $n failed, serial log in $evidence/serial-$n.log"
    fi
    timeout 300 tail --pid="$qemu" -f /dev/null || { kill "$qemu"; die "boot $n: no power-off"; }
    sed 's/\x1b\[[0-9;?]*[A-Za-z]//g; s/\r//g' "$work/serial-$n.log" >"$evidence/serial-$n.log"
    cp "$work/probe-$n.txt" "$evidence/"
}

# mprime is fetched by zencurved at first boot (URL and sha256 pinned in
# crates/zc-stress/src/tools.rs). Run that build in a chroot of the image's root: its shared
# libraries (libstdc++ from the image, libgmp from the tarball) must resolve and it must run.
mprime_check() {
    local spec url sha tarball dev root=$work/root
    spec=$(python3 - "$repo/crates/zc-stress/src/tools.rs" <<'EOF'
import re, sys
src = open(sys.argv[1]).read()
url = re.search(r'MPRIME_URL: &str =\s*"([^"]+)"', src).group(1)
sha = re.search(r'MPRIME_SHA256: &str =\s*"([0-9a-f]{64})"', src).group(1)
print(url, sha)
EOF
)
    read -r url sha <<<"$spec"
    tarball=$tool_cache/${url##*/}
    mkdir -p "$tool_cache" "$root"
    [[ -f $tarball ]] || { curl -fsSL -o "$tarball.part" "$url" && mv "$tarball.part" "$tarball"; }
    echo "$sha  $tarball" | sha256sum -c --quiet || die "$tarball does not match the pinned sha256"
    dev=$(losetup --find --show --partscan --read-only "$work/disk.img")
    mount -o ro "${dev}p2" "$root"
    mount -t tmpfs tmpfs "$root/tmp"
    mount -t proc proc "$root/proc"
    mount --bind /dev "$root/dev"
    tar -xzf "$tarball" -C "$root/tmp"
    {
        echo "## $url"
        chroot "$root" /lib64/ld-linux-x86-64.so.2 --library-path /tmp --list /tmp/mprime
        chroot "$root" /bin/sh -c 'cd /tmp && LD_LIBRARY_PATH=/tmp ./mprime -v'
    } >"$evidence/mprime.txt" 2>&1 || true
    umount "$root/dev" "$root/proc" "$root/tmp" "$root"
    losetup -d "$dev"
}

boot 1
# The same stick contents on a bigger stick: repart must grow the data partition and
# x-systemd.growfs the ext4 inside it.
truncate -s 5G "$work/disk.img"
boot 2
log "mprime in the image's root"
mprime_check

fails=0
check() { # description, file, extended regex
    if grep -Eq -- "$3" "$evidence/$2"; then
        printf 'PASS  %-52s %s\n' "$1" "$(grep -Em1 -- "$3" "$evidence/$2" | tr -s ' ' | cut -c1-110)"
    else
        printf 'FAIL  %s\n' "$1"; fails=$((fails + 1))
    fi
}
check "kernel booted (UKI from EFI/BOOT/BOOTX64.EFI)"     probe-1.txt '^[0-9]+\.[0-9]+.*-amd64$'
check "kernel cmdline (DESIGN.md §6)"                      probe-1.txt 'amd_smn_debugfs_enable modprobe.blacklist=amdgpu,radeon,nouveau panic=10 softlockup_panic=1 loglevel=3 efi_pstore.pstore_disable=1'
check "no unknown kernel parameters"                      probe-1.txt '^none$'
check "multi-user.target reached (boot 1)"                serial-1.log 'Reached target multi-user.target'
check "multi-user.target reached (boot 2)"                serial-2.log 'Reached target multi-user.target'
check "root is read-only erofs"                           probe-1.txt '^/ +/dev/sd[a-z]2 +erofs +ro'
check "systemd-repart created the data partition"         probe-1.txt 'Adding new partition [0-9]+ to partition table'
check "data partition fills the 4 GiB disk"               probe-1.txt '3\.[0-9]G +zencurve-data +ext4'
check "data partition grown on a 5 GiB disk (boot 2)"     probe-2.txt '4\.[0-9]G +zencurve-data +ext4'
check "data filesystem grown with it (boot 2)"            probe-2.txt '^/var/lib/zencurve +4[0-9]{3}$'
check "/var/lib/zencurve mounted (ext4)"                  probe-1.txt '^/var/lib/zencurve +/dev/sd[a-z]3 +ext4 +rw'
check "/var/log/journal on the data partition"            probe-1.txt '^/var/log/journal +/dev/sd[a-z]3\[/journal\]'
check "journal persistent: two boots listed (boot 2)"     probe-2.txt '^ *-1 [0-9a-f]{32}'
check "sysctl kernel.panic_on_oops = 1"                   probe-1.txt '^kernel.panic_on_oops = 1'
check "hardware watchdog armed at 20s"                    probe-1.txt '[Ww]atchdog running with a (hardware )?timeout of 20s'
check "reboot watchdog 2min"                              probe-1.txt '^RebootWatchdogUSec=2min'
check "DHCP lease on the wired NIC"                       probe-1.txt 'DHCPv4 address 10\.0\.2\.15'
check "avahi publishes zencurve.local"                    probe-1.txt 'Host name is zencurve\.local'
check "zencurved started and restarted by systemd"        probe-1.txt '^NRestarts=[1-9]'
check "one binary: zencurved, no separate helper"         probe-1.txt '^zencurve binaries: zencurved $'
check "zencurved's delegated cgroup has cpuset"           probe-1.txt '^own cgroup /sys/fs/cgroup/zencurve\.slice/zencurved\.service controllers: .*cpuset'
check "ctl/test sub-cgroups with disjoint cpusets"        probe-1.txt '^ctl cpuset 0-1, test cpuset 2-3$'
check "payload confined to the test cpuset"               probe-1.txt '^payload Cpus_allowed_list:\s+2-3$'
check "stressapptest runs (Status: PASS)"                 probe-1.txt 'Status: PASS'
check "/sys writable inside zencurved.service"            probe-1.txt '^sys mount in the unit: rw'
check "mprime: libstdc++ from the image"                  mprime.txt 'libstdc\+\+\.so\.6 => /(usr/)?lib/x86_64-linux-gnu/'
check "mprime: libgmp from its tarball"                   mprime.txt 'libgmp\.so\.10 => /tmp/'
check "mprime runs on the image's libraries"              mprime.txt '^Mersenne Prime Test Program: Linux64,Prime95'
check "no getty on tty1"                                  probe-1.txt '^getty@tty1 inactive'
check "root autologin shell on tty2"                      probe-1.txt '^getty@tty2 active'
log "image $img, evidence in $evidence"
((fails == 0)) || die "$fails check(s) failed"
