//! Small sysfs/procfs readers. A missing or malformed file is `None`, never a panic.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// File contents with surrounding whitespace removed; `None` if unreadable.
pub(crate) fn read_trim(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
}

pub(crate) fn read_u64(path: &Path) -> Option<u64> {
    read_trim(path)?.parse().ok()
}

pub(crate) fn read_i64(path: &Path) -> Option<i64> {
    read_trim(path)?.parse().ok()
}

/// Parse a sysfs CPU list ("0-15,32-47"). A malformed part is skipped, so a transient bad
/// read degrades to a smaller set (upstream `_parse_cpu_ranges`).
pub fn parse_cpu_list(text: &str) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    for part in text.trim().split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('-') {
            Some((lo, hi)) => {
                if let (Ok(lo), Ok(hi)) = (lo.trim().parse::<u32>(), hi.trim().parse::<u32>()) {
                    out.extend(lo..=hi);
                }
            }
            None => {
                if let Ok(v) = part.parse::<u32>() {
                    out.insert(v);
                }
            }
        }
    }
    out
}

/// Directory entries of `dir` (sorted by file name); empty if unreadable.
pub(crate) fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(Result::ok).map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    };
    out.sort();
    out
}

/// Joins an absolute system path ("/sys/...") under `root`.
pub(crate) fn under(root: &Path, abs: &str) -> PathBuf {
    root.join(abs.trim_start_matches('/'))
}

/// Numeric suffix after `prefix` in a file name ("cpu12" -> 12).
pub(crate) fn numeric_suffix(name: &str, prefix: &str) -> Option<u32> {
    let rest = name.strip_prefix(prefix)?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_list_parses_ranges_and_skips_garbage() {
        let set = parse_cpu_list("0-3,8,x-2,10-11\n");
        assert_eq!(
            set.into_iter().collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 8, 10, 11]
        );
        assert!(parse_cpu_list("").is_empty());
    }

    #[test]
    fn numeric_suffix_rejects_non_digits() {
        assert_eq!(numeric_suffix("cpu12", "cpu"), Some(12));
        assert_eq!(numeric_suffix("cpufreq", "cpu"), None);
        assert_eq!(numeric_suffix("cpu", "cpu"), None);
    }
}
