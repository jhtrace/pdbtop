// No console window on double click; see windows::use_parent_console.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod demo;
// The ETW decoders are Windows only; Linux shares the event types.
#[cfg_attr(not(windows), allow(dead_code))]
mod events;
// PDB folder search is only used on Windows.
#[cfg_attr(not(windows), allow(dead_code))]
mod folders;
mod gui;
mod memory;
mod profile;
mod saved;
mod source;
mod text;
mod ui;
// Recording waits is only implemented on Windows so far.
#[cfg_attr(not(windows), allow(dead_code))]
mod waits;
// Only the Windows symbol code reads unwind data.
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg_attr(not(windows), allow(dead_code))]
mod unwind;
#[cfg(windows)]
mod windows;

use std::process::ExitCode;

use clap::Parser;

use profile::{Filter, Period};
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

    /// Show only the last this many seconds instead of everything since
    /// the start.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=60))]
    window: Option<u64>,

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

    /// Also record where the threads of the --name or --pid process wait
    /// (locks, sleeps, I/O) and which code woke them. With --seconds.
    #[arg(long)]
    waits: bool,

    /// Use the terminal screen instead of the window.
    #[arg(long)]
    tui: bool,

    /// Show made-up data to try the screen. Works anywhere, no admin needed.
    #[arg(long)]
    demo: bool,
}

fn main() -> ExitCode {
    #[cfg(windows)]
    windows::use_parent_console();
    // Quit quietly when the reader of a piped report goes away (`| head`)
    // instead of panicking on the failed write.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    // SAFETY: setting a signal back to its default action at startup.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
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
    if args.seconds.is_none() && !args.tui {
        return run_window(&args);
    }
    let options = Options {
        filter: Filter {
            pid: args.pid,
            name: args.name.clone(),
        },
        period: period(&args),
        source_map: SourceMap::new(
            &args.source_map,
            folder_args("--source", &args.source_folders)?,
        )?,
    };

    if args.demo {
        let mut system = demo::DemoSystem::new(args.heap);
        if args.waits {
            system.start_waits(&[])?;
        }
        return show(&mut system, &options, &args);
    }
    run_on_this_machine(&options, &args)
}

/// Opens the window. The profiler itself starts on the window's worker
/// thread, so a missing admin right shows up as a message in the window.
fn run_window(args: &Args) -> Result<(), String> {
    // Folders added in the window on an earlier run.
    let saved = saved::load();
    let settings = gui::Settings {
        pid: args.pid,
        name: args.name.clone(),
        symbol_folders: saved::merge(
            folder_args("--symbols", &args.symbol_paths)?,
            &saved.symbols,
        ),
        source_folders: saved::merge(
            folder_args("--source", &args.source_folders)?,
            &saved.sources,
        ),
        source_maps: args.source_map.clone(),
        period: period(args),
        heap: args.heap,
    };
    // Checked here so a bad value is reported before the window opens.
    SourceMap::new(&args.source_map, Vec::new())?;

    let demo = args.demo;
    let start: gui::Start = Box::new(move |symbol_folders: &[String]| {
        if demo {
            return Ok(Box::new(demo::DemoSystem::new(false)) as Box<dyn System>);
        }
        start_profiler(symbol_folders)
    });
    gui::run(start, settings)
}

#[cfg(windows)]
fn start_profiler(symbol_folders: &[String]) -> Result<Box<dyn System>, String> {
    if !windows::is_elevated() {
        return Err("Sampling the CPU needs administrator rights.".to_string());
    }
    let system = windows::WindowsSystem::start(symbol_folders, &Filter::default(), false)?;
    Ok(Box::new(system))
}

#[cfg(target_os = "linux")]
fn start_profiler(symbol_folders: &[String]) -> Result<Box<dyn System>, String> {
    Ok(Box::new(linux::LinuxSystem::start(symbol_folders)?))
}

#[cfg(target_os = "macos")]
fn start_profiler(symbol_folders: &[String]) -> Result<Box<dyn System>, String> {
    Ok(Box::new(macos::MacSystem::start(
        symbol_folders,
        &Filter::default(),
    )?))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn start_profiler(_symbol_folders: &[String]) -> Result<Box<dyn System>, String> {
    Err("pdbtop does not support this system yet. Try --demo to see the window.".to_string())
}

fn period(args: &Args) -> Period {
    match args.window {
        Some(seconds) => Period::Last(seconds as usize),
        None => Period::All,
    }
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
        None => {
            #[cfg(windows)]
            windows::open_own_console();
            ui::run_live(system, options).map_err(|e| e.to_string())?
        }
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
    if args.waits {
        system.start_waits(&windows::find_filter_pids(&options.filter)?)?;
    }
    show(&mut system, options, args)
}

#[cfg(target_os = "linux")]
fn run_on_this_machine(options: &Options, args: &Args) -> Result<(), String> {
    if args.heap {
        return Err("--heap is not available on Linux yet.".to_string());
    }
    let symbol_folders: Vec<String> = folder_args("--symbols", &args.symbol_paths)?
        .iter()
        .map(|folder| folder.display().to_string())
        .collect();
    let mut system = linux::LinuxSystem::start(&symbol_folders)?;
    show(&mut system, options, args)
}

#[cfg(target_os = "macos")]
fn run_on_this_machine(options: &Options, args: &Args) -> Result<(), String> {
    if args.heap {
        return Err("--heap is not available on macOS yet.".to_string());
    }
    if options.filter.pid.is_none() && options.filter.name.is_none() {
        return Err(
            "On macOS pdbtop samples one program at a time: give it with --name or --pid."
                .to_string(),
        );
    }
    let symbol_folders: Vec<String> = folder_args("--symbols", &args.symbol_paths)?
        .iter()
        .map(|folder| folder.display().to_string())
        .collect();
    let mut system = macos::MacSystem::start(&symbol_folders, &options.filter)?;
    show(&mut system, options, args)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn run_on_this_machine(_options: &Options, _args: &Args) -> Result<(), String> {
    Err("pdbtop does not support this system yet. Try --demo to see the screen.".to_string())
}
