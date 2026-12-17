//! Third-party stress tools, fetched on first boot (DESIGN.md §1: published images carry
//! no third-party binaries): download over HTTPS, or take the official archive from a local
//! directory (a machine without internet), verify the pinned sha256, extract (tar.gz /
//! tar.xz, in Rust), install atomically into `<data>/tools/<name>-<version>/`.
//! stressapptest comes from Debian and is not fetched.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};

pub const MPRIME_VERSION: &str = "30.19b20";
pub const MPRIME_URL: &str =
    "https://download.mersenne.ca/gimps/v30/30.19/p95v3019b20.linux64.tar.gz";
/// Computed from the download in the WSL builder (2026-12-14).
pub const MPRIME_SHA256: &str = "4ce2377e03deb4cf189523136e26401ba08f67857a128e420dd030d00cdca601";

pub const Y_CRUNCHER_VERSION: &str = "0.8.7.9547";
pub const Y_CRUNCHER_URL: &str = "https://github.com/Mysticial/y-cruncher/releases/download/v0.8.7.9547/y-cruncher.v0.8.7.9547-static.tar.xz";
pub const Y_CRUNCHER_SHA256: &str =
    "e22ff344f42763520d2331f19ed6177f3a7c78ac5bd462e9c060c38267181490";

/// Written into an install after it verified; its presence makes an install real.
const MARKER: &str = ".zencurve-sha256";
/// Far above both archives (6 MB / 36 MB): a runaway download is cut off.
const MAX_ARCHIVE_BYTES: u64 = 256 << 20;
const PROGRESS_STEP: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    TarGz,
    TarXz,
}

/// A pinned download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: String,
    pub version: String,
    pub url: String,
    /// Lowercase hex.
    pub sha256: String,
    pub archive: ArchiveKind,
    /// The archive's top directory, stripped on extraction.
    pub strip_prefix: Option<String>,
    /// Must exist (relative to the install) after extraction.
    pub binary: String,
}

impl ToolSpec {
    /// The archive's file name as the official download names it (the last part of the
    /// URL): what the local-file source looks for.
    pub fn file_name(&self) -> &str {
        self.url.rsplit('/').next().unwrap_or(&self.url)
    }
}

/// Where an archive comes from.
#[derive(Debug, Clone, Copy)]
enum Origin<'a> {
    Download,
    File(&'a Path),
}

pub fn mprime() -> ToolSpec {
    ToolSpec {
        name: "mprime".into(),
        version: MPRIME_VERSION.into(),
        url: MPRIME_URL.into(),
        sha256: MPRIME_SHA256.into(),
        archive: ArchiveKind::TarGz,
        strip_prefix: None,
        binary: "mprime".into(),
    }
}

pub fn y_cruncher() -> ToolSpec {
    ToolSpec {
        name: "y-cruncher".into(),
        version: Y_CRUNCHER_VERSION.into(),
        url: Y_CRUNCHER_URL.into(),
        sha256: Y_CRUNCHER_SHA256.into(),
        archive: ArchiveKind::TarXz,
        strip_prefix: Some("y-cruncher v0.8.7.9547-static".into()),
        binary: "Binaries/22-ZN4 ~ Kizuna".into(),
    }
}

/// Every tool the image fetches.
pub fn pinned() -> [ToolSpec; 2] {
    [mprime(), y_cruncher()]
}

/// For the UI.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ToolStatus {
    Missing,
    Downloading { received: u64, total: Option<u64> },
    Verifying,
    Installing,
    Verified { path: PathBuf },
    Failed { reason: String },
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("download failed: {0}")]
    Http(String),
    #[error("download larger than {MAX_ARCHIVE_BYTES} bytes")]
    TooLarge,
    #[error("sha256 mismatch: got {got}, pinned {expected}")]
    Checksum { expected: String, got: String },
    #[error("unsafe archive: {0}")]
    Unsafe(String),
    #[error("archive: {0}")]
    Archive(String),
    #[error("{0} missing after extraction")]
    MissingBinary(String),
    #[error("i/o: {0}")]
    Io(#[from] io::Error),
}

