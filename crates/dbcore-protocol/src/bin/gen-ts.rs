//! Regenerates the tracked TypeScript protocol definitions.
//!
//! Usage: `cargo run -p dbcore-protocol --bin gen-ts [-- <out-dir>]`

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let out_dir = std::env::args_os()
        .nth(1)
        .map_or_else(dbcore_protocol::typegen::default_out_dir, PathBuf::from);
    match dbcore_protocol::typegen::generate(&out_dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("gen-ts: failed to write {}: {err}", out_dir.display());
            ExitCode::FAILURE
        }
    }
}
