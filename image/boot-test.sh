#!/usr/bin/env bash
# Headless boot test of image/out/zencurve-<version>.img in QEMU + OVMF (Secure Boot off,
# TCG, no KVM needed). Run as root on the build host after build.sh:
#   sudo bash image/boot-test.sh [image]
#
# Scenarios (ZC_SCENARIOS="main stale min nvme big second machines sizes update" selects; default all):
#   main    a 4 GiB USB stick booted twice (grown to 5 GiB in between), the full probe
#           (boot 1 also: the console on tty1, pairing with its code, the local socket, a
#           test run refused); then mprime in a chroot of the image's root; then a boot
#           with the data partition wiped
#   stale   an 8 GiB stick with an old GPT and file systems, the image written over it
#   min     the minimum stick size, and a stick with no room for the data partition
#   nvme    the image on an NVMe disk, booted twice
#   big     a 40 GiB NVMe disk: the data partition stops at 16 GiB; first-boot timing
#   second  the stick plus a second SATA disk that must stay byte-identical
#   machines  the stick booted as PC A, PC B (other SMBIOS UUID and board), PC A again
#   sizes   sticks of 1 GB to 2 GiB: the stress tool install and the space it leaves
#   offline no network: the stress tool archives put into the exchange partition's tools/
#           beforehand are installed from there; then a power cut while it is not mounted
#   hires   the console on tty1 on a 2560x1440 display: screenshot, its QR decoded
#   update  a 40 GiB NVMe disk on the previous image (ZC_UPDATE_FROM), updated in place by
#           image/update.sh (ZC_UPDATE_SH) after its refusals: data, pairing, machine kept
# Test-only additions come in through SMBIOS (io.systemd.stub.kernel-cmdline-extra,
# honoured by systemd-stub with Secure Boot off): the serial console on ttyS0 and a debug
# shell on ttyS1, which the probes drive. The image itself is unchanged.
# Evidence (serial logs, probe output, partition tables, mprime) goes to image/out/boot-test/.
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
for p in qemu-system-x86 ovmf python3 curl gdisk fdisk dosfstools e2fsprogs ntfs-3g zbar-tools sqlite3; do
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

# The main probe: probe-head.sh, (boot 1 only: the console probe), probe-tail.sh.
cat >"$work/probe-head.sh" <<'EOF'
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
# repart's own output by identifier, not unit: repart often runs before journald, and then
# its lines reach the journal without the unit field (-u finds nothing).
echo "## repart"; journalctl -b -t systemd-repart --no-pager -o cat
# How repart ran (the image's drop-in adds --discard=no) and whether anything was discarded:
# with discards on, repart logs them (or that the storage cannot) and mkfs.ext4 prints
# "Discarding device blocks".
echo "repart ExecStart: $(systemctl show systemd-repart -p ExecStart --value)"
echo "repart output lines: $(journalctl -b -t systemd-repart -o cat | wc -l)"
echo "repart lines mentioning discard: $(journalctl -b -t systemd-repart -o cat | grep -ci discard)"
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
echo "## zc-torture"
ls -l /usr/bin/zc-torture
st_rc=0; zc-torture --self-test >/run/zc-torture-selftest.log 2>&1 || st_rc=$?
tail -n 5 /run/zc-torture-selftest.log
echo "zc-torture self-test exit $st_rc"
run_rc=0; zc-torture --duration 10 >/run/zc-torture-run.log 2>&1 || run_rc=$?
grep -E '^zct (start|end)' /run/zc-torture-run.log | cut -c1-300
echo "zc-torture run exit $run_rc"
# The benchmark (Workload::Bench): a bench record with a rate for every CPU; a CPU count
# other than the expected one is refused (exit 13).
ncpu=$(nproc)
bench_rc=0; zc-torture --bench --duration 12 --expect-cpus "$ncpu" >/run/zc-bench.log 2>&1 || bench_rc=$?
grep -E '^zct (bench|end)' /run/zc-bench.log | cut -c1-400
echo "zc-torture bench exit $bench_rc (nproc $ncpu)"
wrong_rc=0; zc-torture --bench --duration 2 --expect-cpus $((ncpu + 1)) >/run/zc-bench-wrong.log 2>&1 || wrong_rc=$?
echo "zc-torture wrong --expect-cpus exit $wrong_rc: $(head -n 1 /run/zc-bench-wrong.log | cut -c1-200)"
# Diagnostics are signed: an unsigned request is refused.
echo "diagnostics unsigned: $(http /api/diagnostics | head -n 1)"
# The tool fetcher downloads only once there is a network: no download warning before the
# DHCP lease (monotonic journal times).
lease=$(journalctl -b -o short-monotonic -u systemd-networkd --no-pager | grep -m1 'DHCPv4 address' | sed -nE 's/^\[ *([0-9.]+)\].*/\1/p')
first_warn=$(journalctl -b -o short-monotonic -u zencurved --no-pager | grep -m1 -E 'WARN .*fetching ' | sed -nE 's/^\[ *([0-9.]+)\].*/\1/p')
echo "fetcher: DHCP lease at ${lease:-none} s, first download warning at ${first_warn:-none} s"
journalctl -b -o short-monotonic -u zencurved --no-pager | grep -E 'stress tools: (waiting for the network|the network is up)' | cut -c1-200
help_rc=0; help=$(zencurved --help 2>&1) || help_rc=$?
echo "help: $(printf '%s\n' "$help" | head -n 1) (exit $help_rc)"
# Per-boot state the daemon keeps in /run/zencurve must survive its restarts (no
# RuntimeDirectory=), and the kernel-option tool is asked once per boot, not per start.
echo "unit RuntimeDirectory: [$(systemctl show zencurved -p RuntimeDirectory --value)]"
echo "kernel-option cache: $(cat /run/zencurve/kernel-option.state 2>&1)"
ko_calls() { journalctl -b -t zencurve-kernel-option -o cat | grep -c '^status' || true; }
ko_before=$(ko_calls)
touch /run/zencurve/boot-test-marker
stop_post() { systemctl show zencurved -p ExecStopPost --value | grep -o 'code=[a-z]* ; status=[0-9A-Za-z/]*'; }
# The store (and the telemetry history) as a fresh process finds it after a SIGKILL and
# after a clean stop: the files are copied while no daemon runs (checked on the host after
# this boot), next to what the API reported just before.
api_body() { http "$1" | sed '1,/^$/d' | tr -d '\n'; }
store_api() { echo "store api $1: events $(api_body '/api/events?tail=1000') machines $(api_body /api/machines)"; }
store_snap() {
    mkdir -p "/var/lib/zencurve/store-snap/$1" &&
        cp /var/lib/zencurve/zencurve.db* /var/lib/zencurve/telemetry.db* "/var/lib/zencurve/store-snap/$1/"
}
# Fan control (I10): the Super I/O drivers the daemon modprobes itself must ship in the
# image; in QEMU none binds, so /api/fans is unavailable with a reason and nothing fails.
for m in nct6775 nct6775-core it87 nct6683 asus-ec-sensors; do
    echo "module file $m: $(modinfo -n "$m" 2>&1)"
done
echo "api-fans: $(http /api/fans | sed '1,/^$/d' | tr -d '\n')"
echo "failed units after daemon start: [$(systemctl --failed --no-legend --plain | tr '\n' ' ')]"
echo "ui: $(http / | grep -c zencurve) lines mention zencurve"
echo "app.js: $(http /app.js | grep -i '^content-type:')"
# The QR reader's WebAssembly module (web/vendor/zxing-wasm): served as application/wasm,
# byte for byte, under a CSP that lets the page compile it.
timeout 20 bash /run/zc-http.sh /vendor/zxing-wasm/zxing_reader.wasm >/run/zc-wasm.resp
wasm_head=$(sed '/^\r$/q' /run/zc-wasm.resp | wc -c)
echo "wasm status: $(head -n 1 /run/zc-wasm.resp | tr -d '\r')"
echo "wasm $(sed '/^\r$/q' /run/zc-wasm.resp | tr -d '\r' | grep -i '^content-type:')"
echo "wasm $(sed '/^\r$/q' /run/zc-wasm.resp | tr -d '\r' | grep -i '^content-security-policy:')"
echo "wasm body: $(tail -c +$((wasm_head + 1)) /run/zc-wasm.resp | wc -c) bytes, sha256 $(tail -c +$((wasm_head + 1)) /run/zc-wasm.resp | sha256sum | cut -d' ' -f1)"
echo "index $(http / | sed '/^$/q' | grep -i '^content-security-policy:')"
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
store_api kill
systemctl kill -s KILL zencurved
# Between the kill and the restart (RestartSec=5s) ExecStopPost (release-fans) has run.
for i in $(seq 100); do [ "$(systemctl show zencurved -p SubState --value)" = auto-restart ] && break; sleep 0.1; done
store_snap kill
echo "release-fans after SIGKILL: $(stop_post)"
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
store_api stop
t0=$(date +%s%N); systemctl stop zencurved; t1=$(date +%s%N)
store_snap stop
echo "stop took $(( (t1 - t0) / 1000000 )) ms: $(systemctl show zencurved -p Result -p ExecMainCode -p ExecMainStatus | tr '\n' ' ')"
echo "SIGKILL lines since stop: $(journalctl -u zencurved --since "@$since" -o cat | grep -c SIGKILL)"
echo "release-fans after stop: $(stop_post)"
systemctl start zencurved
echo "started again: $(systemctl is-active zencurved)"
api_status start
echo "marker after restarts: $(ls /run/zencurve/boot-test-marker 2>&1)"
echo "kernel-option status calls: $ko_before at start, $(ko_calls) after kill, restart, stop and start"
journalctl -b -u zencurved --no-pager -o short-monotonic | tail -n 15
echo "## getty"; for t in tty1 tty2; do echo "getty@$t $(systemctl is-active getty@$t)"; done
systemctl show getty@tty2 -p ExecStart
echo "## binaries"
echo "zencurve binaries: $(ls /usr/bin /usr/sbin /usr/local/bin | grep -E '^(zencurve|zc-)' | tr '\n' ' ')"
EOF
cat >"$work/probe-tail.sh" <<'EOF'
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
EOF

# The kernel-option round trip (appended to the probes of the boot pairs that test it):
# with no add-on, allow it; booted with it, deny it again.
cat >"$work/kopt.sh" <<'EOF'
echo "## kernel-option"
if grep -qw 'acpi_enforce_resources=lax' /proc/cmdline; then lax=yes action=deny; else lax=no action=allow; fi
echo "cmdline lax: $lax"
echo "kernel-option status before: $(/usr/lib/zencurve/kernel-option status 2>&1)"
out=$(/usr/lib/zencurve/kernel-option "$action" 2>&1) && rc=0 || rc=$?
echo "kernel-option $action: $out (exit $rc)"
echo "kernel-option status after: $(/usr/lib/zencurve/kernel-option status 2>&1)"
root_disk=$(lsblk -n -o PKNAME "$(findmnt -n -o SOURCE /)")
esp=$(lsblk -l -n -p -o NAME,PARTTYPE "/dev/$root_disk" | awk 'tolower($2) == "c12a7328-f81f-11d2-ba4b-00a0c93ec93b" { print $1; exit }')
echo "esp: $esp, mounted after: $(findmnt -n -S "$esp" >/dev/null && echo yes || echo no)"
EOF

# Short probe for the layout scenarios: root, data partition, other disks.
cat >"$work/light.sh" <<'EOF'
export SYSTEMD_PAGER= SYSTEMD_COLORS=0
for i in $(seq 150); do
    [ "$(systemctl is-active zencurved)" = active ] && findmnt -n /var/lib/zencurve >/dev/null && break
    sleep 1
done
root_disk=$(lsblk -n -o PKNAME "$(findmnt -n -o SOURCE /)")
echo "root: $(findmnt -n -o SOURCE,FSTYPE /) on disk $root_disk"
echo "data: $(findmnt -n -o SOURCE,FSTYPE /var/lib/zencurve || echo 'not mounted')"
data_dev=$(readlink -f /dev/zencurve-data || true)
echo "data link: $data_dev on disk $(lsblk -n -o PKNAME "$data_dev" 2>/dev/null)"
if [ -n "$data_dev" ] && [ "$(lsblk -n -o PKNAME "$data_dev" 2>/dev/null)" = "$root_disk" ]; then
    echo "data on root disk: yes"
else
    echo "data on root disk: no"
fi
echo "zencurved: $(systemctl is-active zencurved)"
lsblk -n -o NAME,SIZE,PARTLABEL,FSTYPE,SERIAL,MOUNTPOINTS
df -B1M --output=target,size /var/lib/zencurve | tail -n 1
echo "## repart"
journalctl -b -t systemd-repart -o cat --no-pager |
    grep -E 'wiped|discard|Adding new partition|Growing|Writing new partition table|formatted as|No changes'