/// The tools directory and the live status of each tool.
#[derive(Debug)]
pub struct Tools {
    dir: PathBuf,
    live: Mutex<BTreeMap<String, ToolStatus>>,
}

impl Tools {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("tools"),
            live: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn install_dir(&self, spec: &ToolSpec) -> PathBuf {
        self.dir.join(format!("{}-{}", spec.name, spec.version))
    }

    fn key(spec: &ToolSpec) -> String {
        format!("{}-{}", spec.name, spec.version)
    }

    /// A complete install: the marker names the pinned archive and every file it lists
    /// has its recorded size; `deep` also re-hashes the executables. A torn install
    /// (power loss before the data reached the disk) fails this and is fetched again.
    fn installed(&self, spec: &ToolSpec, deep: bool) -> Option<PathBuf> {
        let dir = self.install_dir(spec);
        let marker = fs::read_to_string(dir.join(MARKER)).ok()?;
        let mut lines = marker.lines();
        if lines.next()? != format!("archive {}", spec.sha256) {
            return None;
        }
        let mut has_binary = false;
        for line in lines.filter(|l| !l.is_empty()) {
            let mut parts = line.splitn(3, ' ');
            let (size, hash, rel) = (parts.next()?, parts.next()?, parts.next()?);
            let path = dir.join(rel);
            let meta = fs::symlink_metadata(&path).ok()?;
            if !meta.is_file() || meta.len().to_string() != size {
                return None;
            }
            if deep && hash != "-" && sha256_file(&path).ok()? != hash {
                return None;
            }
            has_binary |= rel == spec.binary;
        }
        has_binary.then_some(dir)
    }

    pub fn status(&self, spec: &ToolSpec) -> ToolStatus {
        let live = self
            .live
            .lock()
            .map(|m| m.get(&Self::key(spec)).cloned())
            .unwrap_or_default();
        match (live, self.installed(spec, false)) {
            (
                Some(
                    status @ (ToolStatus::Downloading { .. }
                    | ToolStatus::Verifying
                    | ToolStatus::Installing
                    | ToolStatus::Failed { .. }),
                ),
                _,
            ) => status,
            (Some(ToolStatus::Verified { .. } | ToolStatus::Missing) | None, Some(path)) => {
                ToolStatus::Verified { path }
            }
            (Some(ToolStatus::Verified { .. } | ToolStatus::Missing) | None, None) => {
                ToolStatus::Missing
            }
        }
    }

    fn report(&self, spec: &ToolSpec, status: ToolStatus, progress: &mut dyn FnMut(&ToolStatus)) {
        if let Ok(mut live) = self.live.lock() {
            live.insert(Self::key(spec), status.clone());
        }
        progress(&status);
    }

    /// Install `spec` unless a verified install exists; returns the install directory.
    /// `progress` sees every status change (downloads report every MiB).
    pub fn ensure(
        &self,
        spec: &ToolSpec,
        progress: &mut dyn FnMut(&ToolStatus),
    ) -> Result<PathBuf, FetchError> {
        if let Some(path) = self.installed(spec, true) {
            self.report(spec, ToolStatus::Verified { path: path.clone() }, progress);
            return Ok(path);
        }
        let result = self.fetch(spec, Origin::Download, progress);
        let status = match &result {
            Ok(path) => ToolStatus::Verified { path: path.clone() },
            Err(e) => ToolStatus::Failed {
                reason: e.to_string(),
            },
        };
        self.report(spec, status, progress);
        result
    }

    /// The local-file source: `dir/<file_name>` is copied, verified against the pinned
    /// sha256 and installed like a download. `Ok(None)`: there is no such file. A file that
    /// fails (another hash, a damaged archive) installs nothing and leaves the status as
    /// it was, for the download to try.
    pub fn install_from_dir(
        &self,
        spec: &ToolSpec,
        dir: &Path,
        progress: &mut dyn FnMut(&ToolStatus),
    ) -> Result<Option<PathBuf>, FetchError> {
        let archive = dir.join(spec.file_name());
        if !archive.is_file() {
            return Ok(None);
        }
        match self.fetch(spec, Origin::File(&archive), progress) {
            Ok(path) => {
                self.report(spec, ToolStatus::Verified { path: path.clone() }, progress);
                Ok(Some(path))
            }
            Err(e) => {
                if let Ok(mut live) = self.live.lock() {
                    live.remove(&Self::key(spec));
                }
                progress(&self.status(spec));
                Err(e)
            }
        }
    }

