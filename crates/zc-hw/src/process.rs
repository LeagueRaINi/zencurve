//! Child processes with a deadline (journalctl, modprobe).

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use zc_core::HwError;

/// Runs `binary args...`, returns stdout. A non-zero exit is an error carrying stderr; a
/// child still running at `timeout` is killed and reported as timed out.
pub(crate) fn run(binary: &Path, args: &[String], timeout: Duration) -> Result<String, HwError> {
    let name = binary.display();
    let mut child = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| HwError::Io(std::io::Error::new(e.kind(), format!("{name}: {e}"))))?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(HwError::Other(format!(
                "{name} timed out after {timeout:?}"
            )));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if !status.success() {
        let msg = String::from_utf8_lossy(&stderr);
        return Err(HwError::Other(format!(
            "{name} failed ({status}): {}",
            msg.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}
