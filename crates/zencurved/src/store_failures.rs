//! Store-failure restarts, counted per boot (N1): a store that keeps failing must end in
//! the `error` state with its reason on screen (I8), not in an endless silent restart
//! loop. The count lives under `/run` (cleared by a reboot) and is reset by the first
//! store write that succeeds.

use std::path::Path;

const FILE: &str = "store-failures";
/// Starts that already ended in a store failure, after which the next start stays up in
/// `error` (the third start of a run).
pub const STICKY_AFTER: u32 = 2;

/// Store-failure exits so far in this boot and the last failure's message.
pub fn read(run_dir: &Path) -> Option<(u32, String)> {
    let text = std::fs::read_to_string(run_dir.join(FILE)).ok()?;
    let (count, reason) = text.split_once('\n').unwrap_or((text.as_str(), ""));
    Some((count.trim().parse().ok()?, reason.trim().to_owned()))
}

pub fn record(run_dir: &Path, reason: &str) {
    let count = read(run_dir).map_or(0, |(n, _)| n).saturating_add(1);
    let written = std::fs::create_dir_all(run_dir)
        .and_then(|()| std::fs::write(run_dir.join(FILE), format!("{count}\n{reason}\n")));
    if let Err(e) = written {
        tracing::error!("counting the store failure in {}: {e}", run_dir.display());
    }
}

pub fn clear(run_dir: &Path) {
    match std::fs::remove_file(run_dir.join(FILE)) {
        Ok(()) => tracing::info!("the store works again"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("clearing the store-failure count: {e}"),
    }
}
