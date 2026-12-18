mod cli;
mod settings;
mod text;
mod transport;
mod tui;
mod units;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::Args;

fn main() -> ExitCode {
    match cli::run(Args::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("frigga: {error:#}");
            ExitCode::FAILURE
        }
    }
}
