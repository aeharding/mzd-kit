// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzdctl` binary entry point.

use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let code = mzdctl::run_from_args(&args, &mut stdout, &mut stderr);
    ExitCode::from(code)
}
