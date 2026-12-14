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
echo "## modules"
for m in k10temp msr sp5100_tco; do
    if [ -d "/sys/module/$m" ]; then echo "module $m loaded"; else echo "module $m not loaded"; fi
done
journalctl -b -u systemd-modules-load --no-pager -o cat
echo "## zencurved"
systemctl show zencurved -p Type -p Restart -p KillMode -p Delegate -p DelegateSubgroup -p WatchdogUSec
# No curl in the image: plain HTTP/1.1 over bash's /dev/tcp.
cat >/run/zc-http.sh <<'HTTP'
exec 3<>/dev/tcp/127.0.0.1/80
printf 'GET %s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$1" >&3
cat <&3
HTTP
http() { timeout 10 bash /run/zc-http.sh "$1" | tr -d '\r'; }
api_status() { echo "api-status $1: $(http /api/status | sed '1,/^$/d' | tr -d '\n')"; }
main_pid() { systemctl show zencurved -p MainPID --value; }
in_ctl() { echo "$1 cgroup $(sed -n 's/^0:://p' "/proc/$(main_pid)/cgroup")"; }
for i in $(seq 120); do [ "$(systemctl is-active zencurved)" = active ] && break; sleep 1; done
echo "zencurved $(systemctl is-active zencurved), NRestarts=$(systemctl show zencurved -p NRestarts --value) before the kill"
api_status boot
# Fan control (I10): the Super I/O drivers the daemon modprobes itself must ship in the
# image; in QEMU none binds, so /api/fans is unavailable with a reason and nothing fails.
for m in nct6775 nct6775-core it87 nct6683 asus-ec-sensors; do
    echo "module file $m: $(modinfo -n "$m" 2>&1)"
done
echo "api-fans: $(http /api/fans | sed '1,/^$/d' | tr -d '\n')"
echo "failed units after daemon start: [$(systemctl --failed --no-legend --plain | tr '\n' ' ')]"
echo "ui: $(http / | grep -c zencurve) lines mention zencurve"
echo "app.js: $(http /app.js | grep -i '^content-type:')"
in_ctl daemon
echo "unit file: $(grep '^LimitNOFILE=' /usr/lib/systemd/system/zencurved.service)"
echo "daemon limits: $(grep '^Max open files' "/proc/$(main_pid)/limits")"
echo "unit cgroup procs: [$(cat /sys/fs/cgroup/zencurve.slice/zencurved.service/cgroup.procs)]"
echo "## zencurved-probe"
zencurved probe; echo "probe exit $?"
echo "## journal-query"
# zc-hw's exact previous-boot query (crates/zc-hw/src/kernel.rs, Journalctl::kernel_args):
# it must return the previous boot's kernel records, not just succeed empty.
prev=$(journalctl --list-boots --no-pager -q | awk '$1 == "-1" {print $2}')
if [ -n "$prev" ]; then
    out=$(journalctl -q --no-pager --merge -o json --output-fields=MESSAGE,_TRANSPORT,_BOOT_ID \
        _TRANSPORT=kernel "_BOOT_ID=$prev")
    echo "zc-hw query for previous boot $prev: $(printf '%s\n' "$out" | grep -c "\"_BOOT_ID\":\"$prev\"") kernel records"
    printf '%s\n' "$out" | head -n 2 | cut -c1-300
    printf '%s\n' "$out" | tail -n 1 | cut -c1-300
else
    echo "zc-hw query: no previous boot"
fi
echo "## zencurved-watchdog"
# The daemon must outlive WatchdogSec=60 while idle (in QEMU: in its error state).
start=$(systemctl show zencurved -p ExecMainStartTimestampMonotonic --value)
pid=$(main_pid)
while [ $(( $(cut -d' ' -f1 /proc/uptime | tr -d .)0000 - start )) -lt 80000000 ]; do sleep 2; done
echo "after 80 s: pid $pid -> $(main_pid), $(systemctl is-active zencurved), watchdog timeouts: $(journalctl -b -u zencurved -o cat | grep -c 'Watchdog timeout')"
echo "## zencurved-restart"
before=$(systemctl show zencurved -p NRestarts --value)
systemctl kill -s KILL zencurved
t=0; while [ $t -lt 20 ]; do
    sleep 1; t=$((t + 1))
    [ "$(systemctl is-active zencurved)" = active ] && [ "$(main_pid)" != "$pid" ] && [ "$(main_pid)" != 0 ] && break