    fn fetch(
        &self,
        spec: &ToolSpec,
        origin: Origin<'_>,
        progress: &mut dyn FnMut(&ToolStatus),
    ) -> Result<PathBuf, FetchError> {
        fs::create_dir_all(&self.dir)?;
        let staging = self.dir.join(format!(".staging-{}", Self::key(spec)));
        remove_tree(&staging)?;
        fs::create_dir(&staging)?;
        let result = self.fetch_into(spec, origin, &staging, progress);
        if let Err(e) = remove_tree(&staging) {
            tracing::warn!("removing {}: {e}", staging.display());
        }
        result
    }

    fn fetch_into(
        &self,
        spec: &ToolSpec,
        origin: Origin<'_>,
        staging: &Path,
        progress: &mut dyn FnMut(&ToolStatus),
    ) -> Result<PathBuf, FetchError> {
        let archive = staging.join("archive");
        self.receive(spec, origin, &archive, progress)?;
        self.report(spec, ToolStatus::Installing, progress);
        let tree = staging.join("tree");
        fs::create_dir(&tree)?;
        extract(spec, &archive, &tree)?;
        if !tree.join(&spec.binary).is_file() {
            return Err(FetchError::MissingBinary(spec.binary.clone()));
        }
        // Every extracted file and directory is on disk before the marker vouches for it.
        let mut manifest = Vec::new();
        seal(&tree, &tree, &mut manifest)?;
        manifest.sort();
        let mut marker = File::create(tree.join(MARKER))?;
        writeln!(marker, "archive {}", spec.sha256)?;
        marker.write_all(manifest.join("\n").as_bytes())?;
        marker.sync_all()?;
        File::open(&tree)?.sync_all()?;
        let dest = self.install_dir(spec);
        // An unverified leftover (no marker) never counts; replace it.
        remove_tree(&dest)?;
        fs::rename(&tree, &dest)?;
        File::open(&self.dir)?.sync_all()?;
        Ok(dest)
    }

    /// The archive into `to` (downloaded, or copied from a local file), hashed on the way;
    /// the pinned sha256 must match.
    fn receive(
        &self,
        spec: &ToolSpec,
        origin: Origin<'_>,
        to: &Path,
        progress: &mut dyn FnMut(&ToolStatus),
    ) -> Result<(), FetchError> {
        let (mut from, total, download): (Box<dyn Read>, Option<u64>, bool) = match origin {
            Origin::Download => {
                let response = agent()
                    .get(&spec.url)
                    .call()
                    .map_err(|e| FetchError::Http(e.to_string()))?;
                let total = response.body().content_length();
                (Box::new(response.into_body().into_reader()), total, true)
            }
            Origin::File(path) => {
                let file = File::open(path)?;
                let len = file.metadata()?.len();
                (Box::new(file), Some(len), false)
            }
        };
        let read_error = |e: io::Error| {
            if download {
                FetchError::Http(e.to_string())
            } else {
                FetchError::Io(e)
            }
        };
        let mut file = BufWriter::new(File::create(to)?);
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 << 10];
        let (mut received, mut reported) = (0u64, 0u64);
        let reading = if download {
            ToolStatus::Downloading { received, total }
        } else {
            ToolStatus::Verifying
        };
        self.report(spec, reading, progress);
        loop {
            let n = match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(read_error(e)),
            };
            let chunk = buf.get(..n).unwrap_or_default();
            hasher.update(chunk);
            file.write_all(chunk)?;
            received += u64::try_from(n).unwrap_or(u64::MAX);
            if received > MAX_ARCHIVE_BYTES {
                return Err(FetchError::TooLarge);
            }
            if download && received - reported >= PROGRESS_STEP {
                reported = received;
                self.report(spec, ToolStatus::Downloading { received, total }, progress);
            }
        }
        if download {
            self.report(spec, ToolStatus::Downloading { received, total }, progress);
        }
        file.into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()?;
        self.report(spec, ToolStatus::Verifying, progress);
        let got: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if got != spec.sha256.to_ascii_lowercase() {
            return Err(FetchError::Checksum {
                expected: spec.sha256.clone(),
                got,
            });
        }
        Ok(())
    }
}

