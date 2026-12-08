mod capture;
mod compare;
mod demo;
// The ETW decoders are Windows only; Linux shares the event types.
#[cfg_attr(not(windows), allow(dead_code))]
mod events;
// PDB folder search is only used on Windows.
#[cfg_attr(not(windows), allow(dead_code))]
mod folders;
mod gui;
mod mcp;
mod memory;
mod own;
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

use profile::{Filter, HISTORY_SECONDS, Period};
use source::SourceMap;
use ui::{Options, System};

/// Shows the functions that use the CPU, hold memory that keeps growing
/// and wait, with source lines from your PDBs. Run it from an
/// administrator terminal.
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

    /// Wait for the --name program to start, then record its CPU and heap
    /// (and waits, with --waits) from its first moment. Works also on Windows versions that do
    /// not pass heap recording on to a program already running.
    #[arg(long)]
    next_start: bool,

    /// With --next-start: give up when the program has not started after
    /// this many seconds.
    #[arg(long, value_name = "SECONDS", requires = "next_start")]
    start_timeout: Option<u64>,

    /// Use the terminal screen instead of the window.
    #[arg(long)]
    tui: bool,

    /// Show made-up data to try the screen. Works anywhere, no admin needed.
    #[arg(long)]
    demo: bool,

    /// Save the recording to this file, to look at later with --open.
    /// With --seconds: records without a window, then saves.
    #[arg(long, value_name = "FILE")]
    save: Option<std::path::PathBuf>,

    /// Open a recording saved with --save or the window's Save button.
    #[arg(long, value_name = "FILE")]
    open: Option<std::path::PathBuf>,

    /// With --open: print the recording as a text report instead of
    /// opening the window.
    #[arg(long, requires = "open")]
    report: bool,

    /// Compare two recordings, for example of the version before a change
    /// and the one after: which functions hold more memory or use more
    /// CPU than before. Prints a text report.
    #[arg(long, num_args = 2, value_names = ["OLD", "NEW"])]
    compare: Vec<std::path::PathBuf>,

    /// CPU samples a second on every CPU (Windows only). Fewer make the
    /// machine and pdbtop lighter, at the cost of detail. Windows'
    /// default is 1000.
    #[arg(long, value_name = "PER_SECOND", value_parser = clap::value_parser!(u32).range(10..=8000))]
    rate: Option<u32>,

    /// Print the running processes, id and name, and exit.
    #[arg(long)]
    list: bool,
}