echo "repart ExecStart: $(systemctl show systemd-repart -p ExecStart --value)"
echo "repart output lines: $(journalctl -b -t systemd-repart -o cat | wc -l)"
echo "repart lines mentioning discard: $(journalctl -b -t systemd-repart -o cat | grep -ci discard)"
# How long the data partition takes on this boot: repart (create or grow, mkfs), fsck,
# mount. Monotonic journal timestamps of PID 1's unit messages. No _PID=1 match: repart
# starts before journald, so PID 1's "Starting" line reaches the journal through kmsg.
journalctl -b -o short-monotonic --no-pager |
    sed -nE 's/^\[ *([0-9.]+)\] [^ ]+ systemd\[1\]: (Starting systemd-repart\.service|Finished systemd-repart\.service|Mounted var-lib-zencurve\.mount).*/\1 \2/p' |
    awk '/^[0-9.]+ Starting/ { s = $1 } /^[0-9.]+ Finished/ { f = $1 } /^[0-9.]+ Mounted/ { m = $1 }
         END { if (s != "" && m != "") printf "data partition timing: repart started %.3f s, finished %.3f s, mounted %.3f s: %.3f s from repart start to the mount\n", s, f, m, m - s
               else print "data partition timing: not found" }'
others=""
for src in $(findmnt -rn -o SOURCE | grep '^/dev/' | sed 's/\[.*//' | sort -u); do
    d=$(lsblk -n -o PKNAME "$src" 2>/dev/null || true)
    [ -n "$d" ] && [ "$d" != "$root_disk" ] && others="$others $src"
done
echo "mounted from other disks: [${others# }]"
echo "failed units: [$(systemctl --failed --no-legend --plain | tr '\n' ' ')]"
EOF

# The daemon API from the debug shell: requests over bash's /dev/tcp, pairing and request
# signatures (docs/api.md, Auth) with openssl, the local socket (the console's) with perl,
# the image's only client for a Unix socket; screendumps and key presses from the host.
cat >"$work/apifn.sh" <<'EOF'
cat >/run/zc-req.sh <<'REQ'
exec 3<>/dev/tcp/127.0.0.1/80
{
    printf '%s %s HTTP/1.0\r\nHost: 127.0.0.1\r\n' "$1" "$2"
    [ -n "$3" ] && printf 'Authorization: %s\r\n' "$3"
    if [ -n "$4" ]; then
        printf 'Content-Type: application/json\r\nContent-Length: %s\r\n\r\n%s' "${#4}" "$4"
    else
        printf '\r\n'
    fi
} >&3
cat <&3
REQ
cat >/run/zc-local.pl <<'LOCAL'
use strict;
use warnings;
use IO::Socket::UNIX;
my ($method, $path, $body) = @ARGV;
$body //= '';
my $s = IO::Socket::UNIX->new(Peer => '/run/zencurve/local.sock') or die "connect: $!\n";
my $len = length $body;
my $type = $len ? "Content-Type: application/json\r\nContent-Length: $len\r\n" : '';
print $s "$method $path HTTP/1.0\r\nHost: localhost\r\n$type\r\n$body";
local $/;
my $answer = <$s>;
print $answer // '';
LOCAL
req() { timeout 20 bash /run/zc-req.sh "$@" | tr -d '\r'; }
local_req() { LC_ALL=C timeout 20 perl /run/zc-local.pl "$@" | tr -d '\r'; }
body() { sed '1,/^$/d' | tr -d '\n'; }
nl='
'
hex() { printf '%s' "$1" | od -An -v -tx1 | tr -d ' \n'; }
sha256() { printf '%s' "$1" | openssl dgst -sha256 -r | cut -d' ' -f1; }
hmac() { printf '%s' "$2" | openssl dgst -sha256 -mac HMAC -macopt "hexkey:$1" -r | cut -d' ' -f1; }
signed() { # method target [body]: the whole answer; uses $did and $K
    local clock epoch ms counter sig
    clock=$(req GET /api/status | body | grep -oE '"clock":\{[^}]*\}')
    epoch=$(printf '%s' "$clock" | grep -oE '"epoch":"[0-9a-f]+"' | cut -d'"' -f4)
    ms=$(printf '%s' "$clock" | grep -oE '"ms":[0-9]+' | cut -d: -f2)
    counter=$(date +%s%3N)
    sig=$(hmac "$K" "zc1${nl}$1${nl}$2${nl}${counter}${nl}${epoch}${nl}${ms}${nl}$(sha256 "${3:-}")")
    req "$1" "$2" "ZC1 $did:$counter:$epoch:$ms:$sig" "${3:-}"
}
signed_get() { signed GET "$1" | body; }
tty1_code() { tr -s ' ' </dev/vcs1 | grep -oE '[A-Z2-7]{4}(-[A-Z2-7]{4}){4}' | head -n 1; }
# Pairs device $1 with the pairing code read off tty1, as the UI does from the QR; sets
# did, K and paired_code.
pair() {
    local code="" S Sh id cn mac answer sn confirm i
    for i in $(seq 60); do
        code=$(tty1_code)
        [ -n "$code" ] && break
        sleep 2
    done
    S=$(printf '%s' "$code" | tr -d -); Sh=$(hex "$S")
    id=$(sha256 "zc-pair-id-v1${nl}$S" | cut -c1-16)
    cn=$(openssl rand -hex 16)
    mac=$(hmac "$Sh" "zc-pair-v1${nl}${id}${nl}${cn}${nl}$1")
    answer=$(req POST /api/pair "" "{\"pairing_id\":\"$id\",\"client_nonce\":\"$cn\",\"name\":\"$1\",\"mac\":\"$mac\"}" | body)
    echo "pair: $answer"
    did=$(printf '%s' "$answer" | grep -oE '"device_id":"[0-9a-f]{16}"' | cut -d'"' -f4)
    sn=$(printf '%s' "$answer" | grep -oE '"server_nonce":"[0-9a-f]{32}"' | cut -d'"' -f4)
    K=$(hmac "$Sh" "zc-device-key-v1${nl}${cn}${nl}${sn}")
    confirm=$(printf '%s' "$answer" | grep -oE '"confirm":"[0-9a-f]{64}"' | cut -d'"' -f4)
    if [ -n "$did" ] && [ "$confirm" = "$(hmac "$K" "zc-pair-confirm-v1${nl}${did}")" ]; then
        echo "pair confirm: ok"
    else
        echo "pair confirm: failed"
    fi
    echo "device: $did key $K"
    paired_code=$code
}
# "screendump NAME" (tty1-<boot>-NAME.png) or "key QCODE" (pressed on tty1): done by drive()
# on the host, which answers on this shell's input.
host() {
    echo "ZC-HOST-$((6 * 7)) $1 $2"
    read -r -t 120 _ || echo "host $1 $2: no answer"
}
EOF

# Boot 1, with the real daemon up again after its restarts: zencurve-console on tty1 shows
# the daemon's pairing code and its QR (screendump, decoded on the host), a device pairs
# with the code read off tty1, the console then hides the code and shows a fresh one on
# `q`. The local socket (the console's way in) is root's only and the only place of
# GET /api/console. A test run (POST /api/check) without a usable SMU is refused at once.
cat >"$work/console.sh" <<'EOF'
echo "## console"
tty1() { tr -s ' ' </dev/vcs1; }
console_pid() { systemctl show zencurve-console -p MainPID --value; }
local_code() { local_req GET /api/console | body | grep -oE '"code":"[^"]*"' | cut -d'"' -f4; }
# Screendump $1 while tty1 and the daemon agree on the code, before and after it (the
# daemon replaces its code every 5 minutes; the console reads it every 5 s).
capture() {
    local i a b t u
    for i in 1 2 3 4; do
        a=$(local_code); t=$(tty1_code)
        host screendump "$1"
        u=$(tty1_code); b=$(local_code)
        [ -n "$a" ] && [ "$a" = "$t" ] && [ "$t" = "$u" ] && [ "$u" = "$b" ] && break
        sleep 6
    done
    echo "tty1 code ($1): ${u:-none}"
    echo "api-console ($1): $(local_req GET /api/console | body)"
}
for i in $(seq 60); do [ -n "$(tty1_code)" ] && break; sleep 1; done
cpid=$(console_pid)
echo "console: $(systemctl is-active zencurve-console), pid $cpid, cgroup $(sed -n 's/^0:://p' "/proc/$cpid/cgroup"), tty $(readlink "/proc/$cpid/fd/0")"
echo "local.sock: $(stat -c '%a %U:%G %F' /run/zencurve/local.sock 2>&1)"
answer=$(LC_ALL=C setpriv --reuid=65534 --regid=65534 --clear-groups perl /run/zc-local.pl GET /api/status 2>&1 | head -n 1)
echo "local.sock as nobody: ${answer:-no answer}"
echo "api-console over TCP: $(http /api/console | head -n 1)"
capture qr
pair zcprobe1
echo "api-devices: $(signed_get /api/devices)"
# A Diagnostics request makes zencurved write its readable copy to the exchange partition,
# mounted only for that moment.
echo "api-diagnostics signed: $(signed GET /api/diagnostics | head -n 1)"
sleep 5
for i in $(seq 20); do findmnt -n /run/zencurve/exchange >/dev/null || break; sleep 1; done
echo "exchange mounted after the diagnostics request: $(findmnt -n /run/zencurve/exchange >/dev/null && echo yes || echo no)"
spec='{"cores":[0,1],"co":{"0":-5},"mode":"each","keep_others":false,"workload":{"kind":"stress","spec":{"backend":"zencurve","mode":"avx2","fft":"small"},"shape":"sustained"},"minutes":1}'
dpid=$(main_pid)
t0=$(date +%s%N)
answer=$(local_req POST /api/check "$spec")
t1=$(date +%s%N)
echo "api-check local: $(printf '%s\n' "$answer" | head -n 1) after $(( (t1 - t0) / 1000000 )) ms: $(printf '%s\n' "$answer" | body)"
answer=$(signed POST /api/check "$spec")
echo "api-check signed: $(printf '%s\n' "$answer" | head -n 1): $(printf '%s\n' "$answer" | body)"
echo "api-checks: $(http /api/checks | sed '1,/^$/d' | tr -d '\n')"
echo "after the test requests: zencurved $(systemctl is-active zencurved), pid $dpid -> $(main_pid)"
# The console reads /api/console every 5 s: the device appears, the code goes.
for i in $(seq 30); do tty1 | grep -q 'devices paired' && break; sleep 1; done
echo "tty1 after pairing: $(tty1 | grep -oE '[0-9]+ of [0-9]+ devices paired' | head -n 1), code shown: $([ -n "$(tty1_code)" ] && echo yes || echo no)"
host screendump paired
host key q
for i in $(seq 15); do [ -n "$(tty1_code)" ] && break; sleep 1; done
capture q
echo "tty1 after q names the device: $(tty1 | grep -c zcprobe1)"
echo "used code: $paired_code"
echo "console at the end: pid $cpid -> $(console_pid), $(systemctl is-active zencurve-console), NRestarts=$(systemctl show zencurve-console -p NRestarts --value)"
EOF

echo 'echo "ZC-PROBE-$((6 * 7))-END"' >"$work/end.sh"
cat "$work/probe-head.sh" "$work/probe-tail.sh" "$work/kopt.sh" "$work/end.sh" >"$work/probe.sh"
cat "$work/probe-head.sh" "$work/apifn.sh" "$work/console.sh" "$work/probe-tail.sh" "$work/kopt.sh" \
    "$work/end.sh" >"$work/probe-1.sh"
cat "$work/light.sh" "$work/end.sh" >"$work/probe-light.sh"
cat "$work/light.sh" "$work/kopt.sh" "$work/end.sh" >"$work/probe-nvme.sh"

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

# Waits for multi-user and a little settling, runs the probe through the debug shell on
# ttyS1 (doing the screendumps and key presses it asks for with host()), takes a screendump
# of tty1, then powers the VM off from inside.
drive() {
    python3 - "$@" <<'EOF'
import json, os, re, socket, sys, time
serial, shell, probe, out, timeout, qemu, settle, qmp, png = sys.argv[1:10]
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
time.sleep(int(settle))
# QEMU's monitor: screendumps and key presses.
q = socket.socket(socket.AF_UNIX)
q.connect(qmp)
mon = q.makefile("rwb")
mon.readline()
def monitor(execute, **arguments):
    mon.write(json.dumps({"execute": execute, "arguments": arguments}).encode() + b"\n")
    mon.flush()
    while True:
        reply = json.loads(mon.readline())
        if "return" in reply or "error" in reply:
            return reply
monitor("qmp_capabilities")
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
asked = re.compile(rb"ZC-HOST-42 (screendump|key|quit) ([a-z0-9_-]+)\r?\n")
done = 0
while b"ZC-PROBE-42-END" not in buf:
    chunk = s.recv(65536)
    if not chunk:
        sys.exit("debug shell closed")
    buf += chunk
    acts = asked.findall(buf)
    for action, arg in acts[done:]:
        if action == b"screendump":
            monitor("screendump", filename=f"{png[:-4]}-{arg.decode()}.png", format="png")
        elif action == b"key":
            monitor("send-key", keys=[{"type": "qcode", "data": arg.decode()}])
        else:
            # A pulled plug: QEMU exits at once, nothing in the VM gets to react.
            open(out, "wb").write(ansi.sub(b"", buf).replace(b"\r", b""))
            mon.write(json.dumps({"execute": "quit"}).encode() + b"\n")
            mon.flush()
            sys.exit(0)
        s.sendall(b"ok\n")
    done = len(acts)
open(out, "wb").write(ansi.sub(b"", buf).replace(b"\r", b""))
# What tty1 shows at the end, as the owner's screen would.
monitor("screendump", filename=png, format="png")
q.close()
# Keep the connection until QEMU closes it at power-off; ask again if nothing happens
# (input sent just before the client disconnects can get lost).
s.settimeout(60)
for _ in range(4):
    try:
        s.sendall(b"systemctl poweroff\n")
        while s.recv(65536):
            pass
        break  # closed: the VM is gone
    except socket.timeout:
        continue
    except (ConnectionResetError, BrokenPipeError):
        break
EOF
}