fn agent() -> ureq::Agent {
    // rustls deprecates ring for lacking post-quantum key exchange; the archives are
    // pinned by sha256 anyway, and ring spares the image aws-lc's C build.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_global(Some(Duration::from_secs(30 * 60)))
        .build()
        .new_agent()
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(buf.get(..n).unwrap_or_default()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// fsync every regular file and directory under `dir`, recording `<size> <sha256 or -> <path>`
/// per file (executables carry their hash).
fn seal(root: &Path, dir: &Path, manifest: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            seal(root, &path, manifest)?;
        } else if meta.is_file() {
            File::open(&path)?.sync_all()?;
            let hash = if meta.permissions().mode() & 0o111 != 0 {
                sha256_file(&path)?
            } else {
                "-".into()
            };
            let rel = path
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(|| {
                    io::Error::other(format!("{} is not a UTF-8 path", path.display()))
                })?;
            manifest.push(format!("{} {hash} {rel}", meta.len()));
        }
    }
    File::open(dir)?.sync_all()
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn extract(spec: &ToolSpec, archive: &Path, tree: &Path) -> Result<(), FetchError> {
    let file = BufReader::new(File::open(archive)?);
    match spec.archive {
        ArchiveKind::TarGz => unpack(flate2::read::GzDecoder::new(file), spec, tree),
        // Streamed: only the dictionary (8 MiB for these archives, capped at 64 MiB) and a
        // read buffer are held, never the decompressed tar.
        ArchiveKind::TarXz => {
            let decoder = xz4rust::XzDecoder::in_heap_with_alloc_dict_size(8 << 20, 64 << 20);
            let buffer = NonZeroUsize::new(64 << 10)
                .ok_or_else(|| FetchError::Archive("zero read buffer".into()))?;
            unpack(
                xz4rust::XzReader::new_with_buffer_size_and_decoder(file, buffer, decoder),
                spec,
                tree,
            )
        }
    }
}

fn plain(path: &Path) -> bool {
    path.components().all(|c| match c {
        Component::Normal(_) | Component::CurDir => true,
        Component::ParentDir | Component::RootDir | Component::Prefix(_) => false,
    })
}

/// Extract regular files, directories and relative in-tree symlinks; anything else, or a
/// path escaping the tree, refuses the whole archive.
fn unpack<R: Read>(stream: R, spec: &ToolSpec, tree: &Path) -> Result<(), FetchError> {
    let mut archive = tar::Archive::new(stream);
    unpack_entries(&mut archive, spec, tree)?;
    // Read past the tar end-of-archive blocks to the end of the stream, so the
    // decompressor checks its trailer (gzip CRC32, xz CRC64 and index).
    io::copy(&mut archive.into_inner(), &mut io::sink())
        .map_err(|e| FetchError::Archive(format!("compressed stream: {e}")))?;
    Ok(())
}

fn unpack_entries<R: Read>(
    archive: &mut tar::Archive<R>,
    spec: &ToolSpec,
    tree: &Path,
) -> Result<(), FetchError> {
    for entry in archive
        .entries()
        .map_err(|e| FetchError::Archive(e.to_string()))?
    {
        let mut entry = entry.map_err(|e| FetchError::Archive(e.to_string()))?;
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| FetchError::Archive(e.to_string()))?
            .into_owned();
        let rel = match &spec.strip_prefix {
            Some(prefix) => path
                .strip_prefix(prefix)
                .map_err(|_| FetchError::Unsafe(format!("{} outside {prefix}", path.display())))?
                .to_path_buf(),
            None => path.clone(),
        };
        if !plain(&rel) {
            return Err(FetchError::Unsafe(path.display().to_string()));
        }
        if rel.as_os_str().is_empty() {
            continue;
        }
        if kind.is_symlink() {
            let target = entry
                .link_name()
                .map_err(|e| FetchError::Archive(e.to_string()))?;
            if !target
                .as_deref()
                .is_some_and(|t| plain(t) && t.parent().is_none_or(|p| p.as_os_str().is_empty()))
            {
                return Err(FetchError::Unsafe(format!(
                    "{} links outside its directory",
                    path.display()
                )));
            }
        } else if !(kind.is_file() || kind.is_dir()) {
            return Err(FetchError::Unsafe(format!(
                "{} is a {kind:?} entry",
                path.display()
            )));
        }
        let dest = tree.join(&rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        entry
            .unpack(&dest)
            .map_err(|e| FetchError::Archive(format!("{}: {e}", path.display())))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    /// Serves `body` for every request; counts requests.
    fn serve(body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/tool.tar", listener.local_addr().expect("addr"));
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                counter.fetch_add(1, Ordering::SeqCst);
                let mut req = [0u8; 4096];
                let _ = stream.read(&mut req);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (url, hits)
    }

    fn tar_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data) in entries {
            let mut header = tar::Header::new_gnu();
            let name = header.as_gnu_mut().expect("gnu").name.as_mut_slice();
            name.get_mut(..path.len())
                .expect("short path")
                .copy_from_slice(path.as_bytes());
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            builder.append(&header, *data).expect("append");
        }
        builder.into_inner().expect("tar")
    }

    fn sha(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(bytes).expect("gz");
        gz.finish().expect("gz")
    }

    fn spec(url: &str, sha256: String, archive: ArchiveKind) -> ToolSpec {
        ToolSpec {
            name: "tool".into(),
            version: "1".into(),
            url: url.into(),
            sha256,
            archive,
            strip_prefix: Some("tool-1".into()),
            binary: "bin/tool".into(),
        }
    }

    #[test]
    fn only_a_verified_safe_archive_is_installed_and_only_once() {
        let good = tar_with(&[
            ("tool-1/bin/tool", b"#!/bin/sh\n"),
            ("tool-1/README", b"hi"),
        ]);
        let mut xz = Vec::new();
        lzma_rs::xz_compress(&mut io::Cursor::new(&good), &mut xz).expect("xz");
        let evil = gzip(&tar_with(&[
            ("tool-1/bin/tool", b"x"),
            ("tool-1/../../escaped", b"x"),
        ]));

        for (archive, kind) in [(gzip(&good), ArchiveKind::TarGz), (xz, ArchiveKind::TarXz)] {
            let data = tempfile::tempdir().expect("tempdir");
            let tools = Tools::new(data.path());
            let (url, hits) = serve(archive.clone());
            let spec = spec(&url, sha(&archive), kind);
            let mut seen = Vec::new();
            let path = tools
                .ensure(&spec, &mut |s| seen.push(s.clone()))
                .expect("installs");
            assert_eq!(path, tools.install_dir(&spec));
            let tool = path.join("bin/tool");
            assert_eq!(fs::read(&tool).expect("tool"), b"#!/bin/sh\n");
            assert_eq!(
                fs::metadata(&tool).expect("meta").permissions().mode() & 0o111,
                0o111
            );
            let size = u64::try_from(archive.len()).expect("len");
            assert!(
                seen.contains(&ToolStatus::Downloading {
                    received: size,
                    total: Some(size)
                }),
                "{seen:?}"
            );
            assert_eq!(
                seen.last(),
                Some(&ToolStatus::Verified { path: path.clone() })
            );
            assert_eq!(
                tools.status(&spec),
                ToolStatus::Verified { path: path.clone() }
            );
            // A second boot finds the verified install without downloading.
            assert_eq!(
                Tools::new(data.path())
                    .ensure(&spec, &mut |_| {})
                    .expect("cached"),
                path
            );
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            // A torn install (same size, wrong bytes) is not an install: fetched again.
            fs::write(&tool, b"#!/bin/sx\n").expect("corrupt");
            Tools::new(data.path())
                .ensure(&spec, &mut |_| {})
                .expect("refetched");
            assert_eq!(fs::read(&tool).expect("tool"), b"#!/bin/sh\n");
            assert_eq!(hits.load(Ordering::SeqCst), 2);
        }

        // A wrong hash and a path escaping the tree install nothing.
        let bad_hash = (gzip(&good), "0".repeat(64), "sha256 mismatch");
        let escaping = (evil.clone(), sha(&evil), "unsafe archive");
        for (archive, sha256, reason) in [bad_hash, escaping] {
            let data = tempfile::tempdir().expect("tempdir");
            let tools = Tools::new(data.path());
            let (url, _) = serve(archive);
            let spec = spec(&url, sha256, ArchiveKind::TarGz);
            let err = tools.ensure(&spec, &mut |_| {}).expect_err("refused");
            assert!(err.to_string().contains(reason), "{err}");
            assert!(
                matches!(tools.status(&spec), ToolStatus::Failed { reason: r } if r.contains(reason))
            );
            let leftovers: Vec<_> = fs::read_dir(data.path().join("tools"))
                .expect("dir")
                .collect();
            assert!(leftovers.is_empty(), "{leftovers:?}");
            assert!(
                !data.path().join("escaped").exists()
                    && !data.path().join("tools/escaped").exists()
            );
        }
    }

    /// The offline source: only a file with the download's name and the pinned hash is
    /// installed, without the network; another hash installs nothing and leaves the tool
    /// missing for the download.
    #[test]
    fn a_local_archive_installs_only_under_its_name_and_hash() {
        let good = gzip(&tar_with(&[("tool-1/bin/tool", b"#!/bin/sh\n")]));
        // Nothing listens there: any download attempt would fail.
        let spec = spec(
            "http://127.0.0.1:9/dl/tool-1.tar.gz",
            sha(&good),
            ArchiveKind::TarGz,
        );
        assert_eq!(spec.file_name(), "tool-1.tar.gz");

        let data = tempfile::tempdir().expect("tempdir");
        let drive = tempfile::tempdir().expect("tempdir");
        let tools = Tools::new(data.path());
        // Another name is not looked at.
        fs::write(drive.path().join("tool.tar.gz"), &good).expect("write");
        assert!(
            tools
                .install_from_dir(&spec, drive.path(), &mut |_| {})
                .expect("no file")
                .is_none()
        );
        // The right name with other bytes: refused, nothing installed, still missing.
        fs::write(drive.path().join("tool-1.tar.gz"), b"not the archive").expect("write");
        let err = tools
            .install_from_dir(&spec, drive.path(), &mut |_| {})
            .expect_err("wrong hash");
        assert!(matches!(err, FetchError::Checksum { .. }), "{err}");
        assert_eq!(tools.status(&spec), ToolStatus::Missing);
        assert!(!tools.install_dir(&spec).exists());
        // The real archive: installed and verified, as a download would be.
        fs::write(drive.path().join("tool-1.tar.gz"), &good).expect("write");
        let path = tools
            .install_from_dir(&spec, drive.path(), &mut |_| {})
            .expect("installs")
            .expect("found");
        assert_eq!(
            fs::read(path.join("bin/tool")).expect("tool"),
            b"#!/bin/sh\n"
        );
        assert_eq!(
            tools.status(&spec),
            ToolStatus::Verified { path: path.clone() }
        );
        assert_eq!(
            Tools::new(data.path())
                .ensure(&spec, &mut |_| {})
                .expect("cached"),
            path
        );
    }

    /// Run by hand: `cargo test -p zc-stress -- --ignored pinned_archives`.
    #[test]
    #[ignore = "downloads ~42 MB from the pinned URLs"]
    fn pinned_archives_install_from_the_network() {
        let data = tempfile::tempdir().expect("tempdir");
        let tools = Tools::new(data.path());
        for spec in pinned() {
            let path = tools
                .ensure(&spec, &mut |_| {})
                .expect("pinned tool installs");
            assert!(path.join(&spec.binary).is_file());
        }
    }
}