done
after=$(systemctl show zencurved -p NRestarts --value)
echo "after SIGKILL: $(systemctl is-active zencurved) after ${t}s, NRestarts delta $((after - before))"
in_ctl restarted
api_status restart
echo "## zencurved-stop"
since=$(date +%s)
t0=$(date +%s%N); systemctl stop zencurved; t1=$(date +%s%N)
echo "stop took $(( (t1 - t0) / 1000000 )) ms: $(systemctl show zencurved -p Result -p ExecMainCode -p ExecMainStatus | tr '\n' ' ')"
echo "SIGKILL lines since stop: $(journalctl -u zencurved --since "@$since" -o cat | grep -c SIGKILL)"
systemctl start zencurved
echo "started again: $(systemctl is-active zencurved)"
api_status start
journalctl -b -u zencurved --no-pager -o short-monotonic | tail -n 15
echo "## getty"; for t in tty1 tty2; do echo "getty@$t $(systemctl is-active getty@$t)"; done
systemctl show getty@tty2 -p ExecStart
echo "## binaries"
echo "zencurve binaries: $(ls /usr/bin /usr/sbin /usr/local/bin | grep -E '^(zencurve|zc-)' | tr '\n' ' ')"
echo "## delegation"
# The real zencurved.service (Slice=, Delegate=, DelegateSubgroup=ctl) with only ExecStart
# swapped for the daemon's cgroup layout: started in <unit>/ctl, enable cpuset, run a
# stressapptest payload in <unit>/test on CPUs 2-3 while ctl keeps 0-1.
cat >/run/zc-delegate.sh <<'DELEGATE'
set -eu
own=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
cg=${own%/ctl}
echo "own cgroup $own"
echo "unit cgroup $cg controllers: $(cat "$cg/cgroup.controllers")"
mkdir -p "$cg/test"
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
echo "## kernel-option"
# Boot 1 has no add-on: allow it. Boot 2 must then boot with it: deny it again (boot 3
# checks it is gone).
if grep -qw 'acpi_enforce_resources=lax' /proc/cmdline; then lax=yes action=deny; else lax=no action=allow; fi
echo "cmdline lax: $lax"
echo "kernel-option status before: $(/usr/lib/zencurve/kernel-option status 2>&1)"
out=$(/usr/lib/zencurve/kernel-option "$action" 2>&1) && rc=0 || rc=$?
echo "kernel-option $action: $out (exit $rc)"
echo "kernel-option status after: $(/usr/lib/zencurve/kernel-option status 2>&1)"
echo "esp mounted after: $(findmnt -n -S "$(lsblk -l -n -p -o NAME,PARTTYPE | awk 'tolower($2) == "c12a7328-f81f-11d2-ba4b-00a0c93ec93b" { print $1; exit }')" >/dev/null && echo yes || echo no)"
echo "ZC-PROBE-$((6 * 7))-END"
EOF

# Boot 3: the data partition exists but holds no filesystem (wiped), so fsck and the mount
# fail. zencurved cannot start; zencurve-data-check.service must say so on tty1 (I8).
cat >"$work/probe-missing.sh" <<'EOF'
export SYSTEMD_PAGER= SYSTEMD_COLORS=0
for i in $(seq 150); do
    journalctl -b -t zencurve -o cat | grep -q 'data partition could not be mounted' && break
    sleep 1
done
echo "mountpoint: $(findmnt -n /var/lib/zencurve >/dev/null && echo mounted || echo 'not mounted')"
echo "journal: $(journalctl -b -t zencurve -o cat | tail -n 1)"
echo "tty1: $(tr -s ' ' </dev/vcs1)"
echo "zencurved: $(systemctl is-active zencurved)"
if grep -qw 'acpi_enforce_resources=lax' /proc/cmdline; then echo "cmdline lax: yes"; else echo "cmdline lax: no"; fi
systemctl --failed --no-legend --plain
echo "ZC-PROBE-$((6 * 7))-END"
EOF

# Waits for multi-user and a little settling, runs the probe through the debug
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
s.settimeout(300)
s.sendall(b"\nstty -echo; PS2=''\n")
time.sleep(2)
# Store the probe first, then run it: the shell keeps consuming input while it reads the
# here-document, so nothing piles up in the tty buffer while probe commands run.
s.sendall(b"cat >/run/zc-probe.sh <<'ZCPROBE'\n" + open(probe, "rb").read() + b"ZCPROBE\n")
s.sendall(b"bash /run/zc-probe.sh\n")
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

