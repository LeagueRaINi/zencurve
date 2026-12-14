//! SMN (System Management Network) register access.
//!
//! Production goes through the kernel's own SMN debugfs (Linux >= 6.15, kernel command
//! line `amd_smn_debugfs_enable`): `/sys/kernel/debug/x86/amd_smn/{node,address,value}`
//! (torvalds/linux arch/x86/kernel/amd_node.c, v6.15). The kernel's `smn_mutex` only covers
//! one index/data access; `debug_node` and `debug_address` are plain globals set by separate
//! writes. So every node+address+value sequence is serialized here twice: a process-wide
//! mutex, and an `flock` on [`SMN_LOCK_FILE`] against every other process (the probe, a
//! second daemon). Multi-register SMU mailbox transactions take [`MAILBOX_LOCK_FILE`] first
//! (see [`SmnAccess::transaction`]).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{File, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use zc_core::HwError;

/// Held while a multi-register transaction (an SMU mailbox command) runs; releases on drop.
#[derive(Debug, Default)]
pub struct Transaction<'a> {
    /// Held only for its `Drop` (releases the flock).
    _guard: Option<FileLockGuard<'a>>,
}

/// One 32-bit SMN register space (node 0).
pub trait SmnAccess: Send + Sync {
    fn read(&self, addr: u32) -> Result<u32, HwError>;
    fn write(&self, addr: u32, val: u32) -> Result<(), HwError>;
    /// Excludes other processes' multi-register transactions until the guard drops. Take it
    /// before the first register access of the transaction. In-memory backends need none.
    fn transaction(&self) -> Result<Transaction<'_>, HwError> {
        Ok(Transaction::default())
    }
}

impl<T: SmnAccess + ?Sized> SmnAccess for &T {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        (**self).read(addr)
    }
    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        (**self).write(addr, val)
    }
    fn transaction(&self) -> Result<Transaction<'_>, HwError> {
        (**self).transaction()
    }
}

impl<T: SmnAccess + ?Sized> SmnAccess for std::sync::Arc<T> {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        (**self).read(addr)
    }
    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        (**self).write(addr, val)
    }
    fn transaction(&self) -> Result<Transaction<'_>, HwError> {
        (**self).transaction()
    }
}

impl<T: SmnAccess + ?Sized> SmnAccess for Box<T> {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        (**self).read(addr)
    }
    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        (**self).write(addr, val)
    }
    fn transaction(&self) -> Result<Transaction<'_>, HwError> {
        (**self).transaction()
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Serializes every debugfs node+address+value sequence of this process, across all
/// [`DebugfsSmn`] instances (the kernel's `debug_node`/`debug_address` are globals).
static DEBUGFS_SEQUENCE: Mutex<()> = Mutex::new(());

/// Default directory of the cross-process lock files.
pub const DEFAULT_LOCK_DIR: &str = "/run/zencurve";
/// `flock`ed around every node+address+value sequence.
pub const SMN_LOCK_FILE: &str = "smn.lock";
/// `flock`ed around every SMU mailbox transaction (taken before [`SMN_LOCK_FILE`]).
pub const MAILBOX_LOCK_FILE: &str = "smu-mailbox.lock";

/// An open lock file; `flock(LOCK_EX)` per hold.
#[derive(Debug)]
struct FileLock {
    file: File,
    path: PathBuf,
    timeout: Duration,
}

/// How long [`FileLock::hold`] waits for another process before giving up.
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Releases the `flock` on drop.
#[derive(Debug)]
pub struct FileLockGuard<'a>(&'a File);

impl Drop for FileLockGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl FileLock {
    /// Opens (creates 0600) `dir/name`. flock needs only a read fd, so a file others can
    /// read would let any local user hold it forever.
    fn open(dir: &Path, name: &str, timeout: Duration) -> Result<Self, HwError> {
        let path = dir.join(name);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|e| ctx(e, format!("lock file {}", path.display())))?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| ctx(e, format!("chmod 0600 {}", path.display())))?;
        Ok(Self {
            file,
            path,
            timeout,
        })
    }

    /// `flock(LOCK_EX)`, waiting at most `timeout` for another holder.
    fn hold(&self) -> Result<FileLockGuard<'_>, HwError> {
        let deadline = Instant::now() + self.timeout;
        loop {
            match self.file.try_lock() {
                Ok(()) => return Ok(FileLockGuard(&self.file)),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(HwError::Other(format!(
                        "{} is held by another process for more than {:?}",
                        self.path.display(),
                        self.timeout
                    )));
                }
                Err(TryLockError::Error(e)) => {
                    return Err(ctx(e, format!("flock {}", self.path.display())));
                }
            }
        }
    }
}