# The default stick: disk.img as USB mass storage behind an xHCI controller.
usb_stick() {
    echo -device qemu-xhci,id=xhci \
        -drive "if=none,id=stick,format=raw,file=$1" \
        -device usb-storage,bus=xhci.0,drive=stick,bootindex=1
}

boot() { # name [probe script [settle seconds [qemu disk arguments...]]]
    local n=$1 probe=${2:-$work/probe.sh} settle=${3:-45}
    shift $(($# < 3 ? $# : 3))
    local disks=("$@")
    ((${#disks[@]})) || read -ra disks <<<"$(usb_stick "$work/disk.img")"
    log "boot $n"
    qemu-system-x86_64 \
        -machine q35 -accel tcg -cpu max -smp 4 -m 2048 \
        -uuid "$vm_uuid" "${vm_smbios[@]}" \
        -qmp unix:"$work/qmp-$n.sock",server=on,wait=off \
        -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
        -drive if=pflash,format=raw,file="$work/vars.fd" \
        "${disks[@]}" \
        "${vm_net[@]}" "${vm_display[@]}" \
        -device i6300esb \
        -smbios "type=11,value=io.systemd.stub.kernel-cmdline-extra=console=ttyS0 systemd.debug_shell=ttyS1" \
        -display none -no-reboot \
        -serial file:"$work/serial-$n.log" \
        -serial unix:"$work/shell-$n.sock",server=on,wait=off &
    local qemu=$!
    if ! drive "$work/serial-$n.log" "$work/shell-$n.sock" "$probe" "$work/probe-$n.txt" \
        "$boot_timeout" "$qemu" "$settle" "$work/qmp-$n.sock" "$work/tty1-$n.png"; then
        kill "$qemu" 2>/dev/null || true
        sed 's/\x1b\[[0-9;?]*[A-Za-z]//g; s/\r//g' "$work/serial-$n.log" >"$evidence/serial-$n.log" || true
        die "boot $n failed, serial log in $evidence/serial-$n.log"
    fi
    timeout 300 tail --pid="$qemu" -f /dev/null || { kill "$qemu"; die "boot $n: no power-off"; }
    sed 's/\x1b\[[0-9;?]*[A-Za-z]//g; s/\r//g' "$work/serial-$n.log" >"$evidence/serial-$n.log"
    cp "$work/probe-$n.txt" "$evidence/"
    cp "$work/tty1-$n.png" "$work/tty1-$n-"*.png "$evidence/" 2>/dev/null || true
}
# The VM's SMBIOS identity (system UUID, board): the machine-profile scenario changes it.
vm_uuid=7a1e5d0c-3c2b-4f4e-9a51-2b6e0c1d9f00
vm_smbios=()
# Its network: user-mode NAT with DHCP (the offline scenario has none).
vm_net=(-netdev user,id=net0 -device virtio-net-pci,netdev=net0)
# Its display: QEMU's default (standard VGA, the kernel picks 1280x800); the hires scenario
# offers 2560x1440 through the display's EDID.
vm_display=()

part_named() { # disk device, GPT partition name -> its partition device
    sfdisk -d "$1" | awk -v n="name=\"$2\"" 'index($0, n) { print $1; exit }'
}

# A pinned stress tool archive (crates/zc-stress/src/tools.rs: MPRIME or Y_CRUNCHER), fetched
# into the tool cache once and checked against its sha256 -> its path.
tool_archive() {
    local url sha tarball
    read -r url sha < <(python3 - "$repo/crates/zc-stress/src/tools.rs" "$1" <<'EOF'
import re, sys
src = open(sys.argv[1]).read()
url = re.search(sys.argv[2] + r'_URL: &str =\s*"([^"]+)"', src).group(1)
sha = re.search(sys.argv[2] + r'_SHA256: &str =\s*"([0-9a-f]{64})"', src).group(1)
print(url, sha)
EOF
)
    tarball=$tool_cache/${url##*/}
    mkdir -p "$tool_cache"
    [[ -f $tarball ]] || { curl -fsSL -o "$tarball.part" "$url" && mv "$tarball.part" "$tarball"; }
    echo "$sha  $tarball" | sha256sum -c --quiet >&2 || die "$tarball does not match the pinned sha256"
    echo "$tarball"
}

# The exchange partition as any PC sees it: the GPT entry, the FAT (fsck.fat -n: errors or a
# dirty bit), the label and every file, with the two README files.
exchange_audit() { # name, disk file
    local start size loop out rc
    read -r start size < <(sfdisk --json "$2" | python3 -c '
import json, sys
p = [x for x in json.load(sys.stdin)["partitiontable"]["partitions"] if x.get("name") == "zencurve-exchange"]
print(p[0]["start"], p[0]["size"]) if p else print(0, 0)')
    {
        sfdisk --json "$2" | python3 -c '
import json, sys
for x in json.load(sys.stdin)["partitiontable"]["partitions"]:
    if x.get("name") == "zencurve-exchange":
        print("entry: %s, type %s, attrs %s, %d bytes" % (x["name"], x["type"], x.get("attrs", "none"), x["size"] * 512))'
        if ((start > 0)); then
            loop=$(losetup --find --show --read-only --offset $((start * 512)) --sizelimit $((size * 512)) "$2")
            rc=0; out=$(fsck.fat -n "$loop" 2>&1) || rc=$?
            echo "fsck.fat -n exit $rc"
            printf '%s\n' "$out"
            echo "label: $(fatlabel "$loop" 2>&1)"
            echo "type: $(blkid -p -o value -s VERSION "$loop")"
            losetup -d "$loop"
            echo "## files"
            MTOOLS_SKIP_CHECK=1 mdir -i "$2@@$((start * 512))" -b -/ ::
            echo "## README.txt"
            MTOOLS_SKIP_CHECK=1 mtype -i "$2@@$((start * 512))" ::README.txt | tr -d '\r'
            echo "## tools/README.txt"
            MTOOLS_SKIP_CHECK=1 mtype -i "$2@@$((start * 512))" ::tools/README.txt | tr -d '\r'
        fi
    } >"$evidence/exchange-$1.txt" 2>&1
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

# Open the store snapshots of boot 1 with a fresh SQLite (WAL replayed on open).
store_check() {
    local dev mnt=$work/datamnt
    dev=$(losetup --find --show --partscan --read-only "$work/disk.img")
    mkdir -p "$mnt"
    mount -o ro,noload "$(part_named "$dev" zencurve-data)" "$mnt"
    rm -rf "$work/store-snap"
    cp -r "$mnt/store-snap" "$work/store-snap"
    umount "$mnt"
    losetup -d "$dev"
    for s in kill stop; do
        echo "$s: $(sqlite3 "$work/store-snap/$s/zencurve.db" 'PRAGMA integrity_check; SELECT count(*) FROM events; SELECT count(*) FROM machines;' 2>&1 | tr '\n' ' ')"
        echo "telemetry $s: $(sqlite3 "$work/store-snap/$s/telemetry.db" 'PRAGMA integrity_check; SELECT count(*) FROM samples; SELECT count(*) FROM boots;' 2>&1 | tr '\n' ' ')"
        ls -l "$work/store-snap/$s"
    done >"$evidence/store-integrity.txt"
}

# ZC_SCENARIOS selects scenarios (default: all); checks of skipped ones print SKIP.
scenarios=" ${ZC_SCENARIOS:-main stale min nvme big second machines sizes offline hires update} "
want() { [[ $scenarios == *" $1 "* ]]; }

if want main; then
boot 1 "$work/probe-1.sh"
# The pairing QR on tty1, decoded from the screendumps as a phone camera would: before the
# first device, and after `q` with one.
zbarimg --raw -q "$evidence/tty1-1-qr.png" >"$evidence/qr-1.txt" 2>&1 || true
zbarimg --raw -q "$evidence/tty1-1-q.png" >"$evidence/qr-1-q.txt" 2>&1 || true
store_check
exchange_audit main1 "$work/disk.img"
# The same stick contents on a bigger stick: repart must grow the data partition and
# x-systemd.growfs the ext4 inside it.
truncate -s 5G "$work/disk.img"
boot 2
log "mprime in the image's root"
mprime_check
# Wipe the data partition (GPT entry kept) for boot 3.
dev=$(losetup --find --show --partscan "$work/disk.img")
blkdiscard -f "$(part_named "$dev" zencurve-data)"
losetup -d "$dev"
boot 3 "$work/probe-missing.sh"
for n in 1 2; do
    sed -n '/^## zencurved-probe$/,/^probe exit/p' "$evidence/probe-$n.txt" >"$evidence/zencurved-probe-$n.txt"
done
fi

# What firmware sees before the first boot: the primary GPT header and entries are valid,
# and so is the backup header its AlternateLBA points to (UEFI 2.x §5.3.2: firmware reads
# the backup from there, not from the last LBA of the disk).
# The data partition is created up to this size (SizeMaxBytes= in 50-zencurve-data.conf).
data_cap=$((16 * 1024 * 1024 * 1024))
gpt_check() { # disk file -> lines: GPT validity, where the disk ends, the data partition
    python3 - "$1" "$data_cap" <<'EOF'
import os, struct, sys, zlib
f = open(sys.argv[1], "rb")
cap = int(sys.argv[2])
def header(lba):
    f.seek(lba * 512)
    h = f.read(512)
    if h[:8] != b"EFI PART":
        return None
    size, = struct.unpack("<I", h[12:16])
    crc, = struct.unpack("<I", h[16:20])
    if zlib.crc32(h[:16] + b"\0\0\0\0" + h[20:size]) != crc:
        return None
    my, alt, first, last = struct.unpack("<QQQQ", h[24:56])
    entries, count, esize, ecrc = struct.unpack("<QIII", h[72:92])
    f.seek(entries * 512)
    table = f.read(count * esize)
    if zlib.crc32(table) != ecrc:
        return None
    return my, alt, h[56:72], ecrc, last, [table[i:i + esize] for i in range(0, len(table), esize)]
p = header(1)
if not p:
    sys.exit("primary GPT invalid")
b = header(p[1])
if not b or b[1] != 1 or b[2] != p[2] or b[3] != p[3]:
    sys.exit(f"backup GPT at LBA {p[1]} invalid or not matching")
print(f"primary GPT valid, backup at LBA {p[1]} valid")
print(f"disk ends at LBA {os.path.getsize(sys.argv[1]) // 512 - 1}")
parts = {e[56:128].decode("utf-16-le").rstrip("\0"): struct.unpack("<QQ", e[32:48]) for e in p[5]}
parts.pop("", None)
if "zencurve-data" in parts and "zencurve-root" in parts:
    # The data partition is made from the free space behind the image's partitions (ESP,
    # root, exchange). With the cap reached, repart leaves the rest in between: the data
    # partition ends up at the end of the disk.
    start, end = parts.pop("zencurve-data")
    size, free = (end - start + 1) * 512, (p[4] - max(e for _, e in parts.values())) * 512
    print(f"zencurve-data: {size} bytes at LBA {start}, free behind the image {free} bytes, "
          f"expected min(free, {cap}) = {min(free, cap)} bytes")
EOF
}
gpt_audit() { # name, disk file: the tools' view, for the evidence
    {
        echo "## gpt_check"; gpt_check "$2" || true
        echo "## sgdisk -v"; sgdisk -v "$2" || true
        echo "## sfdisk --json"; sfdisk --json "$2" || true
    } >"$evidence/gpt-$1.txt" 2>&1
}
img_bytes=$(stat -c %s "$img")
gpt_audit image "$img"
exchange_audit image "$img"
# The main stick after its boots (5 GiB; the data partition grown in boot 2).
if want main; then gpt_audit main "$work/disk.img"; fi

# A stick that carried another GPT (backup header at its end) and file systems: an old
# FAT32 partition where the image goes and an old ext4 file system exactly where the data
# partition will be created. Written the way imaging tools write (the image over the start,
# the rest untouched).
if want stale; then
log "scenario: an 8 GiB stick with an old GPT and file systems"
stale=$work/stale.img
rm -f "$stale"
truncate -s 8G "$stale"
data_lba=$(sfdisk --json "$img" | python3 -c '
import json, sys
p = json.load(sys.stdin)["partitiontable"]["partitions"]
end = max(x["start"] + x["size"] for x in p)
print((end + 7) // 8 * 8)')
sgdisk -o -n "1:2048:$((data_lba - 1))" -t 1:0700 -c 1:old-fat \
    -n "2:$data_lba:0" -t 2:8300 -c 2:old-ext4 "$stale" >/dev/null
dev=$(losetup --find --show --partscan "$stale")
mkfs.vfat -F 32 -n OLDFAT "${dev}p1" >/dev/null
mkfs.ext4 -q -F -L old-ext4 "${dev}p2"
losetup -d "$dev"
dd if="$img" of="$stale" bs=4M conv=notrunc,fsync status=none
gpt_audit stale-before "$stale"
boot stale "$work/probe-light.sh" 5 $(usb_stick "$stale")
gpt_audit stale-after "$stale"
fi

# The smallest stick the layout runs on: the image plus the data partition's minimum
# (256 MiB). And one with no room for the data partition at all.
if want min; then
log "scenario: minimum size ($((img_bytes / 1048576 + 256)) MiB) and too small ($((img_bytes / 1048576)) MiB)"
cp "$img" "$work/min.img"
truncate -s $((img_bytes + 256 * 1048576)) "$work/min.img"
boot min "$work/probe-light.sh" 5 $(usb_stick "$work/min.img")
gpt_audit min-after "$work/min.img"
cp "$img" "$work/small.img"
boot small "$work/probe-missing.sh" 5 $(usb_stick "$work/small.img")
fi

# An internal NVMe SSD instead of a stick: root found through the initrd's nvme driver,
# data partition created and grown, kernel-option writes this disk's ESP, reboot.
if want nvme; then
log "scenario: NVMe"
cp "$img" "$work/nvme.img"
truncate -s 4G "$work/nvme.img"
nvme=(-drive "if=none,id=nvm,format=raw,file=$work/nvme.img" -device nvme,serial=ZCNVME,drive=nvm,bootindex=1)
boot nvme1 "$work/probe-nvme.sh" 5 "${nvme[@]}"
boot nvme2 "$work/probe-nvme.sh" 5 "${nvme[@]}"
gpt_audit nvme "$work/nvme.img"
fi

# A disk much larger than the cap (a 40 GiB NVMe SSD, sparse): the data partition stops at
# exactly 16 GiB, the backup GPT still goes to the disk's end, and the first boot's time
# from repart's start to the data mount is printed. The drive passes discards through, as
# a real SSD does, so repart's and mkfs's discards run.
if want big; then
log "scenario: a 40 GiB NVMe disk (data partition capped at 16 GiB)"
cp "$img" "$work/big.img"
truncate -s 40G "$work/big.img"
big=(-drive "if=none,id=big,format=raw,discard=unmap,file=$work/big.img" -device nvme,serial=ZCBIG,drive=big,bootindex=1)
boot big "$work/probe-light.sh" 5 "${big[@]}"
gpt_audit big "$work/big.img"
fi

# A second disk in the PC (SATA): GPT with an ESP, an NTFS partition and a partition that
# is even named zencurve-data. Two boots must leave it byte-identical, nothing mounted.
if want second; then
log "scenario: a second disk in the PC"
other=$work/other.img
rm -f "$other"
truncate -s 2G "$other"
sgdisk -o -n 1:1MiB:+100MiB -t 1:EF00 -c 1:"EFI system partition" \
    -n 2:0:+1GiB -t 2:0700 -c 2:"Basic data partition" \
    -n 3:0:0 -t 3:8300 -c 3:zencurve-data "$other" >/dev/null
dev=$(losetup --find --show --partscan "$other")
mkfs.vfat -F 32 -n SYSTEM "${dev}p1" >/dev/null
mkntfs -Q -F -L Windows "${dev}p2" >/dev/null 2>&1
mkfs.ext4 -q -F -L zencurve-data "${dev}p3"
mkdir -p "$work/othermnt"
mount "${dev}p1" "$work/othermnt"
mkdir -p "$work/othermnt/EFI/Microsoft/Boot"
echo "not a boot manager" >"$work/othermnt/EFI/Microsoft/Boot/bootmgfw.efi"
umount "$work/othermnt"
losetup -d "$dev"
before=$(sha256sum <"$other" | cut -d' ' -f1)
cp "$img" "$work/stick2.img"
truncate -s 4G "$work/stick2.img"
second=($(usb_stick "$work/stick2.img") -device ahci,id=ahci
    -drive "if=none,id=other,format=raw,file=$other" -device ide-hd,bus=ahci.0,drive=other,serial=OTHERDISK)
boot second1 "$work/probe-light.sh" 5 "${second[@]}"
boot second2 "$work/probe-light.sh" 5 "${second[@]}"
gpt_audit second "$work/stick2.img"
after=$(sha256sum <"$other" | cut -d' ' -f1)
{
    echo "before: $before"
    echo "after:  $after"
    if [[ $before == "$after" ]]; then echo "identical: yes"; else echo "identical: no"; fi
} >"$evidence/other-disk.txt"
fi

# Machine profiles (I11): the same stick in a PC with another SMBIOS system UUID and board
# gets a second profile without the first one's settings; the first PC gets its own back.
# The setting: the next session's config of profile A (coarse_step 3; the default is 5),
# written into A's profile directory while the daemon is stopped.
cat >"$work/machine.sh" <<'EOF'
export SYSTEMD_PAGER= SYSTEMD_COLORS=0
cat >/run/zc-http.sh <<'HTTP'
exec 3<>/dev/tcp/127.0.0.1/80
printf 'GET %s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$1" >&3
cat <&3
HTTP
body() { timeout 10 bash /run/zc-http.sh "$1" | tr -d '\r' | sed '1,/^$/d' | tr -d '\n'; }
active() { for i in $(seq 120); do [ "$(systemctl is-active zencurved)" = active ] && sleep 2 && return; sleep 1; done; }
active
echo "api-machines: $(body /api/machines)"
echo "api-config: $(body /api/config)"
echo "profiles on the stick: $(ls /var/lib/zencurve/machines | tr '\n' ' ')"
if [ "$label" = A1 ]; then
    # The profile's directory is created only when something is saved, and its key (16
    # random hex digits) is not served. With the daemon stopped (store checkpointed), every
    # 16-hex-digit run in the store file is a candidate; the profile is the only machine.
    systemctl stop zencurved
    ls -la /var/lib/zencurve
    keys=$(cat /var/lib/zencurve/zencurve.db /var/lib/zencurve/zencurve.db-wal 2>/dev/null |
        grep -aoE '[0-9a-f]{16,}' | awk 'length == 16' | sort -u)
    echo "profile key candidates: $(echo $keys)"
    for k in $keys; do
        mkdir -p "/var/lib/zencurve/machines/$k"
        printf '{"coarse_step": 3}\n' >"/var/lib/zencurve/machines/$k/config.json"
    done
    systemctl start zencurved
    active
    echo "api-config after: $(body /api/config)"
fi
EOF
# Stick sizes: is there room for the stress tools (fetched and unpacked on the data
# partition), with space left for the database and journal? The daemon fetches them at
# every start until they verify; here the install is redone from scratch with the daemon
# stopped, while the free space is sampled every 0.2 s.
cat >"$work/size.sh" <<'EOF'
export SYSTEMD_PAGER= SYSTEMD_COLORS=0
cat >/run/zc-http.sh <<'HTTP'
exec 3<>/dev/tcp/127.0.0.1/80
printf 'GET %s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$1" >&3
cat <&3
HTTP
body() { timeout 10 bash /run/zc-http.sh "$1" | tr -d '\r' | sed '1,/^$/d' | tr -d '\n'; }
avail() { df -B1 --output=avail /var/lib/zencurve | tail -n 1 | tr -d ' '; }
for i in $(seq 120); do [ "$(systemctl is-active zencurved)" = active ] && break; sleep 1; done
echo "data partition: $(df -B1 --output=size /var/lib/zencurve | tail -n 1 | tr -d ' ') bytes"
systemctl stop zencurved
rm -rf /var/lib/zencurve/tools
sync
echo "avail before: $(avail)"
(while :; do avail; sleep 0.2; done) >/run/zc-avail.log &
sampler=$!
systemctl start zencurved
t=0
while [ $t -lt 600 ]; do
    n=$(body /api/status | grep -o '"state":"verified"' | wc -l)
    [ "$n" -ge 3 ] && break
    sleep 2; t=$((t + 2))
done
sleep 1
kill $sampler
echo "tools verified: $n after ${t}s"
echo "tools: $(body /api/status | grep -o '"tools":\[[^]]*\]')"
echo "avail minimum: $(sort -n /run/zc-avail.log | head -n 1)"
sync
echo "avail after: $(avail)"
du -sb /var/lib/zencurve/tools /var/lib/zencurve/tools/* /var/lib/zencurve/journal /var/lib/zencurve/zencurve.db* 2>/dev/null
echo "journald: $(journalctl -b -u systemd-journald -o cat | grep 'System Journal' | tail -n 1)"
EOF
if want sizes; then
# 1GB: a stick sold as 1 GB (10^9 bytes, the smallest size the README names).
for s in 1GB:1000000000 1GiB:1073741824 1.5GiB:1610612736 2GiB:2147483648; do
    IFS=: read -r label bytes <<<"$s"
    log "scenario: a $label stick, stress tool install"
    cp "$img" "$work/size.img"
    truncate -s "$bytes" "$work/size.img"
    cat "$work/size.sh" "$work/end.sh" >"$work/probe-size$label.sh"
    boot "size$label" "$work/probe-size$label.sh" 5 $(usb_stick "$work/size.img")
    gpt_audit "size$label" "$work/size.img"
done
fi

if want machines; then
log "scenario: machine profiles"
cp "$img" "$work/machines.img"
truncate -s 4G "$work/machines.img"
for b in A1:7a1e5d0c-3c2b-4f4e-9a51-2b6e0c1d9f00:ZC-BOARD-A B:3b9d47a2-61c8-4e0f-8d25-5a7f90c1e6b4:ZC-BOARD-B \
    A2:7a1e5d0c-3c2b-4f4e-9a51-2b6e0c1d9f00:ZC-BOARD-A; do
    IFS=: read -r label vm_uuid board <<<"$b"
    vm_smbios=(-smbios "type=2,manufacturer=zencurve-test,product=$board")
    { echo "label=$label"; cat "$work/machine.sh" "$work/end.sh"; } >"$work/probe-m$label.sh"
    boot "m$label" "$work/probe-m$label.sh" 5 $(usb_stick "$work/machines.img")
done
gpt_audit machines "$work/machines.img"
vm_uuid=7a1e5d0c-3c2b-4f4e-9a51-2b6e0c1d9f00
vm_smbios=()
fi

# A 2560x1440 monitor: the console fills it (the kernel takes the display's preferred mode
# from its EDID); its screenshot and QR as at 1280x800.
cat >"$work/hires.sh" <<'EOF'
export SYSTEMD_PAGER= SYSTEMD_COLORS=0
for i in $(seq 120); do [ -n "$(tty1_code)" ] && break; sleep 1; done
sleep 6
echo "console: $(systemctl is-active zencurve-console)"
echo "framebuffer: $(cat /sys/class/graphics/fb0/virtual_size 2>&1) $(cat /sys/class/graphics/fb0/name 2>&1)"
echo "tty1 size: $(stty -F /dev/tty1 size 2>&1)"
echo "tty1 code: $(tty1_code)"
host screendump qr
echo "api-console: $(local_req GET /api/console | body)"
EOF
if want hires; then
log "scenario: the console at 2560x1440"
cp "$img" "$work/hires.img"
truncate -s 4G "$work/hires.img"
cat "$work/apifn.sh" "$work/hires.sh" "$work/end.sh" >"$work/probe-hires.sh"
vm_display=(-vga none -device VGA,edid=on,xres=2560,yres=1440,vgamem_mb=64)
boot hires "$work/probe-hires.sh" 5 $(usb_stick "$work/hires.img")
vm_display=()
zbarimg --raw -q "$evidence/tty1-hires-qr.png" >"$evidence/qr-hires.txt" 2>&1 || true
python3 - "$evidence/tty1-hires-qr.png" >"$evidence/png-hires.txt" <<'PNG'
import struct, sys
h = open(sys.argv[1], "rb").read(24)
print("screenshot: %dx%d" % struct.unpack(">II", h[16:24]))
PNG
fi

# No network at all: the two pinned archives are put into the exchange partition's tools/
# beforehand, as a user copies them there on another PC. zencurved must install them from
# there without trying a download and must not leave the partition mounted; a pulled plug
# then must leave its FAT clean.
cat >"$work/offline.sh" <<'EOF'
export SYSTEMD_PAGER= SYSTEMD_COLORS=0
for i in $(seq 150); do [ "$(systemctl is-active zencurved)" = active ] && break; sleep 1; done
# (A line a minute: the host gives up on a probe that stays silent for 5 minutes.)
t=0
while [ $t -lt 900 ]; do
    n=$(req GET /api/status | body | grep -o '"state":"verified"' | wc -l)
    [ "$n" -ge 3 ] && break
    [ $((t % 60)) -eq 0 ] && echo "waiting for the tools: $n verified after ${t}s"
    sleep 2; t=$((t + 2))
done
echo "network interfaces: $(ls /sys/class/net | tr '\n' ' ')"
echo "tools verified: $(req GET /api/status | body | grep -o '"state":"verified"' | wc -l) after ${t}s"
echo "tools: $(req GET /api/status | body | grep -o '"tools":\[[^]]*\]')"
echo "download attempts: $(journalctl -b -u zencurved -o cat | grep -cE 'fetching (mprime|y-cruncher)')"
journalctl -b -u zencurved -o cat --no-pager | grep -iE 'stress tools|exchange|mprime|y-cruncher' | cut -c1-220
for i in $(seq 30); do findmnt -n /run/zencurve/exchange >/dev/null || break; sleep 1; done
echo "exchange mounted at the end: $(findmnt -n /run/zencurve/exchange >/dev/null && echo yes || echo no)"
host quit now
EOF
if want offline; then
log "scenario: no network, the stress tool archives on the exchange partition"
cp "$img" "$work/offline.img"
truncate -s 4G "$work/offline.img"
ex_start=$(sfdisk --json "$work/offline.img" | python3 -c '
import json, sys
print([x["start"] for x in json.load(sys.stdin)["partitiontable"]["partitions"] if x.get("name") == "zencurve-exchange"][0])')
for t in MPRIME Y_CRUNCHER; do
    MTOOLS_SKIP_CHECK=1 mcopy -i "$work/offline.img@@$((ex_start * 512))" "$(tool_archive "$t")" ::tools/
done
exchange_audit offline-before "$work/offline.img"
cat "$work/apifn.sh" "$work/offline.sh" >"$work/probe-offline.sh"
vm_net=(-nic none)
boot offline "$work/probe-offline.sh" 5 $(usb_stick "$work/offline.img")
vm_net=(-netdev user,id=net0 -device virtio-net-pci,netdev=net0)
exchange_audit offline "$work/offline.img"
fi

# In-place update (image/update.sh, a development tool, not officially supported yet): a
# 40 GiB NVMe disk runs the previous image, gets a paired device, tools and a marker; the
# disk file then goes through update.sh on a loop device (the image region rewritten, the
# GPT rebuilt with the old data partition entry); the new image must boot with everything
# kept and nothing recreated. Before the update the store also gets a tuning session and
# test runs written by the previous image's daemon (seed_old_store): the new daemon must
# migrate that store and serve them. ZC_UPDATE_SH: the update script; ZC_UPDATE_FROM: the
# previous image.
update_sh=${ZC_UPDATE_SH:-$image_dir/update.sh}
update_from=${ZC_UPDATE_FROM:-$image_dir/out/zencurve-fcaaf20.img}
# The previous image's own daemon, run with --simulate on this host (restarted after each
# simulated crash, exit 86, as the machine would reboot), runs a tuning session to its end
# and three test runs: two that pass, one at an offset the simulated core cannot hold (it
# crashes the machine). Those rows (sessions, test_log, mce_events, checks) go into the
# update disk's store as this machine's, as if it had made them before the update (in QEMU
# the daemon refuses sessions and test runs: no Curve Optimizer). Without a local socket in
# the previous daemon (older than the console), nothing is seeded and the checks that need
# it SKIP. $1: the update disk file.
seed_old_store() {
    local root=$work/seed-root sim=$work/seed-sim mnt=$work/seed-data dev pid i body state db m
    local slog=$evidence/update-seed-sim.log
    rm -rf "$sim" "$work/old-zencurved"
    mkdir -p "$root" "$sim" "$mnt"
    dev=$(losetup --find --show --partscan --read-only "$update_from")
    mount -o ro -t erofs "$(part_named "$dev" zencurve-root)" "$root"
    cp "$root/usr/bin/zencurved" "$work/old-zencurved"
    umount "$root"
    losetup -d "$dev"
    : >"$slog"
    sim_req() {
        curl -s --max-time 20 --unix-socket "$sim/run/local.sock" -X "$1" "http://localhost$2" \
            ${3:+-H 'Content-Type: application/json' --data "$3"}
    }
    sim_start() {
        "$work/old-zencurved" --simulate "$sim" --listen 127.0.0.1:0 >>"$slog" 2>&1 &
        pid=$!
        for i in $(seq 100); do sim_req GET /api/status >/dev/null && break; sleep 0.1; done
    }
    # The daemon is up again after a simulated crash; another exit ends the seeding.
    sim_alive() {
        kill -0 "$pid" 2>/dev/null && return 0
        local rc=0
        wait "$pid" || rc=$?
        echo "simulated daemon exit $rc" >>"$slog"
        [[ $rc == 86 ]] || return 1
        sim_start
    }
    daemon_state() { sim_req GET /api/status | python3 -c 'import json, sys; print(json.load(sys.stdin)["daemon"]["state"])' 2>/dev/null; }
    last_state() { sim_req GET /api/checks | python3 -c 'import json, sys; c = json.load(sys.stdin)["checks"]; print(c[0]["state"] if c else "none")' 2>/dev/null; }
    sim_start
    if sim_req GET /api/status >/dev/null; then
        for i in $(seq 100); do [[ $(daemon_state) == idle ]] && break; sleep 0.2; done
        echo "simulated POST /api/session/start: $(sim_req POST /api/session/start '{}')" >>"$slog"
        for i in $(seq 600); do
            sim_alive || break
            state=$(daemon_state)
            [[ $state == complete || $state == quarantined || $state == error ]] && break
            sleep 0.5
        done
        echo "simulated session: $state" >>"$slog"
        echo "simulated /api/results: $(sim_req GET /api/results)" >>"$slog"
        for body in \
            '{"cores":[0,1],"co":{"0":-5},"mode":"each","workload":{"kind":"stress","spec":{"backend":"zencurve","mode":"avx2","fft":"small"},"shape":"sustained"},"minutes":1}' \
            '{"cores":[0,1,2],"co":{"1":-10},"mode":"together","workload":{"kind":"memory"},"minutes":1}' \
            '{"cores":[0],"co":{"0":-50},"mode":"each","workload":{"kind":"stress","spec":{"backend":"zencurve","mode":"avx2","fft":"small"},"shape":"sustained"},"minutes":1}'; do
            echo "simulated POST /api/check: $(sim_req POST /api/check "$body")" >>"$slog"
            for i in $(seq 240); do
                sim_alive || break
                state=$(last_state) && [[ -n $state && $state != running ]] && break
                sleep 0.5
            done
            echo "simulated run: $state" >>"$slog"
        done
    fi
    kill -TERM "$pid" 2>/dev/null || true
    wait "$pid" || true
    [[ -f $sim/zencurve.db ]] && [[ $(sqlite3 "$sim/zencurve.db" "SELECT count(*) FROM checks WHERE state != 'running'" 2>/dev/null) -gt 0 ]] || {
        log "update: the previous daemon made no test runs (see update-seed-sim.log): nothing seeded"
        return 0
    }
    dev=$(losetup --find --show --partscan "$1")
    mount "$(part_named "$dev" zencurve-data)" "$mnt"
    db=$mnt/zencurve.db
    local before
    before=$(sqlite3 "$db" 'SELECT (SELECT count(*) FROM checks) + (SELECT count(*) FROM sessions)')
    m=$(sqlite3 "$db" 'SELECT id FROM machines ORDER BY id LIMIT 1')
    # Both stores were made by the same daemon, so their tables have the same columns in the
    # same order; ids are kept (this store has no sessions and no runs of its own).
    if [[ $before == 0 ]]; then
        sqlite3 "$db" "ATTACH '$sim/zencurve.db' AS sim;
            BEGIN;
            INSERT INTO main.sessions SELECT * FROM sim.sessions WHERE status != 'running';
            UPDATE main.sessions SET machine = $m;
            INSERT INTO main.test_log SELECT * FROM sim.test_log WHERE session IN (SELECT id FROM main.sessions);
            INSERT INTO main.mce_events SELECT * FROM sim.mce_events;
            INSERT INTO main.checks SELECT * FROM sim.checks WHERE state != 'running';
            UPDATE main.checks SET machine = $m;
            COMMIT;" 2>>"$slog"
    fi
    {
        echo "seeded: $(sqlite3 "$db" 'SELECT count(*) FROM checks') test runs into a store with $before, ids $(sqlite3 "$db" "SELECT group_concat(id, ' ') FROM checks")"
        echo "seeded runs: $(sqlite3 "$db" "SELECT group_concat(id || ':' || state, ' ') FROM checks")"
        echo "seeded sessions: $(sqlite3 "$db" "SELECT group_concat(id || ':' || status, ' ') FROM sessions"), test_log rows $(sqlite3 "$db" 'SELECT count(*) FROM test_log')"
        echo "schema before: $(sqlite3 "$db" 'SELECT max(version) FROM schema_migrations')"
        echo "checks columns before: $(sqlite3 "$db" "SELECT group_concat(name, ' ') FROM pragma_table_info('checks')")"
        echo "integrity before: $(sqlite3 "$db" 'PRAGMA integrity_check')"
    } >"$evidence/update-seed.txt"
    umount "$mnt"
    losetup -d "$dev"
}
# The store after the updated boot, opened by a fresh SQLite (its WAL replayed on a copy).
store_after_update() { # update disk file
    local mnt=$work/seed-data dev db=$work/upd-store/zencurve.db
    dev=$(losetup --find --show --partscan --read-only "$1")
    mount -o ro,noload "$(part_named "$dev" zencurve-data)" "$mnt"
    rm -rf "$work/upd-store"
    mkdir -p "$work/upd-store"
    cp "$mnt"/zencurve.db* "$work/upd-store/"
    umount "$mnt"
    losetup -d "$dev"
    {
        echo "integrity after: $(sqlite3 "$db" 'PRAGMA integrity_check')"
        echo "schema after: $(sqlite3 "$db" 'SELECT max(version) FROM schema_migrations')"
        echo "checks columns after: $(sqlite3 "$db" "SELECT group_concat(name, ' ') FROM pragma_table_info('checks')")"
        echo "checks after: $(sqlite3 "$db" 'SELECT count(*) FROM checks'), curve_shaper_json null: $(sqlite3 "$db" 'SELECT count(*) FROM checks WHERE curve_shaper_json IS NULL' 2>&1)"
        echo "sessions after: $(sqlite3 "$db" "SELECT group_concat(id || ':' || status, ' ') FROM sessions"), test_log rows $(sqlite3 "$db" 'SELECT count(*) FROM test_log')"
    } >"$evidence/update-store-after.txt" 2>&1
}
# update.sh refuses, before writing or saving anything: a wrong sha256, a partition instead
# of the disk, a disk with its data partition mounted, a disk without a zencurve-data
# partition (the plain image on a loop device). $1: the update disk's loop device.
update_refusals() {
    local dev=$1 sum plain before after data
    sum=$(sha256sum "$img" | cut -d' ' -f1)
    data=$(part_named "$dev" zencurve-data)
    fingerprint() { { sfdisk -d "$dev"; head -c 512M "$dev"; } | sha256sum | cut -c1-16; }
    refused() { # label, update.sh arguments
        local label=$1 rc=0 out
        shift
        out=$(cd "$work" && bash "$update_sh" "$@" 2>&1) || rc=$?
        echo "refused $label: exit $rc: $(printf '%s\n' "$out" | grep '^UPDATE: ' | tail -n 1)"
    }
    before=$(fingerprint)
    refused "a wrong sha256" --device "$dev" "$img" "$(printf '0%.0s' {1..64})"
    refused "a partition" --device "$data" "$img" "$sum"
    mkdir -p "$work/upd-mnt"
    if mount -o ro,noload "$data" "$work/upd-mnt"; then
        refused "a mounted data partition" --device "$dev" "$img" "$sum"
        umount "$work/upd-mnt"
    fi
    cp "$img" "$work/plain.img"
    plain=$(losetup --find --show --partscan "$work/plain.img")
    refused "a disk without zencurve-data" --device "$plain" "$img" "$sum"
    losetup -d "$plain"
    rm -f "$work/plain.img"
    after=$(fingerprint)
    echo "after the refusals: disk $([ "$before" = "$after" ] && echo unchanged || echo CHANGED), $(find "$work" -maxdepth 1 -name 'zencurve-*-table-*.sfdisk' | wc -l) tables saved"
}
# What both boots of the update record (after apifn.sh).
cat >"$work/api.sh" <<'EOF'
export SYSTEMD_PAGER= SYSTEMD_COLORS=0
for i in $(seq 150); do
    [ "$(systemctl is-active zencurved)" = active ] && findmnt -n /var/lib/zencurve >/dev/null && break
    sleep 1
done
for i in $(seq 300); do
    [ "$(req GET /api/status | body | grep -o '"state":"verified"' | wc -l)" -ge 3 ] && break
    sleep 1
done
echo "zencurved: $(systemctl is-active zencurved)"
echo "data: $(findmnt -n -o SOURCE,FSTYPE /var/lib/zencurve || echo 'not mounted')"
echo "data partuuid: $(lsblk -dno PARTUUID "$(readlink -f /dev/zencurve-data)")"
echo "data fs uuid: $(lsblk -dno UUID "$(readlink -f /dev/zencurve-data)")"
echo "root: $(grep -oE 'root=PARTUUID=[0-9a-f-]+' /proc/cmdline)"
echo "ui_build: $(req GET /api/status | body | grep -oE '"ui_build":"[0-9a-f]+"' | cut -d'"' -f4)"
echo "api-machines: $(req GET /api/machines | body)"
echo "api-checks: $(req GET /api/checks | body)"
# A stored session by id (without it: the session the orchestrator has loaded, none in QEMU).
echo "api-results status: $(req GET "/api/results?session=${seed_session:-1}" | head -n 1)"
echo "api-results: $(req GET "/api/results?session=${seed_session:-1}" | body)"
echo "tools: $(stat -c '%n %i %Y' /var/lib/zencurve/tools/* | tr '\n' ';')"
echo "tools verified: $(req GET /api/status | body | grep -o '"state":"verified"' | wc -l)"
echo "first boot lines: $(journalctl -b -o cat | grep -c 'Detected first boot')"
echo "## repart"
journalctl -b -t systemd-repart -o cat --no-pager |
    grep -E 'wiped|discard|Adding new partition|Growing|Writing new partition table|formatted as|No changes'
echo "repart output lines: $(journalctl -b -t systemd-repart -o cat | wc -l)"
echo "repart created or formatted: $(journalctl -b -t systemd-repart -o cat | grep -cE 'Adding new partition|Formatting future partition|formatted as|wiped file system signatures')"
EOF
cat >"$work/update-before.sh" <<'EOF'
pair boot-test
echo "api-devices: $(signed_get /api/devices)"
marker=$(openssl rand -hex 8)
printf '%s\n' "$marker" >/var/lib/zencurve/zc-update-marker
sync
echo "marker: $marker"
EOF
cat >"$work/update-after.sh" <<'EOF'
echo "marker after: $(cat /var/lib/zencurve/zc-update-marker 2>&1) (want $want_marker)"
echo "api-devices: $(signed_get /api/devices)"
# The console (new in the updated image) lists the device paired before the update.
for i in $(seq 30); do tr -s ' ' </dev/vcs1 | grep -q 'devices paired' && break; sleep 1; done
echo "console: $(systemctl is-active zencurve-console), tty1: $(tr -s ' ' </dev/vcs1 | grep -oE '[0-9]+ of [0-9]+ devices paired' | head -n 1)"
EOF
if want update; then
log "scenario: in-place update ($(basename "$update_from") -> $(basename "$img"))"
if [[ ! -f $update_sh || ! -f $update_from ]]; then
    log "update scenario skipped: $update_sh or $update_from missing (ZC_UPDATE_FROM: an older zencurve-*.img)"
else
    upd=$work/upd.img
    rm -f "$upd"
    truncate -s 40G "$upd"
    dd if="$update_from" of="$upd" bs=4M conv=notrunc status=none
    upd_nvme=(-drive "if=none,id=upd,format=raw,discard=unmap,file=$upd" -device nvme,serial=ZCUPD,drive=upd,bootindex=1)
    cat "$work/apifn.sh" "$work/api.sh" "$work/update-before.sh" "$work/end.sh" >"$work/probe-upd1.sh"
    boot upd1 "$work/probe-upd1.sh" 5 "${upd_nvme[@]}"
    gpt_audit upd-before "$upd"
    seed_old_store "$upd"
    dev=$(losetup --find --show --partscan "$upd")
    update_refusals "$dev" >"$evidence/update-refusals.txt" 2>&1
    {
        echo "loop device $dev"
        rc=0
        (cd "$work" && bash "$update_sh" --device "$dev" "$img" "$(sha256sum "$img" | cut -d' ' -f1)") || rc=$?
        echo "update.sh exit $rc"
        saved=$(find "$work" -maxdepth 1 -name 'zencurve-*-table-*.sfdisk' | head -n 1)
        echo "saved table: $(grep -c ' : start=' "$saved" 2>/dev/null) partitions, $(grep -c 'name="zencurve-data"' "$saved" 2>/dev/null) named zencurve-data"
    } >"$evidence/update.log" 2>&1
    losetup -d "$dev"
    gpt_audit upd-after "$upd"
    exchange_audit upd-after "$upd"
    sfdisk --json "$img" | python3 -c '
import json, sys
p = json.load(sys.stdin)["partitiontable"]["partitions"]
print("new image root: root=PARTUUID=" + [x["uuid"] for x in p if x.get("name") == "zencurve-root"][0].lower())' >>"$evidence/update.log"
    did=$(sed -n 's/^device: \([0-9a-f]*\) key .*/\1/p' "$evidence/probe-upd1.txt")
    K=$(sed -n 's/^device: [0-9a-f]* key \([0-9a-f]*\)$/\1/p' "$evidence/probe-upd1.txt")
    want_marker=$(sed -n 's/^marker: \([0-9a-f]*\)$/\1/p' "$evidence/probe-upd1.txt")
    seed_session=$(sed -n 's/^seeded sessions: \([0-9]*\):.*/\1/p' "$evidence/update-seed.txt" 2>/dev/null)
    { echo "did=$did K=$K want_marker=$want_marker seed_session=$seed_session"; cat "$work/apifn.sh" "$work/api.sh" "$work/update-after.sh" "$work/end.sh"; } >"$work/probe-upd2.sh"
    boot upd2 "$work/probe-upd2.sh" 5 "${upd_nvme[@]}"
    store_after_update "$upd"
fi
fi

fails=0
check() { # description, file, extended regex
    if [[ ! -f $evidence/$2 ]]; then
        printf 'SKIP  %s\n' "$1"
    elif grep -Eq -- "$3" "$evidence/$2"; then
        printf 'PASS  %-52s %s\n' "$1" "$(grep -Em1 -- "$3" "$evidence/$2" | tr -s ' ' | cut -c1-110)"
    else
        printf 'FAIL  %s\n' "$1"; fails=$((fails + 1))
    fi
}
check_py() { # description, evidence file it reads, python program (argv[1] = evidence dir)
    local out
    if [[ ! -f $evidence/$2 ]]; then
        printf 'SKIP  %s\n' "$1"
    elif out=$(python3 -c "$3" "$evidence" 2>&1); then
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
check "/var/lib/zencurve mounted (ext4, partition 4)"     probe-1.txt '^/var/lib/zencurve +/dev/sd[a-z]4 +ext4 +rw'
check "/var/log/journal on the data partition"            probe-1.txt '^/var/log/journal +/dev/sd[a-z]4\[/journal\]'
check "journal persistent: two boots listed (boot 2)"     probe-2.txt '^ *-1 [0-9a-f]{32}'
check "sysctl kernel.panic_on_oops = 1"                   probe-1.txt '^kernel.panic_on_oops = 1'
check "hardware watchdog armed at 20s"                    probe-1.txt '[Ww]atchdog running with a (hardware )?timeout of 20s'
check "reboot watchdog 2min"                              probe-1.txt '^RebootWatchdogUSec=2min'
check "DHCP lease on the wired NIC"                       probe-1.txt 'DHCPv4 address 10\.0\.2\.15'
check "avahi publishes zencurve.local"                    probe-1.txt 'Host name is zencurve\.local'
check "zencurved active, no restarts before the kill"     probe-1.txt '^zencurved active, NRestarts=0 before the kill'
check_py "boot 1: /api/status JSON, state error + reason" probe-1.txt "$(status_error probe-1.txt boot)"
check_py "boot 2: /api/status JSON, state error + reason" probe-2.txt "$(status_error probe-2.txt boot)"
check "GET / serves the UI"                               probe-1.txt '^ui: [1-9][0-9]* lines mention zencurve'
check "/app.js is text/javascript"                        probe-1.txt '^app\.js: [Cc]ontent-[Tt]ype: text/javascript'
check "zxing_reader.wasm: 200"                            probe-1.txt '^wasm status: HTTP/1\.[01] 200 '
check "zxing_reader.wasm: application/wasm"               probe-1.txt '^wasm [Cc]ontent-[Tt]ype: application/wasm$'
check "zxing_reader.wasm: CSP allows wasm-unsafe-eval"    probe-1.txt "^wasm [Cc]ontent-[Ss]ecurity-[Pp]olicy: .*script-src [^;]*'wasm-unsafe-eval'"
check "index page: CSP allows wasm-unsafe-eval"           probe-1.txt "^index [Cc]ontent-[Ss]ecurity-[Pp]olicy: .*script-src [^;]*'wasm-unsafe-eval'"
check_py "zxing_reader.wasm: served byte for byte" probe-1.txt "
import hashlib, re, sys
want = open('$repo/web/vendor/zxing-wasm/zxing_reader.wasm', 'rb').read()
n, sha = re.search(r'^wasm body: (\d+) bytes, sha256 ([0-9a-f]{64})$', open(sys.argv[1] + '/probe-1.txt').read(), re.M).groups()
print(f'{n} bytes, sha256 {sha[:16]}..., repo file {len(want)} bytes')
sys.exit(not (int(n) == len(want) and sha == hashlib.sha256(want).hexdigest()))"
for m in nct6775 nct6775-core it87 nct6683 asus-ec-sensors; do
    check "module $m in /lib/modules"                     probe-1.txt "^module file $m: (/usr)?/lib/modules/[^ ]+/kernel/drivers/hwmon/$m\.ko"
done
check_py "/api/fans: available false with a reason" probe-1.txt '
import json, sys
for line in open(sys.argv[1] + "/probe-1.txt"):
    if line.startswith("api-fans: "):
        d = json.loads(line.split(": ", 1)[1])
        available, reason, headers = d.get("available"), d.get("reason"), d.get("headers")
        print(f"available={available} reason={reason} headers={headers}")
        sensors = d.get("sensors")
        print(f"sensors={sensors}")
        sys.exit(0 if available is False and reason and headers == [] and isinstance(sensors, list) else 1)
sys.exit("no api-fans line")'
check "no failed units after the daemon started"          probe-1.txt '^failed units after daemon start: \[\]$'
check "zencurved probe exits 0 (boot 1)"                  probe-1.txt '^probe exit 0$'
check "zencurved probe exits 0 (boot 2)"                  probe-2.txt '^probe exit 0$'
check "probe: this boot's journal readable"               probe-2.txt '^journal \(this boot\): readable'
check "probe: previous boot's journal readable"           probe-2.txt '^journal \(previous boot [0-9a-f-]+\): readable'
check "zc-hw journal query returns boot 1's records"     probe-2.txt '^zc-hw query for previous boot [0-9a-f]{32}: [1-9][0-9]* kernel records'
check_py "probe: previous boot is boot 1" probe-2.txt '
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
check_py "restarted daemon answers /api/status"            probe-1.txt "$(status_error probe-1.txt restart)"
check "clean stop within 10 s, Result=success"            probe-1.txt '^stop took [0-9]{1,4} ms: .*Result=success'
check "clean stop: exit status 0"                         probe-1.txt '^stop took [0-9]{1,4} ms: .*ExecMainStatus=0'
check "clean stop: no SIGKILL"                            probe-1.txt '^SIGKILL lines since stop: 0$'
check "started again after the stop"                      probe-1.txt '^started again: active$'
check_py "started daemon answers /api/status"              probe-1.txt "$(status_error probe-1.txt start)"
check "zencurved, zc-torture, zencurve-console, no helper" probe-1.txt '^zencurve binaries: zc-torture zencurve-console zencurved $'
check "zencurved --help runs"                             probe-1.txt '^help: usage: zencurved .*\(exit 0\)$'
check "zc-torture installed in /usr/bin"                  probe-1.txt '^-rwxr-xr-x .* /usr/bin/zc-torture$'
check "zc-torture --self-test exits 0"                    probe-1.txt '^zc-torture self-test exit 0$'
check "zc-torture 10 s run ends at its duration"          probe-1.txt '^zct end reason=duration '
check "zc-torture 10 s run exits 0"                       probe-1.txt '^zc-torture run exit 0$'
check "zc-torture --bench exits 0"                        probe-1.txt '^zc-torture bench exit 0 \(nproc [0-9]+\)$'
check_py "zc-torture bench record covers every CPU" probe-1.txt "
import re, sys
t = open(sys.argv[1] + '/probe-1.txt').read()
n = int(re.search(r'^zc-torture bench exit \d+ \(nproc (\d+)\)$', t, re.M).group(1))
rate = re.search(r'^zct bench .*\brate=(\S+)', t, re.M).group(1)
rates = {int(c): float(r) for c, r in (x.split(':') for x in rate.split(','))}
print(f'{n} CPUs, rates {rates}')
sys.exit(not (sorted(rates) == list(range(n)) and all(r > 0 for r in rates.values())))"
check "zc-torture wrong --expect-cpus exits 13"           probe-1.txt '^zc-torture wrong --expect-cpus exit 13: '
check "diagnostics unsigned: 401"                         probe-1.txt '^diagnostics unsigned: HTTP/1\.[01] 401'
check_py "fetcher: no download warning before DHCP" probe-1.txt "
import re, sys
t = open(sys.argv[1] + '/probe-1.txt').read()
lease, warn = re.search(r'^fetcher: DHCP lease at (\S+) s, first download warning at (\S+) s$', t, re.M).groups()
waited = 'waited for the network' if 'stress tools: waiting for the network' in t else 'did not need to wait'
print(f'lease {lease} s, first download warning {warn}; fetcher {waited}')
sys.exit(lease == 'none' or (warn != 'none' and float(warn) < float(lease)))"
check "release-fans exits 0 after a SIGKILL"              probe-1.txt '^release-fans after SIGKILL: code=exited ; status=0'
check "release-fans exits 0 after a clean stop"           probe-1.txt '^release-fans after stop: code=exited ; status=0'
check "unit has no RuntimeDirectory="                     probe-1.txt '^unit RuntimeDirectory: \[\]$'
check "/run/zencurve survives daemon restarts"            probe-1.txt '^marker after restarts: /run/zencurve/boot-test-marker$'
check "kernel-option status cached for the boot"          probe-1.txt '^kernel-option cache: (allowed|denied)$'
check "kernel-option not asked again on restarts"         probe-1.txt '^kernel-option status calls: ([1-9]) at start, \1 after'
check "console: active on tty1, in zencurve.slice"        probe-1.txt '^console: active, pid [0-9]+, cgroup /zencurve\.slice/zencurve-console\.service, tty /dev/tty1$'
check "console: same process to the end, never restarted" probe-1.txt '^console at the end: pid ([0-9]+) -> \1, active, NRestarts=0$'
check "local.sock: mode 0600, owned by root"              probe-1.txt '^local\.sock: 600 root:root socket$'
check "local.sock: no answer for another user"            probe-1.txt '^local\.sock as nobody: (connect: Permission denied|no answer)$'
check "GET /api/console over TCP: 404"                    probe-1.txt '^api-console over TCP: HTTP/1\.[01] 404 '
console_api() { # label: the probe's api-console line as JSON, and what tty1 showed with it
    cat <<EOF
import json, re, sys
d = sys.argv[1]
t = open(d + "/probe-1.txt").read()
api = json.loads(re.search(r"^api-console \($1\): (.*)$", t, re.M).group(1))
shown = re.search(r"^tty1 code \($1\): (\S+)$", t, re.M).group(1)
EOF
}
check_py "console: tty1 shows the daemon's pairing code" probe-1.txt "$(console_api qr)
print(shown, api['code'], api['devices'])
sys.exit(not (shown == api['code'] and api['devices'] == []))"
# (zbarimg's output: the decoded symbols, and its complaints about D-Bus.)
check_py "console: tty1 QR decodes to the pairing URL" qr-1.txt "$(console_api qr)
qr = [l for l in open(d + '/qr-1.txt').read().splitlines() if l.startswith('http')]
print(qr)
sys.exit(not (qr == [api['url']] and qr[0].endswith('/#pair=' + api['code'].replace('-', ''))))"
check "console: a device pairs with the code off tty1"    probe-1.txt '^pair confirm: ok$'
check "console: code hidden once a device is paired"      probe-1.txt '^tty1 after pairing: 1 of 16 devices paired, code shown: no$'
check_py "console: q shows a fresh code and the device" probe-1.txt "$(console_api q)
used = re.search(r'^used code: (\S+)$', t, re.M).group(1)
named = int(re.search(r'^tty1 after q names the device: (\d+)$', t, re.M).group(1))
names = [x['name'] for x in api['devices']]
print(shown, 'used', used, names, 'named on tty1' if named else 'not named on tty1')
sys.exit(not (shown == api['code'] and shown != used and names == ['zcprobe1'] and named))"
check_py "console: QR after q decodes to the new URL" qr-1-q.txt "$(console_api q)
qr = [l for l in open(d + '/qr-1-q.txt').read().splitlines() if l.startswith('http')]
print(qr)
sys.exit(not (qr == [api['url']] and qr[0].endswith('/#pair=' + api['code'].replace('-', ''))))"
check_py "test run without a usable SMU: 412 at once" probe-1.txt "
import json, re, sys
t = open(sys.argv[1] + '/probe-1.txt').read()
status, ms, body = re.search(r'^api-check local: HTTP/1\.[01] (\d+) .*? after (\d+) ms: (.*)$', t, re.M).groups()
error = json.loads(body).get('error')
print(f'{status} after {ms} ms: {error}')
sys.exit(not (status == '412' and error and int(ms) < 10000))"
check "test run from a paired device: 412 too"            probe-1.txt '^api-check signed: HTTP/1\.[01] 412 .*: \{"error":"[^"]+"'
check_py "no test run on record after the refusals" probe-1.txt "
import json, re, sys
d = json.loads(re.search(r'^api-checks: (.*)$', open(sys.argv[1] + '/probe-1.txt').read(), re.M).group(1))
print(d)
sys.exit(not (d.get('checks') == [] and d.get('current') is None))"
check "zencurved unaffected by the refused test runs"     probe-1.txt '^after the test requests: zencurved active, pid ([0-9]+) -> \1$'
for s in kill stop; do
    check_py "store after a $s: intact, nothing lost" store-integrity.txt "
import json, re, sys
d = sys.argv[1]
api = [l for l in open(d + '/probe-1.txt') if l.startswith('store api $s: ')][0]
m = re.match(r'store api $s: events (.*) machines (.*)$', api.strip())
events, machines = len(json.loads(m.group(1))['events']), len(json.loads(m.group(2))['machines'])
db = [l for l in open(d + '/store-integrity.txt') if l.startswith('$s: ')][0].split()
print(f'api: {events} events, {machines} machines; fresh sqlite: {db[1]}, {db[2]} events, {db[3]} machines')
sys.exit(not (db[1] == 'ok' and int(db[2]) >= events and int(db[3]) == machines))"
    check "telemetry history after a $s: intact, rows kept" store-integrity.txt "^telemetry $s: ok [1-9][0-9]* 1 $"
done
# Every disk a scenario booted: the data partition is min(free space behind the root,
# 16 GiB) (within 1 MiB of alignment), and the backup GPT sits at the disk's last LBA.
data_size_check() { # label, gpt evidence name
    check_py "$1: data partition = min(free, 16 GiB), backup GPT at the end" "gpt-$2.txt" "
import re, sys
t = open(sys.argv[1] + '/gpt-$2.txt').read()
z, f, e = map(int, re.search(r'^zencurve-data: (\d+) bytes at LBA \d+, free behind the image (\d+) bytes, expected min\(free, \d+\) = (\d+) bytes$', t, re.M).groups())
b = int(re.search(r'^primary GPT valid, backup at LBA (\d+) valid$', t, re.M).group(1))
d = int(re.search(r'^disk ends at LBA (\d+)$', t, re.M).group(1))
print(f'{z / 2**30:.3f} GiB of {f / 2**30:.3f} GiB free; backup GPT LBA {b}, last LBA {d}')
sys.exit(not (abs(z - e) <= 2**20 and b == d))"
}
data_size_check "main stick (5 GiB)" main
data_size_check "stale stick (8 GiB)" stale-after
data_size_check "minimum stick" min-after
data_size_check "NVMe (4 GiB)" nvme
data_size_check "second-disk stick (4 GiB)" second
data_size_check "machines stick (4 GiB)" machines
data_size_check "big NVMe (40 GiB)" big
check "repart ran with --discard=no (boot 1)"             probe-1.txt '^repart ExecStart: .*argv\[\]=systemd-repart --dry-run=no --discard=no ;.*code=exited ; status=0'
check "repart's output is in the journal (boot 1)"       probe-1.txt '^repart output lines: [1-9][0-9]*$'
check "repart discarded nothing (boot 1)"                 probe-1.txt '^repart lines mentioning discard: 0$'
check "big NVMe: repart ran with --discard=no"            probe-big.txt '^repart ExecStart: .*argv\[\]=systemd-repart --dry-run=no --discard=no ;.*code=exited ; status=0'
check "big NVMe: data partition created"                  probe-big.txt '^Adding new partition [0-9]+ to partition table\.$'
check "big NVMe: repart's output is in the journal"       probe-big.txt '^repart output lines: [1-9][0-9]*$'
check "big NVMe: no discard although the disk supports it" probe-big.txt '^repart lines mentioning discard: 0$'
check "big NVMe: data partition exactly 16 GiB"           gpt-big.txt '^zencurve-data: 17179869184 bytes '
check "big NVMe: sgdisk finds no problems"                gpt-big.txt '^No problems found'
check "big NVMe: data mounted from the NVMe disk"         probe-big.txt '^data: /dev/nvme0n1p4 ext4$'
check "big NVMe: zencurved active"                        probe-big.txt '^zencurved: active$'
check "big NVMe: no failed units"                         probe-big.txt '^failed units: \[\]$'
check_py "big NVMe: first boot, repart start to data mount" probe-big.txt "
import re, sys
t = open(sys.argv[1] + '/probe-big.txt').read()
m = re.search(r'^data partition timing: repart started ([0-9.]+) s, finished ([0-9.]+) s, mounted ([0-9.]+) s', t, re.M)
s, f, mo = map(float, m.groups())
print(f'{mo - s:.1f} s from repart start to the mount (repart itself {f - s:.1f} s)')"
for label in 1GB 1GiB 1.5GiB 2GiB; do
    data_size_check "$label stick" "size$label"
    check "$label stick: all three tools verified"        "probe-size$label.txt" '^tools verified: 3 '
    check_py "$label stick: 200 MB left after the tools" "probe-size$label.txt" "
import sys
lines = dict(l.split(': ', 1) for l in open(sys.argv[1] + '/probe-size$label.txt') if ': ' in l)
before, low, after = (int(lines[k]) for k in ('avail before', 'avail minimum', 'avail after'))
print(f'free before {before / 1e6:.0f} MB, at peak {low / 1e6:.0f} MB, after {after / 1e6:.0f} MB')
sys.exit(after < 200e6)"
done
check_py "machines: one machine, current, on first boot" probe-mA1.txt '
import json, sys
m = [json.loads(l.split(": ", 1)[1]) for l in open(sys.argv[1] + "/probe-mA1.txt") if l.startswith("api-machines: ")][0]["machines"]
print([(x["id"], x["current"], x["board"]["name"]) for x in m])
sys.exit(not (len(m) == 1 and m[0]["current"] is True))'
check_py "machines: A's setting applied on A" probe-mA1.txt '
import json, sys
c = [json.loads(l.split(": ", 1)[1]) for l in open(sys.argv[1] + "/probe-mA1.txt") if l.startswith("api-config after: ")][0]["config"]
print("coarse_step", c["coarse_step"])
sys.exit(c["coarse_step"] != 3)'
check_py "machines: other board gets a second profile" probe-mB.txt '
import json, sys
d = sys.argv[1]
def machines(f):
    return [json.loads(l.split(": ", 1)[1]) for l in open(d + f) if l.startswith("api-machines: ")][0]["machines"]
a = [x["id"] for x in machines("/probe-mA1.txt") if x["current"]][0]
m = machines("/probe-mB.txt")
cur = [x["id"] for x in m if x["current"]]
print("A", a, "machines", [(x["id"], x["current"]) for x in m])
sys.exit(not (len(m) == 2 and cur and cur[0] != a))'
check_py "machines: A's setting not applied on B" probe-mB.txt '
import json, sys
c = [json.loads(l.split(": ", 1)[1]) for l in open(sys.argv[1] + "/probe-mB.txt") if l.startswith("api-config: ")][0]["config"]
print("coarse_step", c["coarse_step"])
sys.exit(c["coarse_step"] == 3)'
check_py "machines: back on A, A's profile and setting" probe-mA2.txt '
import json, sys
d = sys.argv[1]
def lines(f, p):
    return [json.loads(l.split(": ", 1)[1]) for l in open(d + f) if l.startswith(p)][0]
a = [x["id"] for x in lines("/probe-mA1.txt", "api-machines: ")["machines"] if x["current"]][0]
m = lines("/probe-mA2.txt", "api-machines: ")["machines"]
cur = [x["id"] for x in m if x["current"]]
c = lines("/probe-mA2.txt", "api-config: ")["config"]
print("A", a, "current", cur, "machines", len(m), "coarse_step", c["coarse_step"])
sys.exit(not (len(m) == 2 and cur == [a] and c["coarse_step"] == 3))'
check "boot 3: wiped data partition is not mounted"       probe-3.txt '^mountpoint: not mounted$'
check "boot 3: zencurved does not start"                  probe-3.txt '^zencurved: inactive$'
check "boot 3: data-partition message in the journal"     probe-3.txt '^journal: zencurve: the data partition could not be mounted: var-lib-zencurve\.mount .*the tuner cannot run\. Re-flash the stick or check it in another PC\.$'
check "boot 3: data-partition message on tty1"            probe-3.txt '^tty1: .*zencurve: the data partition could not be mounted: var-lib-zencurve\.mount .*Re-flash the stick or check it in another PC\.'
check "boot 1: no acpi_enforce_resources by default"      probe-1.txt '^cmdline lax: no$'
check "boot 1: kernel-option status denied"               probe-1.txt '^kernel-option status before: denied$'
check "boot 1: kernel-option allow succeeds"              probe-1.txt '^kernel-option allow: allowed \(exit 0\)$'
check "boot 1: status allowed afterwards"                 probe-1.txt '^kernel-option status after: allowed$'
check "boot 1: EFI partition not left mounted"            probe-1.txt '^esp: /dev/[a-z0-9]+1, mounted after: no$'
check "boot 2: unsigned add-on applied by systemd-stub"   probe-2.txt '^cmdline lax: yes$'
check "boot 2: kernel-option deny succeeds"               probe-2.txt '^kernel-option deny: denied \(exit 0\)$'
check "boot 2: status denied afterwards"                  probe-2.txt '^kernel-option status after: denied$'
check "boot 2: EFI partition not left mounted"            probe-2.txt '^esp: /dev/[a-z0-9]+1, mounted after: no$'
check "image: GPT valid for firmware as built"            gpt-image.txt '^primary GPT valid, backup at LBA [0-9]+ valid$'
check "image: sgdisk finds no problems"                   gpt-image.txt '^No problems found'
check "stale stick: firmware-visible GPT valid before boot" gpt-stale-before.txt '^primary GPT valid, backup at LBA [0-9]+ valid$'
check "stale stick: boots, zencurved active"              probe-stale.txt '^zencurved: active$'
check "stale stick: data partition fills the 8 GiB"       probe-stale.txt '7\.[0-9]G +zencurve-data +ext4'
check "stale stick: stale signatures wiped by repart"     probe-stale.txt 'wiped file system signatures from future partition'
check "stale stick: data mounted from the new partition"  probe-stale.txt '^data: /dev/sd[a-z]4 ext4$'
check "stale stick: GPT repaired, backup at the end"      gpt-stale-after.txt '^No problems found'
check "stale stick: no failed units"                      probe-stale.txt '^failed units: \[\]$'
check "minimum stick: data partition created"             probe-min.txt '^data: /dev/sd[a-z]4 ext4$'
check "minimum stick: zencurved active"                   probe-min.txt '^zencurved: active$'
check "minimum stick: GPT valid after first boot"         gpt-min-after.txt '^No problems found'
check "too small stick: data-partition message on tty1"   probe-small.txt '^tty1: .*zencurve: the data partition could not be mounted'
check "NVMe: root found on the NVMe disk"                 probe-nvme1.txt '^root: /dev/nvme0n1p2 erofs on disk nvme0n1$'
check "NVMe: data partition created and grown"            probe-nvme1.txt '3\.[0-9]G +zencurve-data +ext4'
check "NVMe: data mounted, zencurved active"              probe-nvme1.txt '^zencurved: active$'
check "NVMe: kernel-option allow on its ESP"              probe-nvme1.txt '^kernel-option allow: allowed \(exit 0\)$'
check "NVMe: ESP not left mounted"                        probe-nvme1.txt '^esp: /dev/nvme0n1p1, mounted after: no$'
check "NVMe: reboot with the add-on applied"              probe-nvme2.txt '^cmdline lax: yes$'
check "NVMe: kernel-option deny"                          probe-nvme2.txt '^kernel-option deny: denied \(exit 0\)$'
check "NVMe: no failed units"                             probe-nvme1.txt '^failed units: \[\]$'
check "second disk: data partition on the boot disk"      probe-second1.txt '^data on root disk: yes$'
check "second disk: nothing of it mounted (boot 1)"       probe-second1.txt '^mounted from other disks: \[\]$'
check "second disk: nothing of it mounted (boot 2)"       probe-second2.txt '^mounted from other disks: \[\]$'
check "second disk: byte-identical after two boots"       other-disk.txt '^identical: yes$'
check "second disk: no failed units"                      probe-second1.txt '^failed units: \[\]$'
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
check "update: previous image runs on the 40 GiB disk"    probe-upd1.txt '^zencurved: active$'
check "update: tools installed before the update"         probe-upd1.txt '^tools verified: 3$'
check "update: device paired before the update"           probe-upd1.txt '^pair confirm: ok$'
check "update: refuses a wrong sha256"                    update-refusals.txt '^refused a wrong sha256: exit 1: UPDATE: image sha256 is '
check "update: refuses a partition"                       update-refusals.txt '^refused a partition: exit 1: UPDATE: .* not a whole disk'
check "update: refuses a disk with a mounted partition"   update-refusals.txt '^refused a mounted data partition: exit 1: UPDATE: .* has a partition in use'
check "update: refuses a disk without zencurve-data"      update-refusals.txt '^refused a disk without zencurve-data: exit 1: UPDATE: no zencurve-data partition .*flash the image instead'
check "update: refusals change and save nothing"          update-refusals.txt '^after the refusals: disk unchanged, 0 tables saved$'
check_py "update: old partition table saved first" update.log "
import json, re, sys
d = sys.argv[1]
t = open(d + '/gpt-upd-before.txt').read()
before = len(json.loads(t[t.index('{', t.index('## sfdisk --json')):])['partitiontable']['partitions'])
n, data = map(int, re.search(r'^saved table: (\d+) partitions, (\d+) named zencurve-data$', open(d + '/update.log').read(), re.M).groups())
print(f'{n} partitions saved ({before} on the disk), {data} named zencurve-data')
sys.exit(not (n == before and data == 1))"
check "update: update.sh reports OK"                      update.log '^UPDATE: OK'
check "update: update.sh exit 0"                          update.log '^update.sh exit 0$'
check "update: GPT valid after update.sh"                 gpt-upd-after.txt '^No problems found'
data_size_check "update: disk after update.sh" upd-after
check "update: new image serves ui_build"                 probe-upd2.txt '^ui_build: [0-9a-f]{16}$'
check_py "update: the new image's root partition booted" probe-upd2.txt "
import re, sys
d = sys.argv[1]
booted = re.search(r'^root: (\S+)$', open(d + '/probe-upd2.txt').read(), re.M).group(1)
new = re.search(r'^new image root: (\S+)$', open(d + '/update.log').read(), re.M).group(1)
print(booted)
sys.exit(booted != new)"
check "update: zencurved active after the update"         probe-upd2.txt '^zencurved: active$'
check "update: marker kept"                               probe-upd2.txt '^marker after: ([0-9a-f]{16}) \(want \1\)$'
check_py "update: same paired device listed" probe-upd2.txt "
import json, re, sys
d = sys.argv[1]
did = re.search(r'^device: ([0-9a-f]{16}) key ', open(d + '/probe-upd1.txt').read(), re.M).group(1)
line = [l for l in open(d + '/probe-upd2.txt') if l.startswith('api-devices: ')][0]
devices = json.loads(line.split(': ', 1)[1])['devices']
print([(x['id'], x['name']) for x in devices])
sys.exit(not any(x['id'] == did and x['name'] == 'boot-test' for x in devices))"
check_py "update: same machine row" probe-upd2.txt "
import json, sys
d = sys.argv[1]
def machines(f):
    line = [l for l in open(d + f) if l.startswith('api-machines: ')][0]
    return [(x['id'], x['first_seen_at'], x['current']) for x in json.loads(line.split(': ', 1)[1])['machines']]
a, b = machines('/probe-upd1.txt'), machines('/probe-upd2.txt')
print(a, b)
sys.exit(not (len(a) == 1 and a == b))"
check "update: repart ran and reported no changes"        probe-upd2.txt '^No changes\.$'
check "update: repart created and formatted nothing"      probe-upd2.txt '^repart created or formatted: 0$'
check_py "update: same data partition PARTUUID" probe-upd2.txt "
import re, sys
d = sys.argv[1]
get = lambda f: re.search(r'^data partuuid: ([0-9a-f-]{36})$', open(d + f).read(), re.M).group(1)
a, b = get('/probe-upd1.txt'), get('/probe-upd2.txt')
print(a, b)
sys.exit(a != b)"
check_py "update: tools kept, not fetched again" probe-upd2.txt "
import re, sys
d = sys.argv[1]
get = lambda f: re.search(r'^tools: (.*)$', open(d + f).read(), re.M).group(1)
a, b = get('/probe-upd1.txt'), get('/probe-upd2.txt')
print(b[:100])
sys.exit(not (a == b and 'tools verified: 3' in open(d + '/probe-upd2.txt').read()))"
check "update: no first boot detected after the update"   probe-upd2.txt '^first boot lines: 0$'
check "update: console lists the device paired before"    probe-upd2.txt '^console: active, tty1: 1 of 16 devices paired$'
check "hires: console active"                             probe-hires.txt '^console: active$'
check "hires: kernel console at 2560x1440"                probe-hires.txt '^framebuffer: 2560,1440 '
check "hires: screenshot 2560x1440"                       png-hires.txt '^screenshot: 2560x1440$'
check_py "hires: tty1 QR decodes to the pairing URL" qr-hires.txt "
import json, re, sys
d = sys.argv[1]
api = json.loads(re.search(r'^api-console: (.*)$', open(d + '/probe-hires.txt').read(), re.M).group(1))
qr = [l for l in open(d + '/qr-hires.txt').read().splitlines() if l.startswith('http')]
print(qr)
sys.exit(qr != [api['url']])"
check "update: the new image's exchange partition, READMEs" exchange-upd-after.txt '^::/tools/README\.txt$'
check "update: the old daemon's test runs put in its store" update-seed.txt '^seeded: [1-9][0-9]* test runs into a store with 0, ids [0-9 ]+$'
check_py "update: /api/checks serves the old runs, curve_shaper null" update-seed.txt "
import json, re, sys
d = sys.argv[1]
ids = [int(x) for x in re.search(r'^seeded: \d+ test runs into a store with 0, ids ([0-9 ]+)$', open(d + '/update-seed.txt').read(), re.M).group(1).split()]
line = [l for l in open(d + '/probe-upd2.txt') if l.startswith('api-checks: ')][0]
rows = {r['id']: r for r in json.loads(line.split(': ', 1)[1])['checks']}
want = dict(x.split(':') for x in re.search(r'^seeded runs: (.*)$', open(d + '/update-seed.txt').read(), re.M).group(1).split())
got = [(i, rows[i]['mode'], rows[i]['state'], rows[i].get('curve_shaper', 'absent'), sorted({str(s.get('fail_class')) for s in rows[i]['steps']})) for i in ids if i in rows]
print(got)
sys.exit(not (len(got) == len(ids) and all(s == want[str(i)] and c is None for i, _, s, c, _ in got) and 'crashed' in want.values()))"
check_py "update: /api/results answers for the old session" update-seed.txt "
import json, re, sys
d = sys.argv[1]
t = open(d + '/probe-upd2.txt').read()
sid = int(re.search(r'^seeded sessions: (\d+):completed', open(d + '/update-seed.txt').read(), re.M).group(1))
status = re.search(r'^api-results status: (.*)$', t, re.M).group(1)
r = json.loads(re.search(r'^api-results: (.*)$', t, re.M).group(1))
old = json.loads(re.search(r'^simulated /api/results: (.*)$', open(d + '/update-seed-sim.log').read(), re.M).group(1))
was = {c['core']: c['validated'] for c in old['cores']}
now = {c['core']: c['validated'] for c in r['cores']}
print(status, 'session', r.get('session_id'), 'complete', r.get('complete'), 'validated', now, 'before', was)
sys.exit(not (' 200 ' in status and r.get('session_id') == sid and r.get('complete') is True and set(now) == set(was) and all(v is not None for v in now.values())))"
check_py "update: store migrated, intact, old runs kept" update-seed.txt "
import re, sys
d = sys.argv[1]
seed, after = open(d + '/update-seed.txt').read(), open(d + '/update-store-after.txt').read()
get = lambda t, k: re.search('^' + k + ': (.*)$', t, re.M).group(1)
n = int(re.search(r'^seeded: (\d+) ', seed, re.M).group(1))
b, a = int(get(seed, 'schema before')), int(get(after, 'schema after'))
total, nulls = map(int, re.search(r'^checks after: (\d+), curve_shaper_json null: (\d+)$', after, re.M).groups())
new = sorted(set(get(after, 'checks columns after').split()) - set(get(seed, 'checks columns before').split()))
print(f'schema {b} -> {a}, new checks columns {new}, {total} runs ({nulls} without a Curve Shaper result), integrity {get(after, \"integrity after\")}')
sys.exit(not (get(seed, 'integrity before') == 'ok' and get(after, 'integrity after') == 'ok' and a >= b and total == n and nulls == n))"
# The exchange partition: as built, after boot 1 (a Diagnostics request), with the archives
# and no network, and after a pulled plug.
check "exchange (image): basic data partition, no attributes" exchange-image.txt '^entry: zencurve-exchange, type EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, attrs none, 51380224 bytes$'
check "exchange (image): FAT32 labelled ZENCURVE"         exchange-image.txt '^label: ZENCURVE$'
check "exchange (image): FAT32"                           exchange-image.txt '^type: FAT32$'
check "exchange (image): file system clean"               exchange-image.txt '^fsck.fat -n exit 0$'
check "exchange (image): README.txt"                      exchange-image.txt '^::/README\.txt$'
check_py "exchange (image): tools/README.txt names the pinned archives" exchange-image.txt "
import re, sys
src = open('$repo/crates/zc-stress/src/tools.rs').read()
text = open(sys.argv[1] + '/exchange-image.txt').read().split('## tools/README.txt', 1)[1]
want = []
for t in ('MPRIME', 'Y_CRUNCHER'):
    url = re.search(t + r'_URL: &str =\s*\"([^\"]+)\"', src).group(1)
    sha = re.search(t + r'_SHA256: &str =\s*\"([0-9a-f]{64})\"', src).group(1)
    want += [url.rsplit('/', 1)[1], url, sha]
missing = [w for w in want if w not in text]
print('missing: ' + ', '.join(missing) if missing else 'both file names, URLs and SHA-256 sums')
sys.exit(bool(missing))"
check "exchange after boot 1: clean"                      exchange-main1.txt '^fsck.fat -n exit 0$'
check "exchange after boot 1: README files kept"          exchange-main1.txt '^::/tools/README\.txt$'
check "exchange after boot 1: diagnostics copy written"   exchange-main1.txt '^::/diagnostics/latest\.txt$'
check "exchange not left mounted after a diagnostics copy" probe-1.txt '^exchange mounted after the diagnostics request: no$'
check "offline: no network interface but lo"              probe-offline.txt '^network interfaces: lo $'
check "offline: archives on the exchange before the boot" exchange-offline-before.txt '^::/tools/y-cruncher\.v[^ ]*-static\.tar\.xz$'
check "offline: all three tools verified"                 probe-offline.txt '^tools verified: 3 after [0-9]+s$'
check "offline: no download attempted"                    probe-offline.txt '^download attempts: 0$'
check "offline: exchange not left mounted"                probe-offline.txt '^exchange mounted at the end: no$'
check "offline: FAT clean after a pulled plug"            exchange-offline.txt '^fsck.fat -n exit 0$'
log "image $img, evidence in $evidence"
((fails == 0)) || die "$fails check(s) failed"
