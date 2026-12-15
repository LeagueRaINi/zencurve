# zencurve USB image

A raw GPT disk image that boots straight into the zencurve tuner: Debian trixie with the
trixie-backports kernel, a read-only root, and a data partition created on the stick at
first boot. Design and invariants: [DESIGN.md §6](../DESIGN.md#6-image-mkosi).

## Building

Run as root in the WSL builder (`co-builder`, Ubuntu):

```sh
wsl.exe -d co-builder -u root -e bash /mnt/c/Users/RaINi/zencurve/image/build.sh
```

`build.sh`:

1. installs the host tools it needs (apt) and mkosi **v27.1** (git tag, commit-checked) to
   `/opt/mkosi-v27.1` if missing;
2. builds `zencurved` (`cargo build --release -p zencurved`, `CARGO_TARGET_DIR=/root/zc-target-image`)
   and refuses a binary that needs a newer glibc than trixie's 2.41;
3. copies this directory to `/root/zc-image-build/src` (mkosi needs a Linux filesystem) with the
   binary staged at `mkosi.extra/usr/bin/zencurved`, and runs mkosi there;
4. fails if the kernel is older than 6.15, lacks `CONFIG_DEBUG_FS`/`CONFIG_DEBUG_FS_ALLOW_ALL`/
   `CONFIG_AMD_NODE`, or does not know `amd_smn_debugfs_enable`;
5. writes `out/zencurve-<version>.img`, its `.sha256`, and the package manifest
   `out/zencurve-<version>.manifest.json`.

Package downloads are cached in `/root/zc-image-build/cache`; a rebuild takes about a minute.

### Boot test

```sh
wsl.exe -d co-builder -u root -e bash /mnt/c/Users/RaINi/zencurve/image/boot-test.sh
```

Boots the image twice in QEMU + OVMF (Secure Boot off, software emulation, no KVM needed)
from a virtual USB stick (4 GiB, then 5 GiB to exercise growing), inspects the running
system through a debug shell on a second serial port, and prints PASS/FAIL per check
(about 4 minutes). Besides boot, partitions, journal, watchdog and network, it runs the
daemon's cgroup layout inside the real `zencurved.service` (cpuset-confined stressapptest
payload) and, afterwards, the pinned mprime build in a chroot of the image's root. The serial
console and the debug shell are enabled only through QEMU's SMBIOS
(`io.systemd.stub.kernel-cmdline-extra`); the image is not modified. Serial logs, probe
output and the mprime check land in `out/boot-test/`.

## Flashing

Any stick of 2 GB or more; everything on it is erased.

- **Rufus**: select the `.img`; Rufus writes it as a raw disk image (DD mode).
- **balenaEtcher**: select the `.img` and the stick.
- **Linux**: `dd if=zencurve-<version>.img of=/dev/sdX bs=4M conv=fsync status=progress`
  (the whole disk, not a partition).

The first boot adds the data partition in the free space behind the image, filling the
stick. If a used stick is cloned onto a bigger one, the next boot grows the partition and
its filesystem to the new size.

## BIOS requirements

- **UEFI boot.** There is no legacy/CSM boot path. The firmware starts
  `EFI/BOOT/BOOTX64.EFI` from the stick's ESP (the removable-media fallback path), so no boot
  entry needs to be created.
- **Secure Boot off.** The kernel image is unsigned and nothing is enrolled. On ASUS boards:
  Boot → Secure Boot → OS Type = *Other OS*.
- **Boot from USB**: the one-time boot menu (F8 on ASUS) or the USB stick first in the boot
  order. With the stick first, the PC comes back into zencurve after every crash or watchdog
  reset, which the unattended tuner relies on.

## Partitions

| # | GPT label | Filesystem | Size | Content |
|---|---|---|---|---|
| 1 | `esp` | FAT32 | 260 MiB | `EFI/BOOT/BOOTX64.EFI`: unified kernel image (kernel, initrd, command line). No boot loader. |
| 2 | `zencurve-root` | erofs (lz4hc), read-only | ~200 MiB | Debian trixie minimal + `zencurved`. Never written to. |
| 3 | `zencurve-data` | ext4 | rest of the stick | Created by systemd-repart on first boot. Mounted at `/var/lib/zencurve` (database with sessions, results and paired devices; downloaded stress tools); its `journal/` directory is bind-mounted at `/var/log/journal` (persistent journal). |