fn main() -> ExitCode {
    #[cfg(windows)]
    windows::report_crashes();
    // Quit quietly when the reader of a piped report goes away (`| head`)
    // instead of panicking on the failed write.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    // SAFETY: setting a signal back to its default action at startup.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    // `pdbtop mcp` serves Claude Code and other MCP clients.
    let result = if std::env::args().nth(1).as_deref() == Some("mcp") {
        mcp::serve(std::env::args().skip(2).collect())
    } else {
        run(Args::parse())
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("pdbtop: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), String> {
    if args.list {
        for (pid, name) in running_processes()? {
            println!("{pid:>7}  {name}");
        }
        return Ok(());
    }
    if let [old, new] = args.compare.as_slice() {
        let filter = Filter {
            pid: args.pid,
            name: args.name.clone(),
        };
        return compare::print_comparison(old, new, &filter, args.top);
    }
    if let Some(path) = &args.open
        && args.report
    {
        let mut replay = capture::Replay::open(path)?;
        if replay.has_heap() {
            replay.start_heap(&[])?;
        }
        let options = Options {
            filter: Filter {
                pid: args.pid.or(replay.pid()),
                name: args.name.clone(),
            },
            period: Period::All,
            source_map: SourceMap::new(
                &args.source_map,
                folder_args("--source", &args.source_folders)?,
            )?,
        };
        ui::print_recording_report(&mut replay, &options, args.top);
        return Ok(());
    }
    if args.save.is_some() && args.seconds.is_none() {
        return Err(
            "--save records without a window, so it needs --seconds. In the window, use Save."
                .to_string(),
        );
    }
    if args.save.is_some() && args.seconds.is_some_and(|s| s > HISTORY_SECONDS as u64) {
        return Err(format!(
            "--save keeps at most {HISTORY_SECONDS} seconds. Use --seconds {HISTORY_SECONDS} or less."
        ));
    }
    if args.next_start && args.name.is_none() {
        return Err("--next-start needs the program to wait for: --name app.exe".to_string());
    }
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
        return show(Box::new(system), &options, &args);
    }
    run_on_this_machine(&options, &args)
}

/// Opens the window. The profiler itself starts on the window's worker
/// thread, so a missing admin right shows up as a message in the window.
fn run_window(args: &Args) -> Result<(), String> {
    // Folders added in the window on an earlier run.
    let saved = saved::load();
    let wait_for = args.name.clone().filter(|_| args.next_start);
    let settings = gui::Settings {
        pid: args.pid,
        // A program waited for is picked when it starts, not before.
        name: args.name.clone().filter(|_| !args.next_start),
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
        sample_rate: args.rate,
        wait_for,
        opened: None,
    };
    // Checked here so a bad value is reported before the window opens.
    SourceMap::new(&args.source_map, Vec::new())?;

    if let Some(path) = &args.open {
        let replay = capture::Replay::open(path)?;
        let settings = gui::Settings {
            pid: replay.pid(),
            heap: replay.has_heap(),
            wait_for: None,
            opened: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            ..settings
        };
        let start: gui::Start =
            Box::new(move |_: &[String]| Ok(Box::new(replay) as Box<dyn System>));
        return open_window(start, settings);
    }

    // What the window records can be saved with its Save button.
    let demo = args.demo;
    let start: gui::Start = Box::new(move |symbol_folders: &[String]| {
        let system = if demo {
            Box::new(demo::DemoSystem::new(false)) as Box<dyn System>
        } else {
            start_profiler(symbol_folders)?
        };
        Ok(Box::new(capture::Taped::new(system, None)) as Box<dyn System>)
    });
    open_window(start, settings)
}

fn open_window(start: gui::Start, settings: gui::Settings) -> Result<(), String> {
    #[cfg(windows)]
    windows::hide_own_console();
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

fn running_processes() -> Result<Vec<(u32, String)>, String> {
    #[cfg(windows)]
    return Ok(windows::running_processes());
    #[cfg(target_os = "linux")]
    return Ok(linux::running_processes());
    #[allow(unreachable_code)]
    Err("Listing processes is not available on this system yet.".to_string())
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

fn show(system: Box<dyn System>, options: &Options, args: &Args) -> Result<(), String> {
    let mut system = system;
    if let Some(path) = &args.save {
        let mut taped = capture::Taped::new(system, None);
        let pid = options.filter.pid.or_else(|| {
            let name = options.filter.name.as_deref()?;
            let processes = taped.processes();
            let found = processes
                .iter()
                .find(|(_, p)| profile::name_matches(p, name));
            found.map(|(pid, _)| *pid)
        });
        taped.watch(pid);
        ui::print_report(&mut taped, options, args.seconds.unwrap_or(10), args.top);
        let seconds = taped.save(path)?;
        eprintln!("Saved {seconds} s to {}", path.display());
        return Ok(());
    }
    let system = system.as_mut();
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
    if args.next_start {
        return record_next_start(&symbol_folders, options, args);
    }
    let mut system = windows::WindowsSystem::start(&symbol_folders, &options.filter, args.heap)?;
    if let Some(per_second) = args.rate {
        system.set_sample_rate(per_second)?;
    }
    // Only the picked process's call stacks are kept, which is much
    // lighter on a busy machine.
    match (options.filter.pid, &options.filter.name) {
        (Some(pid), _) => system.focus(&[pid], None),
        (None, Some(name)) => system.focus(&[], Some(&profile::program_file_name(name))),
        (None, None) => {}
    }
    if args.waits {
        system.start_waits(&windows::find_filter_pids(&options.filter)?)?;
    }
    show(Box::new(system), options, args)
}

/// `--next-start`: waits for the program to start, then records all of it.
#[cfg(windows)]
fn record_next_start(
    symbol_folders: &[String],
    options: &Options,
    args: &Args,
) -> Result<(), String> {
    let program = profile::program_file_name(args.name.as_deref().unwrap_or_default());
    let mut system = windows::WindowsSystem::start(symbol_folders, &Filter::default(), false)?;
    if let Some(per_second) = args.rate {
        system.set_sample_rate(per_second)?;
    }
    let running = windows::find_pids(&program);
    system.focus(&[], Some(&program));
    // Everything is turned on before the program starts, so nothing from
    // its first moments is missed.
    system.trace_heap_from_start(&program)?;
    system.start_heap(&[])?;
    // Waits cost the whole machine while waiting, so only when asked for.
    if args.waits {
        system.start_waits_for(&program)?;
    }
    eprintln!("Waiting for {program} to start...");
    let waited = std::time::Instant::now();
    let pid = loop {
        if args
            .start_timeout
            .is_some_and(|limit| waited.elapsed().as_secs() >= limit)
        {
            return Err(format!("{program} did not start within the time given."));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        let started = windows::find_pids(&program)
            .into_iter()
            .find(|pid| !running.contains(pid));
        if let Some(pid) = started {
            break pid;
        }
        // CPU samples from before the start are not part of the report.
        system.take_tick();
    };
    eprintln!("{program} started ({pid}).");
    // By name, not by this process id: a program that starts itself
    // again (a launcher, a restart) goes on in a new process.
    let options = Options {
        filter: Filter {
            pid: None,
            name: Some(program.clone()),
        },
        period: options.period,
        source_map: options.source_map.clone(),
    };
    show(Box::new(system), &options, args)
}

#[cfg(target_os = "linux")]
fn run_on_this_machine(options: &Options, args: &Args) -> Result<(), String> {
    if args.heap || args.next_start {
        return Err("--heap and --next-start are not available on Linux yet.".to_string());
    }
    let symbol_folders: Vec<String> = folder_args("--symbols", &args.symbol_paths)?
        .iter()
        .map(|folder| folder.display().to_string())
        .collect();
    let system = linux::LinuxSystem::start(&symbol_folders)?;
    show(Box::new(system), options, args)
}

#[cfg(target_os = "macos")]
fn run_on_this_machine(options: &Options, args: &Args) -> Result<(), String> {
    if args.heap || args.next_start {
        return Err("--heap and --next-start are not available on macOS yet.".to_string());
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
    let system = macos::MacSystem::start(&symbol_folders, &options.filter)?;
    show(Box::new(system), options, args)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn run_on_this_machine(_options: &Options, _args: &Args) -> Result<(), String> {
    Err("pdbtop does not support this system yet. Try --demo to see the screen.".to_string())
}
