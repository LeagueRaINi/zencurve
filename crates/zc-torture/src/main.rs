//! `zc-torture`: see the crate documentation and `--help`.

use zc_torture::protocol::EXIT_INTERNAL;
use zc_torture::run::{Options, USAGE, fail, run};

/// Give SIGSEGV and SIGBUS back their default action: death. Rust's runtime handles both
/// to recognise a stack overflow; for any other fault its handler steps aside and returns,
/// which retries the instruction. On a core under test a fault that does not repeat would
/// so pass unseen, and it is exactly the evidence this program exists to produce.
#[allow(unsafe_code)]
fn die_on_memory_faults() {
    for signal in [libc::SIGSEGV, libc::SIGBUS] {
        // SAFETY: installs the default disposition, no handler; valid at any time in any thread.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
}

fn main() {
    die_on_memory_faults();
    // A panic is not a result. Die by SIGABRT in every build profile, so that whoever
    // judges the run sees a crash and never an exit code that could mean something else.
    std::panic::set_hook(Box::new(|info| {
        eprintln!("zc-torture: {info}");
        std::process::abort();
    }));
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        eprintln!("{USAGE}");
        std::process::exit(EXIT_INTERNAL);
    }
    let code = match Options::parse(args) {
        Ok(options) => run(&options),
        Err(why) => {
            eprintln!("zc-torture: {why}\n{USAGE}");
            fail(&why)
        }
    };
    std::process::exit(code);
}
