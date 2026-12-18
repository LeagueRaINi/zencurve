# zencurve USB image

A raw GPT disk image that boots straight into the zencurve tuner: Debian trixie with the
trixie-backports kernel, a read-only root, and a data partition created on the stick at
first boot. It runs from a USB stick, a USB SSD enclosure or an internal NVMe/SATA SSD.
Design and invariants: [DESIGN.md §6](../DESIGN.md#6-image-mkosi).

## Building

Run as root on a Debian or Ubuntu host (native, or a WSL 2 distribution on Windows), from a
clone of this repository, with a Rust toolchain (rustup) installed for root:

```sh
sudo bash image/build.sh
# on Windows, from the clone's directory:
wsl.exe -d <distro> -u root -e bash image/build.sh
```

`build.sh`:

1. installs the host tools it needs (apt) and mkosi **v27.1** (git tag, commit-checked) to
   `/opt/mkosi-v27.1` if missing;
2. builds `zencurved` (`cargo build --release -p zencurved`, `CARGO_TARGET_DIR=/root/zc-target-image`)
   and refuses a binary that needs a newer glibc than trixie's 2.41;
3. copies this directory to `/root/zc-image-build/src` (mkosi needs a Linux filesystem) with the
   binary staged at `mkosi.extra/usr/bin/zencurved`, and runs mkosi there;
4. fails if the kernel is older than 6.15, lacks `CONFIG_DEBUG_FS`/`CONFIG_DEBUG_FS_ALLOW_ALL`/
   `CONFIG_AMD_NODE`, or does not know `amd_smn_debugfs_enable`, or if the initrd lacks the
   USB, NVMe or SATA drivers;
5. pads the image to a whole MiB with the backup GPT at its end, and fails unless
   `sgdisk -v` finds no problems and the ESP is FAT32 with 512-byte sectors;
6. writes `out/zencurve-<version>.img`, `out/zencurve-<version>.img.xz`, a `.sha256` for each,
   and the package manifest `out/zencurve-<version>.manifest.json`.

Package downloads are cached in `/root/zc-image-build/cache`; a rebuild takes about a minute.

### Boot test

```sh
sudo bash image/boot-test.sh
```

Boots the image in QEMU + OVMF (Secure Boot off, software emulation, no KVM needed),
inspects the running system through a debug shell on a second serial port, and prints
PASS/FAIL per check (about 25 minutes). Scenarios:

- a 4 GiB USB stick, booted twice (then grown to 5 GiB): boot, partitions, journal,
  watchdog, network, the daemon (API, restart, stop, watchdog), its cgroup layout with a
  cpuset-confined stressapptest payload, the `acpi_enforce_resources=lax` add-on round trip;
  the console on tty1 (its pairing code and QR, decoded from a screenshot, match the
  daemon's; a device pairs with the code read off the screen; `q` shows a fresh code), the
  local socket (root only), and a test run refused at once without a usable SMU; then the
  pinned mprime build in a chroot of the image's root; then a third boot with the data
  partition wiped (the on-screen message);
- an 8 GiB stick that carried another GPT (backup header at its end) and old FAT32/ext4
  file systems, with the image written over its start as imaging tools do;
- a stick of the minimum size, and one with no room for the data partition;
- an internal NVMe disk instead of USB (booted twice, add-on round trip on its ESP);
- a 40 GiB NVMe disk: the data partition stops at 16 GiB, the backup GPT still moves to the
  disk's end, and the time from repart's start to the data mount is printed;
- the USB stick plus a second SATA disk with an ESP, an NTFS partition and a partition even
  named `zencurve-data`: hashed before and after two boots;
- the stick booted as one PC, as another (different SMBIOS system UUID and board), and as
  the first again: machine profiles;
- sticks of 1 GB (10⁹ bytes), 1, 1.5 and 2 GiB: the stress tool download and install from
  scratch, with the free space on the data partition sampled throughout;
- the exchange partition: as built (type, label, the README files naming the pinned
  archives), after a Diagnostics request in the first boot (a readable copy written, the
  partition not left mounted), and with no network at all: the two archives put into
  `tools/` beforehand are installed from there with no download attempted, then a pulled
  plug must leave the FAT clean;
- an in-place update: a 40 GiB NVMe disk running the previous image (with a paired device,
  installed tools, a marker file, and test runs that the previous image's daemon made in
  `--simulate` on the build host, put into its store) is updated by `update.sh` (below),
  after it refused a wrong sha256, a partition, a disk with a mounted partition and a disk
  without a data partition; the new image must boot with the data partition, pairing and
  machine kept and nothing recreated, migrate the store and serve the old test runs
  (`ZC_UPDATE_FROM`: the previous image, default `out/zencurve-98bf568.img`;
  `ZC_UPDATE_SH`).

The serial console and the debug shell are enabled only through QEMU's SMBIOS
(`io.systemd.stub.kernel-cmdline-extra`); the image is not modified. Serial logs, probe
output, partition table dumps (`gpt-*.txt`) and the mprime check land in `out/boot-test/`.

### In-place update (development)

**Not officially supported yet; flashing is the supported way** (see Flashing). `update.sh`
writes a new image over a zencurve disk and keeps its data partition (sessions and results,
paired devices, the stock-check proof, downloaded tools, the journal); the ESP and the root
are replaced. It is how we update test machines without losing their state:

```sh
sudo bash image/update.sh --device /dev/sdX zencurve-<version>.img <sha256 of the .img>
```

Run it from a system that does not run from that disk. Before writing anything it checks
the image's sha256 and refuses a partition instead of the whole disk, the running system's
root disk, a disk with a mounted partition, a disk that is not GPT with 512-byte sectors, a
disk without exactly one `zencurve-data` partition (ext4, checking clean), an image that
would reach the data partition, and a disk with partitions that are not zencurve's. It then
saves the old partition table to the current directory (`zencurve-<disk>-table-<time>.sfdisk`;
`sfdisk /dev/sdX < file` restores it), writes the image from its second MiB on (the first
holds only the partition table) and reads it back, and rebuilds the partition table from the
image's partitions plus the data partition's entry exactly as it was, so the next boot
neither creates nor formats a data partition. The image's own partitions are replaced
entirely, the visible exchange partition included: it comes back holding only its README
files, so tool archives put there are gone (the tools themselves stay installed on the data
partition) and zencurved writes its readable copies again. The fan kernel option, if this
machine allowed it, was on the replaced ESP: zencurved puts it back at its first start,
effective after one more reboot.

## Flashing

Any stick (or SSD) of **1 GB or more**. Everything on the target disk is erased, whatever
partition table it had before. What the space goes to: the image is 519 MiB (49 MiB of it
the ZENCURVE drive); the rest becomes the data partition, which holds the installed stress
tools (203 MB installed, 240 MB at the peak of the install while an archive is unpacked),
the database and the journal (systemd-journald keeps it to at most 10 % of the partition
and leaves 15 % free). Measured in the boot test, free space on the data partition before /
at the peak of / after the tool install:

| Stick | Data partition | Before | At peak | After |
|---|---|---|---|---|
| 1 GB (10⁹ bytes) | 457 MB | 417 MB | 178 MB | 213 MB |
| 1 GiB | 530 MB | 487 MB | 248 MB | 284 MB |
| 1.5 GiB | 1067 MB | 1005 MB | 766 MB | 802 MB |
| 2 GiB | 1604 MB | 1515 MB | 1275 MB | 1311 MB |

At least 200 MB stay free for the database and journal from about 987 MB of stick size on,
so 1 GB is still the smallest stick that works, with 13 MB to spare. The image itself would
boot from 775 MiB (image + the data partition's 256 MiB minimum), but then the tools do not
fit.

Two files are published with a `.sha256` each: `zencurve-<version>.img` (raw) and
`zencurve-<version>.img.xz` (same image, xz-compressed, about half the download).

| Tool | File | What to pick |
|---|---|---|
| Rufus (Windows) | `.img` or `.img.xz` | Boot selection: *Disk or ISO image*, SELECT the file. Rufus recognises a disk image and writes it raw (DD mode) by itself; partition scheme and file system are greyed out. START. |
| balenaEtcher | `.img` or `.img.xz` | *Flash from file*, the stick, *Flash*. It verifies the write. |
| Raspberry Pi Imager | `.img` or `.img.xz` | Device: *No filtering*; OS: *Use custom*, the file; Storage: the stick; answer *No* to OS customisation. |
| Win32 Disk Imager | `.img` only | Image File: the `.img`; Device: the stick's drive letter; *Write*. It can only pick a stick that has a drive letter, so it cannot re-flash a stick that already carries zencurve: use another tool for that. |
| USBImager | `.img` or `.img.xz` | The file, the stick, *Write* (tick *Verify*). |
| GNOME Disks | `.img` or `.img.xz` | Select the stick (the drive, not a partition), ⋮ menu, *Restore Disk Image…*, the file, *Start Restoring*. |
| `dd` | `.img` (`.img.xz` through `xzcat`) | `xzcat zencurve-<version>.img.xz \| sudo dd of=/dev/sdX bs=4M conv=fsync status=progress` to the whole disk (`/dev/sdX`, `/dev/nvme0n1`), not a partition. |

Does not work:

- **Ventoy, YUMI and other multi-boot loaders**: they boot an image from a file on their own
  partition. zencurve needs the disk's own partition table: it finds its root by partition
  UUID and creates its data partition on the disk it booted from.
- **ISO-only tools and modes** (Windows Media Creation Tool, UNetbootin, "ISO mode"): the
  file is a disk image, not an ISO. Copying the `.img` file onto a formatted stick does not
  make it bootable either.
- **Legacy/CSM boot**: the image has no BIOS boot code; it boots only through UEFI.

After writing, Windows shows one new drive, **ZENCURVE** (the exchange partition, see
Partitions); the ESP, the Linux root and the Linux data partition are not shown. If a "You
need to format the disk" prompt appears anyway, click **Cancel**: formatting destroys the
stick.

The first boot adds the data partition in the free space behind the image (up to 16 GiB;
on a larger disk the rest stays unused: systemd-repart leaves it between the root and the
data partition, which then sits at the disk's end) and moves the backup GPT to the disk's
end. If a
used stick is cloned onto a bigger one, the next boot grows the partition and its
filesystem, up to 16 GiB. `systemd-repart` runs with `--discard=no` (drop-in
`systemd-repart.service.d/50-zencurve.conf`): by default it discards the new partition and
all free space behind it and formats with `mkfs.ext4 -E discard`, which kept the first
boot from a 500 GB SSD busy for minutes.

### Using zencurve without internet

zencurve tests with Prime95 and y-cruncher, which it may not ship; with internet it
downloads them on the first boot. For a PC without internet:

1. On any computer, open `tools/README.txt` on the stick's ZENCURVE drive: it lists the two
   files with their exact names, download addresses and SHA-256 sums. Download both.
2. Copy both files into the `tools` folder of the ZENCURVE drive as they are (not unpacked,
   not renamed), then eject the stick.
3. Boot the PC from the stick. zencurve checks each file's SHA-256 and installs it from
   there, before it would try a download.

A file with another name or another SHA-256 is ignored. The ZENCURVE drive also receives
readable copies of zencurve's results, test runs and diagnostics (`results/`, `runs/`,
`diagnostics/`, plain text), so any PC can open them.

### Internal or USB-attached SSD

The image runs the same from an internal NVMe or SATA SSD or a USB SSD enclosure (the initrd
carries the USB, NVMe and SATA drivers). Write it to the **whole** SSD (everything on it is
erased): from Windows with the SSD in a USB enclosure, or from a Linux live system with
`dd` or GNOME Disks. Never write it to the disk Windows is on.

Other disks in the PC are left alone: zencurve finds its root by partition UUID and its
data partition only on the disk it booted from (`/dev/zencurve-data`, udev rule
`70-zencurve-data.rules`); partition auto-discovery (`systemd-gpt-auto-generator`) is off;
`systemd-repart` and `kernel-option` act only on the boot disk; nothing else mounts,
checks or writes a disk. The boot test hashes a second disk (ESP, NTFS, and a partition
named `zencurve-data`) before and after two boots.

## BIOS requirements

- **UEFI boot.** There is no legacy/CSM boot path. The firmware starts
  `EFI/BOOT/BOOTX64.EFI` from the stick's ESP (the removable-media fallback path), so no boot
  entry needs to be created.
- **Secure Boot off.** The kernel image is unsigned and nothing is enrolled. On ASUS boards:
  Boot → Secure Boot → OS Type = *Other OS*.
- **Boot from the zencurve disk**: the one-time boot menu (F8 on ASUS) or that disk first in
  the boot order. Pick its **UEFI** entry: for a stick or USB enclosure "UEFI: <device
  name>", for an internal SSD the UEFI entry with that SSD's model name (e.g. "UEFI OS
  (CT1000P1SSD8)"), never "Windows Boot Manager" and never an entry without "UEFI" (that is
  legacy boot). With the zencurve disk first in the boot order, the PC comes back into
  zencurve after every crash or watchdog reset, which the unattended tuner relies on.

## Partitions

| # | GPT label | Filesystem | Size | Content |
|---|---|---|---|---|
| 1 | `esp` | FAT32 | 260 MiB | `EFI/BOOT/BOOTX64.EFI`: unified kernel image (kernel, initrd, command line). No boot loader. |
| 2 | `zencurve-root` | erofs (lz4hc), read-only | ~200 MiB | Debian trixie minimal + `zencurved`. Never written to. |
| 3 | `zencurve-exchange` (Microsoft basic data, no attribute bits) | FAT32 (512-byte clusters), label `ZENCURVE` | 49 MiB | Part of the image. The drive any PC shows: `README.txt`, `tools/` (with `tools/README.txt`: the stress tool archives for a PC without internet go here), and the readable copies zencurved writes (`results/`, `runs/`, `diagnostics/`). Only zencurved mounts it, only while it reads or writes there, and only on the disk it booted from. 49 MiB: the two archives (39.9 MiB), 8 MiB for the copies and the FAT. |
| 4 | `zencurve-data` | ext4 | rest of the stick, at most 16 GiB | Created by systemd-repart on first boot. Mounted at `/var/lib/zencurve` (database with sessions, results and paired devices; installed stress tools); its `journal/` directory is bind-mounted at `/var/log/journal` (persistent journal). |

If partition 4 cannot be mounted (damaged stick, wiped filesystem), zencurved cannot start;
`zencurve-data-check.service` then prints the reason on tty1 and in the journal.

`/var` itself is a tmpfs. All state lives on partition 4: deleting it resets the stick to
factory state (it is recreated empty on the next boot). Windows cannot read ext4; use the web
UI, the copies on the ZENCURVE drive or a Linux system to look at it.

## Running system

- **tty1** (default console): `zencurve-console`, a keyboard UI over the daemon's local
  socket: status with the pairing code as QR and text, session control, test runs,
  results, the log (number keys switch screens). No login prompt.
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
  y-cruncher are downloaded by zencurved on first boot, or installed from the ZENCURVE
  drive's `tools/` folder (Using zencurve without internet).

## Layout of this directory

| Path | Purpose |
|---|---|
| `mkosi.conf` | distribution, packages, kernel command line, UKI |
| `mkosi.sandbox/` | apt source for trixie-backports (build-time only) |
| `mkosi.repart/` | build-time partitions: ESP and erofs root |
| `mkosi.extra/` | files copied into the root: units, fstab, repart definition for the data partition, networkd/resolved/journald/logind/system drop-ins, sysctl, presets |
| `mkosi.postinst.chroot` | presets and masks, sysusers, hwdb, empty machine-id, kernel config check |
| `mkosi.finalize` | builds the `acpi_enforce_resources=lax` add-on with ukify (build host) |
| `exchange/` | the exchange partition's `README.txt` and `tools/README.txt` (build.sh fills in the pinned archives from `crates/zc-stress/src/tools.rs`) |
| `build.sh`, `boot-test.sh` | build and QEMU boot test (WSL builder, root) |
| `update.sh` | in-place update keeping the data partition (development, not officially supported) |