If partition 3 cannot be mounted (damaged stick, wiped filesystem), zencurved cannot start;
`zencurve-data-check.service` then prints the reason on tty1 and in the journal.

`/var` itself is a tmpfs. All state lives on partition 3: deleting it resets the stick to
factory state (it is recreated empty on the next boot). Windows cannot read ext4; use the web
UI or a Linux system to look at it.

## Running system

- **tty1** (default console): zencurved status screen with the pairing code as QR and
  text. No login prompt.
- **tty2** (Alt+F2): root shell, logged in automatically, for debugging.
- **Network**: DHCP on every wired NIC (client identifier = MAC, so a router reservation
  works); mDNS name `zencurve.local` via avahi. Web UI on port 80 (plain HTTP).
- **Pairing**: reads are open on the LAN; control needs a paired device. Scanning the QR (or
  typing the code) in the browser derives a per-device key from the code, and every control
  request is signed with it (HMAC over method, target, counter and body). Neither the code
  nor the key crosses the network. This protects against other LAN hosts and passive
  sniffing, not against an attacker who rewrites the page in transit. Keys expire after 30
  days without use; `zencurved forget-devices` on tty2 removes all paired devices
  (DESIGN.md §5, `docs/api.md`).
- **Kernel command line**: `root=PARTUUID=… systemd.machine_id=firmware amd_smn_debugfs_enable
  modprobe.blacklist=amdgpu,radeon,nouveau panic=10 softlockup_panic=1 loglevel=3
  efi_pstore.pstore_disable=1`; sysctl `kernel.panic_on_oops=1`. The machine ID comes from the
  board's SMBIOS UUID, so the journal of the previous boot is found after a crash.
- **Fan control on boards that need `acpi_enforce_resources=lax`** (firmware reserves the
  Super I/O ports and the board has no safe ASUS WMI path): off by default, switched from
  the web UI. The image ships a systemd-stub add-on, `/usr/lib/zencurve/lax.addon.efi`,
  whose only content is that parameter. `/usr/lib/zencurve/kernel-option allow` copies it
  to `EFI/BOOT/BOOTX64.EFI.extra.d/` on the ESP, where systemd-stub appends it to the UKI's
  command line from the next boot on; `deny` removes it; `status` reports it. The ESP is
  mounted only for that moment. To undo it by hand, delete that file from the ESP.
- **Watchdogs**: systemd pets the FCH hardware watchdog (`sp5100_tco`, loaded at boot):
  `RuntimeWatchdogSec=20s`, `RebootWatchdogSec=2min`. `zencurved.service` is `Type=notify`,
  `WatchdogSec=60`, `Restart=always`.
- **zencurved** is the only zencurve binary (`/usr/bin/zencurved`; stress containment is a
  hidden subcommand of it). Its unit runs in `zencurve.slice` with `Delegate=yes`: the
  daemon owns `/sys/fs/cgroup/zencurve.slice/zencurved.service/` with the cpuset, cpu, io,
  memory and pids controllers; systemd starts it in `ctl/` (`DelegateSubgroup=ctl`) and it
  runs stress payloads in `test/`.
  The unit has no sandboxing, so the daemon can write the SMN debugfs and cpufreq
  `scaling_max_freq` (amd-pstate, `CONFIG_X86_AMD_PSTATE=y`, active mode by default).
- **Stress tools**: stressapptest and libstdc++ (for mprime) come with the image; mprime and
  y-cruncher are downloaded by zencurved on first boot.

## Layout of this directory

| Path | Purpose |
|---|---|
| `mkosi.conf` | distribution, packages, kernel command line, UKI |
| `mkosi.sandbox/` | apt source for trixie-backports (build-time only) |
| `mkosi.repart/` | build-time partitions: ESP and erofs root |
| `mkosi.extra/` | files copied into the root: units, fstab, repart definition for the data partition, networkd/resolved/journald/logind/system drop-ins, sysctl, presets |
| `mkosi.postinst.chroot` | presets and masks, sysusers, hwdb, empty machine-id, kernel config check |
| `mkosi.finalize` | builds the `acpi_enforce_resources=lax` add-on with ukify (build host) |
| `build.sh`, `boot-test.sh` | build and QEMU boot test (WSL builder, root) |
