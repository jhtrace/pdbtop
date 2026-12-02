mod demo;
// The event decoders are only called from the Windows ETW code.
#[cfg_attr(not(windows), allow(dead_code))]
mod events;
// PDB folder search is only used on Windows.
#[cfg_attr(not(windows), allow(dead_code))]
mod folders;
mod memory;
mod profile;
mod source;
mod text;
mod ui;
#[cfg(windows)]
mod windows;

use std::process::ExitCode;

use clap::Parser;

use profile::Filter;
use source::SourceMap;
use ui::{Options, System};

/// Live view of the functions using the most CPU on this machine, with
/// source lines from your PDBs. Run it from an administrator terminal.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Only show this process id.
    #[arg(long)]
    pid: Option<u32>,

    /// Only show processes with this name, for example `app` or `app.exe`.
    #[arg(long)]
    name: Option<String>,

    /// Folder with PDB files, searched with its subfolders. Can be repeated.
    #[arg(long = "symbols", value_name = "DIR")]
    symbol_paths: Vec<String>,

    /// Folder with a copy of the source code. Files are matched by the end
    /// of their build path, so the build machine's folders do not matter.
    /// Can be repeated.
    #[arg(long = "source", value_name = "DIR")]
    source_folders: Vec<String>,

    /// Rewrite source paths from the build machine, as FROM=TO. Can be repeated.
    #[arg(long = "source-map", value_name = "FROM=TO")]
    source_map: Vec<String>,

    /// How many seconds of samples the table covers.
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=60))]
    window: u64,

    /// Sample for this many seconds, print a text report and exit.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=3600))]
    seconds: Option<u64>,

    /// Rows in the text report.
    #[arg(long, default_value_t = 25)]
    top: usize,

    /// Also record every heap allocation of the --name or --pid process
    /// with its call stack, to see which code holds memory. Slows that
    /// process down while it runs.
    #[arg(long)]
    heap: bool,

    /// Show made-up data to try the screen. Works anywhere, no admin needed.
    #[arg(long)]
    demo: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("pdbtop: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), String> {
    let options = Options {
        filter: Filter {
            pid: args.pid,
            name: args.name.clone(),
        },
        window_seconds: args.window as usize,
        source_map: SourceMap::new(
            &args.source_map,
            folder_args("--source", &args.source_folders)?,
        )?,
    };

    if args.demo {
        let mut system = demo::DemoSystem::new(args.heap);
        return show(&mut system, &options, &args);
    }
    run_on_this_machine(&options, &args)
}

fn folder_args(option: &str, values: &[String]) -> Result<Vec<std::path::PathBuf>, String> {
    values
        .iter()
        .map(|value| folders::existing_folder(option, value))
        .collect()
}

fn show(system: &mut dyn System, options: &Options, args: &Args) -> Result<(), String> {
    match args.seconds {
        Some(seconds) => ui::print_report(system, options, seconds, args.top),
        None => ui::run_live(system, options).map_err(|e| e.to_string())?,
    }
    Ok(())
}

#[cfg(windows)]
fn run_on_this_machine(options: &Options, args: &Args) -> Result<(), String> {
    if !windows::is_elevated() {
        return Err(
            "CPU sampling needs administrator rights. Open the terminal with \"Run as administrator\" and try again."
                .to_string(),
        );
    }
    let symbol_folders: Vec<String> = folder_args("--symbols", &args.symbol_paths)?
        .iter()
        .flat_map(|folder| folders::pdb_folders(folder))
        .map(|folder| folder.display().to_string())
        .collect();
    let mut system = windows::WindowsSystem::start(&symbol_folders, &options.filter, args.heap)?;
    show(&mut system, options, args)
}

#[cfg(not(windows))]
fn run_on_this_machine(_options: &Options, _args: &Args) -> Result<(), String> {
    Err(
        "pdbtop samples with ETW, so it only runs on Windows. Try --demo to see the screen."
            .to_string(),
    )
}