/// The three debugfs files. Public so tests can put a kernel-faithful double behind a real
/// [`DebugfsSmn`] (see [`KernelSmnFiles`]).
pub trait DebugfsFiles: Send + Sync + fmt::Debug {
    fn set_node(&self, node: u16) -> io::Result<()>;
    fn set_address(&self, addr: u32) -> io::Result<()>;
    fn read_value(&self) -> io::Result<String>;
    fn write_value(&self, val: u32) -> io::Result<()>;
}

#[derive(Debug)]
struct FsFiles {
    dir: PathBuf,
}

impl FsFiles {
    /// One `write(2)` of fixed-width text: the kernel parses it with `kstrto*_from_user`
    /// (base 0, so the `0x` prefix is accepted). No truncate/create on the debugfs file.
    fn put(&self, file: &str, val: u32) -> io::Result<()> {
        let path = self.dir.join(file);
        let mut f = std::fs::OpenOptions::new().write(true).open(&path)?;
        f.write_all(format!("0x{val:08x}\n").as_bytes())
    }
}

impl DebugfsFiles for FsFiles {
    fn set_node(&self, node: u16) -> io::Result<()> {
        self.put("node", u32::from(node))
    }
    fn set_address(&self, addr: u32) -> io::Result<()> {
        self.put("address", addr)
    }
    fn read_value(&self) -> io::Result<String> {
        std::fs::read_to_string(self.dir.join("value"))
    }
    fn write_value(&self, val: u32) -> io::Result<()> {
        self.put("value", val)
    }
}

/// `ENODEV` (asm-generic/errno-base.h).
const ENODEV: i32 = 19;

/// SMN access through the kernel SMN debugfs, node 0.
#[derive(Debug)]
pub struct DebugfsSmn {
    files: Box<dyn DebugfsFiles>,
    node: u16,
    smn_lock: FileLock,
    mailbox_lock: FileLock,
}

/// Where the kernel puts the SMN debugfs (relative to the filesystem root).
pub const DEBUGFS_SMN_DIR: &str = "/sys/kernel/debug/x86/amd_smn";

const ENABLE_HINT: &str = "needs Linux >= 6.15 booted with `amd_smn_debugfs_enable` on the kernel \
     command line, debugfs mounted at /sys/kernel/debug, root, and Secure Boot off (kernel \
     lockdown blocks debugfs)";

impl DebugfsSmn {
    /// Opens `<root>/sys/kernel/debug/x86/amd_smn` with the lock files in
    /// [`DEFAULT_LOCK_DIR`]. Absent or inaccessible debugfs: `Unsupported` naming what to
    /// enable.
    pub fn open(root: &Path) -> Result<Self, HwError> {
        Self::open_dir(
            crate::fsutil::under(root, DEBUGFS_SMN_DIR),
            Path::new(DEFAULT_LOCK_DIR),
        )
    }