boot() { # number [probe script]
    local n=$1 probe=${2:-$work/probe.sh}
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
    if ! drive "$work/serial-$n.log" "$work/shell-$n.sock" "$probe" "$work/probe-$n.txt" \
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
# Wipe the data partition (GPT entry kept) for boot 3.
dev=$(losetup --find --show --partscan "$work/disk.img")
blkdiscard -f "${dev}p3"
losetup -d "$dev"
boot 3 "$work/probe-missing.sh"

for n in 1 2; do
    sed -n '/^## zencurved-probe$/,/^probe exit/p' "$evidence/probe-$n.txt" >"$evidence/zencurved-probe-$n.txt"
done

fails=0
check() { # description, file, extended regex
    if grep -Eq -- "$3" "$evidence/$2"; then
        printf 'PASS  %-52s %s\n' "$1" "$(grep -Em1 -- "$3" "$evidence/$2" | tr -s ' ' | cut -c1-110)"
    else
        printf 'FAIL  %s\n' "$1"; fails=$((fails + 1))
    fi
}
check_py() { # description, python program (argv[1] = evidence dir): prints evidence, exit 0 = pass
    local out
    if out=$(python3 -c "$2" "$evidence" 2>&1); then
        printf 'PASS  %-52s %s\n' "$1" "$(cut -c1-110 <<<"$out")"
    else
        printf 'FAIL  %s: %s\n' "$1" "$(cut -c1-200 <<<"$out")"; fails=$((fails + 1))
    fi
}
# /api/status answered with JSON and, without Zen SMN in QEMU, fails closed (I7/I8).
status_error() { # file, label
    cat <<EOF
import json, sys
for line in open(sys.argv[1] + "/$1"):
    if line.startswith("api-status $2: "):
        d = json.loads(line.split(": ", 1)[1])["daemon"]
        print(f'daemon.state={d.get("state")} reason={d.get("reason")}')
        sys.exit(0 if d.get("state") == "error" and d.get("reason") else 1)
sys.exit("no api-status $2 line")
EOF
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
check "zencurved active, no restarts before the kill"     probe-1.txt '^zencurved active, NRestarts=0 before the kill'
check_py "boot 1: /api/status JSON, state error + reason" "$(status_error probe-1.txt boot)"
check_py "boot 2: /api/status JSON, state error + reason" "$(status_error probe-2.txt boot)"
check "GET / serves the UI"                               probe-1.txt '^ui: [1-9][0-9]* lines mention zencurve'
check "/app.js is text/javascript"                        probe-1.txt '^app\.js: [Cc]ontent-[Tt]ype: text/javascript'
for m in nct6775 nct6775-core it87 nct6683 asus-ec-sensors; do
    check "module $m in /lib/modules"                     probe-1.txt "^module file $m: (/usr)?/lib/modules/[^ ]+/kernel/drivers/hwmon/$m\.ko"
done
check_py "/api/fans: available false with a reason" '
import json, sys
for line in open(sys.argv[1] + "/probe-1.txt"):
    if line.startswith("api-fans: "):
        d = json.loads(line.split(": ", 1)[1])
        available, reason, headers = d.get("available"), d.get("reason"), d.get("headers")
        print(f"available={available} reason={reason} headers={headers}")
        sys.exit(0 if available is False and reason and headers == [] else 1)
sys.exit("no api-fans line")'
check "no failed units after the daemon started"          probe-1.txt '^failed units after daemon start: \[\]$'
check "zencurved probe exits 0 (boot 1)"                  probe-1.txt '^probe exit 0$'
check "zencurved probe exits 0 (boot 2)"                  probe-2.txt '^probe exit 0$'
check "probe: this boot's journal readable"               probe-2.txt '^journal \(this boot\): readable'
check "probe: previous boot's journal readable"           probe-2.txt '^journal \(previous boot [0-9a-f-]+\): readable'
check "zc-hw journal query returns boot 1's records"     probe-2.txt '^zc-hw query for previous boot [0-9a-f]{32}: [1-9][0-9]* kernel records'
check_py "probe: previous boot is boot 1" '
import re, sys
d = sys.argv[1]
b1 = re.search(r"^boot id: ([0-9a-f-]+)", open(d + "/probe-1.txt").read(), re.M).group(1)
prev = re.search(r"^journal \(previous boot ([0-9a-f-]+)\)", open(d + "/probe-2.txt").read(), re.M).group(1)
print(f"boot 1 {b1}, previous of boot 2 {prev}")
sys.exit(b1.replace("-", "") != prev.replace("-", ""))'
check "module k10temp loaded"                             probe-1.txt '^module k10temp loaded'
check "module msr loaded"                                 probe-1.txt '^module msr loaded'
check "unit: KillMode=mixed"                              probe-1.txt '^KillMode=mixed$'
check "unit: Delegate=yes"                                probe-1.txt '^Delegate=yes$'
check "unit: DelegateSubgroup=ctl"                        probe-1.txt '^DelegateSubgroup=ctl$'
check "unit: WatchdogSec=60"                              probe-1.txt '^WatchdogUSec=1min$'
check "daemon runs in .../zencurved.service/ctl"          probe-1.txt '^daemon cgroup /zencurve\.slice/zencurved\.service/ctl$'
check "unit cgroup holds no process"                      probe-1.txt '^unit cgroup procs: \[\]$'
check "unit file: LimitNOFILE=65536"                      probe-1.txt '^unit file: LimitNOFILE=65536$'
check "running daemon: open files limit 65536"            probe-1.txt '^daemon limits: Max open files +65536 +65536 +files'
check "watchdog: same pid, active 80 s after start"       probe-1.txt '^after 80 s: pid ([0-9]+) -> \1, active, watchdog timeouts: 0$'
check "SIGKILL: active again within 20 s, NRestarts +1"   probe-1.txt '^after SIGKILL: active after ([0-9]|1[0-9]|20)s, NRestarts delta 1$'
check "restarted daemon back in .../ctl"                  probe-1.txt '^restarted cgroup /zencurve\.slice/zencurved\.service/ctl$'
check_py "restarted daemon answers /api/status"            "$(status_error probe-1.txt restart)"
check "clean stop within 10 s, Result=success"            probe-1.txt '^stop took [0-9]{1,4} ms: .*Result=success'
check "clean stop: exit status 0"                         probe-1.txt '^stop took [0-9]{1,4} ms: .*ExecMainStatus=0'
check "clean stop: no SIGKILL"                            probe-1.txt '^SIGKILL lines since stop: 0$'
check "started again after the stop"                      probe-1.txt '^started again: active$'
check_py "started daemon answers /api/status"              "$(status_error probe-1.txt start)"
check "one binary: zencurved, no separate helper"         probe-1.txt '^zencurve binaries: zencurved $'
check "boot 3: wiped data partition is not mounted"       probe-3.txt '^mountpoint: not mounted$'
check "boot 3: zencurved does not start"                  probe-3.txt '^zencurved: inactive$'
check "boot 3: data-partition message in the journal"     probe-3.txt '^journal: zencurve: the data partition could not be mounted: var-lib-zencurve\.mount .*the tuner cannot run\. Re-flash the stick or check it in another PC\.$'
check "boot 3: data-partition message on tty1"            probe-3.txt '^tty1: .*zencurve: the data partition could not be mounted: var-lib-zencurve\.mount .*Re-flash the stick or check it in another PC\.'
check "boot 1: no acpi_enforce_resources by default"      probe-1.txt '^cmdline lax: no$'
check "boot 1: kernel-option status denied"               probe-1.txt '^kernel-option status before: denied$'
check "boot 1: kernel-option allow succeeds"              probe-1.txt '^kernel-option allow: allowed \(exit 0\)$'
check "boot 1: status allowed afterwards"                 probe-1.txt '^kernel-option status after: allowed$'
check "boot 1: EFI partition not left mounted"            probe-1.txt '^esp mounted after: no$'
check "boot 2: unsigned add-on applied by systemd-stub"   probe-2.txt '^cmdline lax: yes$'
check "boot 2: kernel-option deny succeeds"               probe-2.txt '^kernel-option deny: denied \(exit 0\)$'
check "boot 2: status denied afterwards"                  probe-2.txt '^kernel-option status after: denied$'
check "boot 2: EFI partition not left mounted"            probe-2.txt '^esp mounted after: no$'
check "boot 3: acpi_enforce_resources gone again"         probe-3.txt '^cmdline lax: no$'
check "zencurved's delegated cgroup has cpuset"           probe-1.txt '^unit cgroup /sys/fs/cgroup/zencurve\.slice/zencurved\.service controllers: .*cpuset'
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
