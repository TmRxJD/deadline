use deadline::{
    administration, create, load, record_system, report, system_reading, Result, SystemClock,
};
use serde::de::DeserializeOwned;
use serde_json::json;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "\
Usage:
  deadline init <journal> <plan.json>
  deadline record <journal> <event.json>
  deadline status <journal>
  deadline admin <journal> <queue> [--watch]
";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("deadline: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [help] if help == "--help" || help == "-h" => print!("{USAGE}"),
        [version] if version == "--version" || version == "-V" => {
            println!("deadline {}", env!("CARGO_PKG_VERSION"));
        }
        [command, journal, plan] if command == "init" => {
            create(Path::new(journal), read_json(plan)?, &SystemClock::new())?;
            println!("{}", json!({"sequence": 0}));
        }
        [command, journal, event] if command == "record" => {
            let entry = record_system(Path::new(journal), read_json(event)?)?;
            println!("{}", json!({"sequence": entry.seq, "stamp": entry.stamp}));
        }
        [command, journal] if command == "status" => {
            let journal = load(Path::new(journal))?;
            let report = report(&journal, system_reading(&journal))?;
            println!("{}", serde_json::to_string(&report)?);
        }
        [command, journal, queue] if command == "admin" => {
            administration::run(Path::new(journal), Path::new(queue), false)?;
        }
        [command, journal, queue, watch] if command == "admin" && watch == "--watch" => {
            administration::run(Path::new(journal), Path::new(queue), true)?;
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE.trim()).into()),
    }
    Ok(())
}

fn read_json<T: DeserializeOwned>(path: &OsStr) -> Result<T> {
    Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
}