    pub fn open_dir(dir: PathBuf, lock_dir: &Path) -> Result<Self, HwError> {
        for file in ["node", "address", "value"] {
            let path = dir.join(file);
            match std::fs::metadata(&path) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    return Err(HwError::Unsupported(format!(
                        "SMN debugfs {} is not accessible ({e}): {ENABLE_HINT}",
                        path.display()
                    )));
                }
                Err(_) => {
                    return Err(HwError::Unsupported(format!(
                        "SMN debugfs {} not found: {ENABLE_HINT}",
                        path.display()
                    )));
                }
            }
        }
        Self::with_files(Box::new(FsFiles { dir }), lock_dir)
    }

    /// A [`DebugfsSmn`] over arbitrary debugfs files (tests), locks in `lock_dir`
    /// (created if missing).
    pub fn with_files(files: Box<dyn DebugfsFiles>, lock_dir: &Path) -> Result<Self, HwError> {
        Self::with_files_and_timeout(files, lock_dir, LOCK_TIMEOUT)
    }

    /// As [`DebugfsSmn::with_files`], waiting at most `timeout` for a lock another process
    /// holds.
    pub fn with_files_and_timeout(
        files: Box<dyn DebugfsFiles>,
        lock_dir: &Path,
        timeout: Duration,
    ) -> Result<Self, HwError> {
        let dir_err = |e| ctx(e, format!("lock directory {}", lock_dir.display()));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(lock_dir)
            .map_err(dir_err)?;
        std::fs::set_permissions(lock_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(dir_err)?;
        Ok(Self {
            files,
            node: 0,
            smn_lock: FileLock::open(lock_dir, SMN_LOCK_FILE, timeout)?,
            mailbox_lock: FileLock::open(lock_dir, MAILBOX_LOCK_FILE, timeout)?,
        })
    }

    /// Process mutex, then the cross-process lock, then node + address.
    fn select(&self, addr: u32) -> Result<Selected<'_>, HwError> {
        let seq = lock(&DEBUGFS_SEQUENCE);
        let file = self.smn_lock.hold()?;
        self.files
            .set_node(self.node)
            .map_err(|e| ctx(e, format!("SMN select node {}", self.node)))?;
        self.files
            .set_address(addr)
            .map_err(|e| ctx(e, format!("SMN select address {addr:#010x}")))?;
        Ok(Selected {
            _file: file,
            _seq: seq,
        })
    }
}

/// Both locks of one sequence. Fields drop in declaration order: the flock is released
/// while the process mutex is still held. flock belongs to the open file description, so
/// a second thread on the same [`DebugfsSmn`] would "re-lock" it at once; if the mutex went
/// first, that thread could run while this one's unlock drops the cross-process lock
/// under it.
#[derive(Debug)]
struct Selected<'a> {
    _file: FileLockGuard<'a>,
    _seq: MutexGuard<'static, ()>,
}

fn ctx(e: io::Error, what: String) -> HwError {
    HwError::Io(io::Error::new(e.kind(), format!("{what}: {e}")))
}

/// Parses the kernel's `seq_printf("0x%08x\n")` output.
fn parse_hex_u32(text: &str) -> Option<u32> {
    let t = text.trim();
    let digits = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    u32::from_str_radix(digits, 16).ok()
}

impl SmnAccess for DebugfsSmn {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        let _held = self.select(addr)?;
        match self.files.read_value() {
            Ok(text) => parse_hex_u32(&text).ok_or_else(|| {
                HwError::Other(format!("SMN read {addr:#010x}: unparsable value {text:?}"))
            }),
            // amd_smn_read turns an all-ones read (a "PCI error response") into ENODEV, but
            // all ones is also a legitimate register value (a sign-extended CO of -1).
            // Callers reject it where it is invalid.
            Err(e) if e.raw_os_error() == Some(ENODEV) => Ok(u32::MAX),
            Err(e) => Err(ctx(e, format!("SMN read {addr:#010x}"))),
        }
    }

    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        let _held = self.select(addr)?;
        self.files
            .write_value(val)
            .map_err(|e| ctx(e, format!("SMN write {addr:#010x} = {val:#010x}")))
    }

    fn transaction(&self) -> Result<Transaction<'_>, HwError> {
        Ok(Transaction {
            _guard: Some(self.mailbox_lock.hold()?),
        })
    }
}

/// Debugfs files that behave like the kernel's over any [`SmnAccess`] (tests): one node,
/// and an all-ones read fails with `ENODEV` as `amd_smn_read` makes it.
#[derive(Debug)]
pub struct KernelSmnFiles<S> {
    inner: S,
    address: Mutex<u32>,
}

impl<S> KernelSmnFiles<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            address: Mutex::new(0),
        }
    }
}

impl<S: SmnAccess + fmt::Debug> DebugfsFiles for KernelSmnFiles<S> {
    fn set_node(&self, node: u16) -> io::Result<()> {
        if node == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(ENODEV))
        }
    }
    fn set_address(&self, addr: u32) -> io::Result<()> {
        *lock(&self.address) = addr;
        Ok(())
    }
    fn read_value(&self) -> io::Result<String> {
        let addr = *lock(&self.address);
        match self.inner.read(addr) {
            Ok(u32::MAX) => Err(io::Error::from_raw_os_error(ENODEV)),
            Ok(v) => Ok(format!("0x{v:08x}\n")),
            Err(e) => Err(io::Error::other(e.to_string())),
        }
    }
    fn write_value(&self, val: u32) -> io::Result<()> {
        let addr = *lock(&self.address);
        self.inner
            .write(addr, val)
            .map_err(|e| io::Error::other(e.to_string()))
    }
}

