//! Embeds the static web UI (`web/`, without `web/dev/`) into the binary: every file whose
//! extension the server has a content type for (docs/api.md "Static files"), whatever its
//! name. `UI_BUILD` names what was embedded: it changes exactly when a served file does.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Keep in step with `http::content_type`.
const SERVED: &[&str] = &[
    "html",
    "js",
    "css",
    "svg",
    "png",
    "woff2",
    "webmanifest",
    "txt",
    "wasm",
];

fn collect(dir: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let key = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if path.is_dir() {
            if key == "dev" {
                continue;
            }
            println!("cargo:rerun-if-changed={}", path.display());
            collect(&path, &key, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| SERVED.contains(&e))
        {
            println!("cargo:rerun-if-changed={}", path.display());
            out.push((key, path));
        }
    }
}

/// FNV-1a, 64 bit: an id for "the same files or not", nothing an attacker is kept out by.
fn fnv1a(hash: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *hash ^= u64::from(*b);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let web = manifest.join("../../web");
    println!("cargo:rerun-if-changed={}", web.display());
    let mut files = Vec::new();
    collect(&web, "", &mut files);
    files.sort();
    let mut build = 0xcbf2_9ce4_8422_2325_u64;
    let mut src = String::from("pub static ASSETS: &[(&str, &[u8])] = &[\n");
    for (key, path) in files {
        // (Path and length too: a renamed file, or bytes moved from one file's end to the
        // next one's start, is another build.)
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => panic!("reading {}: {e}", path.display()),
        };
        fnv1a(&mut build, key.as_bytes());
        fnv1a(&mut build, &[0]);
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        fnv1a(&mut build, &len.to_le_bytes());
        fnv1a(&mut build, &bytes);
        let abs = path.canonicalize().unwrap_or(path);
        let _ = writeln!(
            src,
            "    ({key:?}, include_bytes!({:?})),",
            abs.display().to_string()
        );
    }
    src.push_str("];\n");
    let _ = writeln!(
        src,
        "/// An id of `ASSETS` (paths and bytes): another UI, another id.\n\
         pub const UI_BUILD: &str = \"{build:016x}\";"
    );
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default()).join("web_assets.rs");
    if let Err(e) = std::fs::write(&out, src) {
        panic!("writing {}: {e}", out.display());
    }
}
