//! `zc-torture`: see the crate documentation and `--help`.

use zc_torture::protocol::EXIT_INTERNAL;
use zc_torture::run::{Options, USAGE, fail, run};

fn main() {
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
