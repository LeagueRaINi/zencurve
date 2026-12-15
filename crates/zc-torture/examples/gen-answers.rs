//! Regenerates the answer table:
//! `cargo run --release -p zc-torture --example gen-answers > crates/zc-torture/src/answers.rs`

fn main() {
    print!("{}", zc_torture::reference::render_table());
}