/// One recorded access of a [`MemSmn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmnOp {
    Read(u32),
    Write(u32, u32),
}

/// In-memory SMN space for tests: unwritten registers read as zero; reads of addresses
/// marked with [`MemSmn::fail_reads_at`] fail like a PCI error response.
#[derive(Debug, Default)]
pub struct MemSmn {
    regs: Mutex<HashMap<u32, u32>>,
    failing: Mutex<HashSet<u32>>,
    ops: Mutex<Vec<SmnOp>>,
}

impl MemSmn {
    pub fn new() -> Self {
        Self::default()
    }
    /// Sets a register without recording an access.
    pub fn poke(&self, addr: u32, val: u32) {
        lock(&self.regs).insert(addr, val);
    }
    /// Reads a register without recording an access.
    pub fn peek(&self, addr: u32) -> u32 {
        lock(&self.regs).get(&addr).copied().unwrap_or(0)
    }
    pub fn fail_reads_at(&self, addr: u32) {
        lock(&self.failing).insert(addr);
    }
    /// Every access so far, in order.
    pub fn ops(&self) -> Vec<SmnOp> {
        lock(&self.ops).clone()
    }
}

impl SmnAccess for MemSmn {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        lock(&self.ops).push(SmnOp::Read(addr));
        if lock(&self.failing).contains(&addr) {
            return Err(HwError::Io(io::Error::other(format!(
                "SMN read {addr:#010x}: no such device"
            ))));
        }
        Ok(self.peek(addr))
    }
    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        lock(&self.ops).push(SmnOp::Write(addr, val));
        self.poke(addr, val);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Records whether any node+address+value sequence overlapped another one.
    #[derive(Debug, Default)]
    struct Shared {
        in_flight: AtomicBool,
        overlaps: AtomicUsize,
        completed: AtomicUsize,
        regs: Mutex<HashMap<u32, u32>>,
        address: Mutex<u32>,
    }

    #[derive(Debug)]
    struct RaceFiles(Arc<Shared>);

    fn dawdle() {
        std::thread::sleep(std::time::Duration::from_micros(20));
    }

    impl DebugfsFiles for RaceFiles {
        fn set_node(&self, _node: u16) -> io::Result<()> {
            if self.0.in_flight.swap(true, Ordering::SeqCst) {
                self.0.overlaps.fetch_add(1, Ordering::SeqCst);
            }
            dawdle();
            Ok(())
        }
        fn set_address(&self, addr: u32) -> io::Result<()> {
            *lock(&self.0.address) = addr;
            dawdle();
            Ok(())
        }
        fn read_value(&self) -> io::Result<String> {
            dawdle();
            let addr = *lock(&self.0.address);
            let v = lock(&self.0.regs).get(&addr).copied().unwrap_or(0);
            self.0.in_flight.store(false, Ordering::SeqCst);
            self.0.completed.fetch_add(1, Ordering::SeqCst);
            Ok(format!("0x{v:08x}\n"))
        }
        fn write_value(&self, val: u32) -> io::Result<()> {
            dawdle();
            let addr = *lock(&self.0.address);
            lock(&self.0.regs).insert(addr, val);
            self.0.in_flight.store(false, Ordering::SeqCst);
            self.0.completed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn sequences_are_serialized_across_instances_and_threads() -> Result<(), HwError> {
        let shared = Arc::new(Shared::default());
        let locks = tempfile::tempdir()?;
        // Two independent instances: the lock must be process-wide, not per instance.
        let a = Arc::new(DebugfsSmn::with_files(
            Box::new(RaceFiles(shared.clone())),
            locks.path(),
        )?);
        let b = Arc::new(DebugfsSmn::with_files(
            Box::new(RaceFiles(shared.clone())),
            locks.path(),
        )?);
        let threads: Vec<_> = (0..8u32)
            .map(|t| {
                let smn = if t % 2 == 0 { a.clone() } else { b.clone() };
                std::thread::spawn(move || {
                    for i in 0..40u32 {
                        let addr = 0x1000 * (t + 1) + i * 4;
                        smn.write(addr, t << 16 | i).map_err(|e| e.to_string())?;
                        let got = smn.read(addr).map_err(|e| e.to_string())?;
                        if got != (t << 16 | i) {
                            return Err(format!("thread {t} read {got:#x} at {addr:#x}"));
                        }
                    }
                    Ok::<(), String>(())
                })
            })
            .collect();
        for th in threads {
            let res = th
                .join()
                .map_err(|_| "thread panicked".to_owned())
                .and_then(|r| r);
            assert_eq!(res, Ok(()));
        }
        assert_eq!(
            shared.overlaps.load(Ordering::SeqCst),
            0,
            "sequences interleaved"
        );
        assert_eq!(shared.completed.load(Ordering::SeqCst), 8 * 40 * 2);
        Ok(())
    }

    /// What a second process sees: its own open file description, non-blocking flock.
    fn other_process_can_lock(path: &Path) -> Result<bool, HwError> {
        let f = File::options().read(true).write(true).open(path)?;
        match f.try_lock() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    #[test]
    fn locks_exclude_other_processes_while_held() -> Result<(), HwError> {
        let locks = tempfile::tempdir()?;
        let smn =
            DebugfsSmn::with_files(Box::new(KernelSmnFiles::new(MemSmn::new())), locks.path())?;
        let smn_file = locks.path().join(SMN_LOCK_FILE);
        let mbox_file = locks.path().join(MAILBOX_LOCK_FILE);

        let tx = smn.transaction()?;
        assert!(!other_process_can_lock(&mbox_file)?);
        let held = smn.select(0x10)?;
        assert!(!other_process_can_lock(&smn_file)?);
        drop(held);
        assert!(other_process_can_lock(&smn_file)?);
        drop(tx);
        assert!(other_process_can_lock(&mbox_file)?);
        Ok(())
    }

    #[test]
    fn lock_held_elsewhere_times_out_with_an_error() -> Result<(), HwError> {
        let locks = tempfile::tempdir()?;
        let smn = DebugfsSmn::with_files_and_timeout(
            Box::new(KernelSmnFiles::new(MemSmn::new())),
            locks.path(),
            Duration::from_millis(50),
        )?;
        let other = File::options()
            .read(true)
            .open(locks.path().join(SMN_LOCK_FILE))?;
        other.lock()?;
        assert!(matches!(smn.read(0x10), Err(HwError::Other(_))));
        other.unlock()?;
        assert_eq!(smn.read(0x10)?, 0);
        Ok(())
    }

    #[test]
    fn all_ones_enodev_reads_as_all_ones() -> Result<(), HwError> {
        let locks = tempfile::tempdir()?;
        let mem = Arc::new(MemSmn::new());
        let smn = DebugfsSmn::with_files(Box::new(KernelSmnFiles::new(mem.clone())), locks.path())?;
        smn.write(0x3b1_0a40, u32::MAX)?;
        assert_eq!(smn.read(0x3b1_0a40)?, u32::MAX);
        mem.fail_reads_at(0x3b1_0a44);
        assert!(matches!(smn.read(0x3b1_0a44), Err(HwError::Io(_))));
        Ok(())
    }

    #[test]
    fn fs_files_speak_the_kernel_text_format() -> Result<(), HwError> {
        let dir = tempfile::tempdir()?;
        let locks = tempfile::tempdir()?;
        for f in ["node", "address", "value"] {
            std::fs::write(dir.path().join(f), "0x00000000\n")?;
        }
        let smn = DebugfsSmn::open_dir(dir.path().to_path_buf(), locks.path())?;
        smn.write(0x03b1_0524, 0xdead_beef)?;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("address"))?,
            "0x03b10524\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("value"))?,
            "0xdeadbeef\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("node"))?,
            "0x00000000\n"
        );
        // The kernel's seq_printf output, as read back.
        std::fs::write(dir.path().join("value"), "0x00000001\n")?;
        assert_eq!(smn.read(0x03b1_0570)?, 1);
        std::fs::write(dir.path().join("value"), "garbage\n")?;
        assert!(matches!(smn.read(0x03b1_0570), Err(HwError::Other(_))));
        Ok(())
    }

    #[test]
    fn absent_debugfs_is_unsupported() -> Result<(), HwError> {
        let root = tempfile::tempdir()?;
        assert!(matches!(
            DebugfsSmn::open(root.path()),
            Err(HwError::Unsupported(_))
        ));
        Ok(())
    }
}
