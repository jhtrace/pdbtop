//! `pdbtop mcp`: a Model Context Protocol server on stdin and stdout, so
//! Claude Code and other MCP clients can record a program and read where
//! it spends CPU, holds memory and waits, down to the source line.
//!
//! Each tool runs pdbtop itself with options built here and returns what
//! it printed. Tools take only process ids, program names, numbers, and
//! folders or `.pdbtop` files; nothing else is ever run.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// Longer recordings are possible on the command line; an agent waiting
/// on one call should not sit for more than a few minutes.
const MAX_SECONDS: u64 = 300;
const MAX_START_WAIT: u64 = 3600;
const MAX_TOP: u64 = 100;
/// Reports are cut here so one call cannot flood the client.
const MAX_OUTPUT: usize = 60_000;

const RECORDING_EXTENSION: &str = "pdbtop";

/// Folders given to `pdbtop mcp`, passed on to every recording.
#[derive(Default)]
struct Config {
    symbols: Vec<String>,
    sources: Vec<String>,
    source_maps: Vec<String>,
}

pub fn serve(args: Vec<String>) -> Result<(), String> {
    let config = parse_config(&args)?;
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| format!("reading the client: {e}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let Some(reply) = handle(&line, &config) else {
            continue;
        };
        writeln!(stdout, "{reply}").map_err(|e| format!("writing to the client: {e}"))?;
        stdout
            .flush()
            .map_err(|e| format!("writing to the client: {e}"))?;
    }
    Ok(())
}

fn parse_config(args: &[String]) -> Result<Config, String> {
    let mut config = Config::default();
    let mut args = args.iter();
    while let Some(option) = args.next() {
        let mut value = || {
            args.next()
                .cloned()
                .ok_or_else(|| format!("{option} needs a value"))
        };
        match option.as_str() {
            "--symbols" => config.symbols.push(existing_folder("--symbols", value()?)?),
            "--source" => config.sources.push(existing_folder("--source", value()?)?),
            "--source-map" => config.source_maps.push(value()?),
            _ => {
                return Err(format!(
                    "pdbtop mcp takes only --symbols DIR, --source DIR and --source-map FROM=TO, not {option}"
                ));
            }
        }
    }
    Ok(config)
}

/// Answers one JSON-RPC message; notifications get no answer.
fn handle(line: &str, config: &Config) -> Option<Value> {
    let message: Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(e) => return Some(error(Value::Null, -32700, &format!("not JSON: {e}"))),
    };
    let id = message.get("id").cloned()?;
    let method = message["method"].as_str().unwrap_or_default();
    let params = &message["params"];
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = PROTOCOL_VERSIONS
                .into_iter()
                .find(|known| *known == asked)
                .unwrap_or(PROTOCOL_VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "pdbtop", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let arguments = &params["arguments"];
            let (text, failed) = match call(name, arguments, config) {
                Ok(text) => (text, false),
                Err(text) => (text, true),
            };
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": failed,
            })
        }
        _ => return Some(error(id, -32601, &format!("unknown method {method}"))),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

const INSTRUCTIONS: &str = "pdbtop records a running program on this machine and reports the \
functions that use the most CPU, hold the most memory and wait the longest, with source file \
and line from the program's PDB files. Start with list_processes, then record. To find \
where memory jumps, record with heap on while the program does that work: the report shows \
what is still held at the end by call stack, and the steepest rise during the recording with \
the code that took the memory then, even if it was freed again. Save a recording of each \
version doing the same work, then compare_recordings shows which functions take more memory or \
CPU than before. On Windows, recording needs pdbtop to run as administrator.";

fn tools() -> Value {
    let folders = json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "Extra folders to search, besides the ones pdbtop mcp was started with.",
    });
    json!([
        {
            "name": "list_processes",
            "description": "Lists the running processes, id and name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "filter": { "type": "string", "description": "Only names that contain this text." }
                },
            },
        },
        {
            "name": "record",
            "description": "Records one process or program for some seconds and reports the \
    functions using the most CPU, with source lines. With heap: also the memory allocated during the \
    recording and still held at its end, and the steepest rise during the recording with the code \
    that took the memory then, by function and call stack (heap and VirtualAlloc). With waits: where threads waited on locks, sleeps or I/O and which code woke \
    them. With next_start: waits for the program to start and records it from its first moment, \
    which also gets heap recording on Windows 10 versions that cannot add it to a running program.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pid": { "type": "integer", "description": "The process id." },
                    "name": { "type": "string", "description": "The program, like app.exe. Needed for next_start." },
                    "seconds": { "type": "integer", "minimum": 1, "maximum": MAX_SECONDS, "default": 10 },
                    "heap": { "type": "boolean", "default": false },
                    "waits": { "type": "boolean", "default": false },
                    "next_start": { "type": "boolean", "default": false },
                    "start_timeout": {
                        "type": "integer", "minimum": 1, "maximum": MAX_START_WAIT, "default": 120,
                        "description": "With next_start: seconds to wait for the program to start."
                    },
                    "top": { "type": "integer", "minimum": 1, "maximum": MAX_TOP, "default": 20 },
                    "save": { "type": "string", "description": "Also save the recording to this .pdbtop file, for read_recording or the pdbtop window." },
                    "symbols": folders,
                    "sources": folders,
                },
            },
        },
        {
            "name": "read_recording",
            "description": "Reports what a saved .pdbtop recording holds: CPU, heap memory and waits, as record does.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "The .pdbtop file." },
                    "top": { "type": "integer", "minimum": 1, "maximum": MAX_TOP, "default": 20 },
                    "symbols": folders,
                    "sources": folders,
                },
                "required": ["path"],
            },
        },
        {
            "name": "compare_recordings",
            "description": "Compares two saved .pdbtop recordings, for example of the version \
    before a change and the one after: by function, the most memory held at one time and the \
    share of CPU time, in both, the ones that grew the most first. Record both doing the same \
    work, with heap on to compare memory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "old": { "type": "string", "description": "The .pdbtop file of the earlier version." },
                    "new": { "type": "string", "description": "The .pdbtop file of the later version." },
                    "top": { "type": "integer", "minimum": 1, "maximum": MAX_TOP, "default": 20 },
                },
                "required": ["old", "new"],
            },
        },
    ])
}

fn call(name: &str, arguments: &Value, config: &Config) -> Result<String, String> {
    match name {
        "list_processes" => list_processes(arguments),
        "record" => record(arguments, config),
        "read_recording" => read_recording(arguments, config),
        "compare_recordings" => compare_recordings(arguments),
        _ => Err(format!("unknown tool {name}")),
    }
}

fn list_processes(arguments: &Value) -> Result<String, String> {
    let filter = optional_text(arguments, "filter")?
        .unwrap_or_default()
        .to_lowercase();
    let mut processes = crate::running_processes()?;
    processes.retain(|(_, name)| name.to_lowercase().contains(&filter));
    processes.sort_by_key(|(_, name)| name.to_lowercase());
    let mut text = String::new();
    for (pid, name) in processes {
        text.push_str(&format!("{pid:>7}  {name}\n"));
    }
    if text.is_empty() {
        text = "No process matched.".to_string();
    }
    Ok(text)
}

fn record(arguments: &Value, config: &Config) -> Result<String, String> {
    let pid = optional_number(arguments, "pid", u64::from(u32::MAX))?;
    let name = optional_text(arguments, "name")?;
    let seconds = number(arguments, "seconds", 10, MAX_SECONDS)?;
    let top = number(arguments, "top", 20, MAX_TOP)?;
    let next_start = flag(arguments, "next_start")?;
    let start_timeout = number(arguments, "start_timeout", 120, MAX_START_WAIT)?;

    let mut options = vec![format!("--seconds={seconds}"), format!("--top={top}")];
    match (pid, &name) {
        (Some(_), Some(_)) => return Err("Give pid or name, not both.".to_string()),
        (None, None) => return Err("Give the pid or the name of what to record.".to_string()),
        (Some(pid), None) => options.push(format!("--pid={pid}")),
        (None, Some(name)) => options.push(format!("--name={}", program_name(name)?)),
    }
    if next_start {
        if name.is_none() {
            return Err("next_start needs the program's name.".to_string());
        }
        options.push("--next-start".to_string());
        options.push(format!("--start-timeout={start_timeout}"));
    }
    if flag(arguments, "heap")? {
        options.push("--heap".to_string());
    }
    if flag(arguments, "waits")? {
        options.push("--waits".to_string());
    }
    if let Some(path) = optional_text(arguments, "save")? {
        options.push(format!("--save={}", save_path(&path)?.display()));
    }
    folder_options(arguments, config, &mut options)?;

    let waited = if next_start { start_timeout } else { 0 };
    run_pdbtop(&options, Duration::from_secs(seconds + waited + 120))
}

fn read_recording(arguments: &Value, config: &Config) -> Result<String, String> {
    let path = optional_text(arguments, "path")?.ok_or("Give the path of the .pdbtop file.")?;
    let path = recording_path(&path)?;
    if !path.is_file() {
        return Err(format!("{} is not a file.", path.display()));
    }
    let top = number(arguments, "top", 20, MAX_TOP)?;
    let mut options = vec![
        format!("--open={}", path.display()),
        "--report".to_string(),
        format!("--top={top}"),
    ];
    folder_options(arguments, config, &mut options)?;
    run_pdbtop(&options, Duration::from_secs(120))
}

fn compare_recordings(arguments: &Value) -> Result<String, String> {
    let mut options = vec!["--compare".to_string()];
    for key in ["old", "new"] {
        let path = optional_text(arguments, key)?
            .ok_or_else(|| format!("Give {key}, the path of a .pdbtop file."))?;
        let path = recording_path(&path)?;
        if !path.is_file() {
            return Err(format!("{} is not a file.", path.display()));
        }
        // Never read as an option, whatever the file is called.
        let path = if path.is_absolute() {
            path
        } else {
            Path::new(".").join(path)
        };
        options.push(path.display().to_string());
    }
    let top = number(arguments, "top", 20, MAX_TOP)?;
    options.push(format!("--top={top}"));
    run_pdbtop(&options, Duration::from_secs(120))
}

/// Folders pdbtop mcp was started with, then the ones given in the call.
fn folder_options(
    arguments: &Value,
    config: &Config,
    options: &mut Vec<String>,
) -> Result<(), String> {
    let mut symbols = config.symbols.clone();
    let mut sources = config.sources.clone();
    for folder in texts(arguments, "symbols")? {
        symbols.push(existing_folder("symbols", folder)?);
    }
    for folder in texts(arguments, "sources")? {
        sources.push(existing_folder("sources", folder)?);
    }
    options.extend(symbols.iter().map(|folder| format!("--symbols={folder}")));
    options.extend(sources.iter().map(|folder| format!("--source={folder}")));
    options.extend(
        config
            .source_maps
            .iter()
            .map(|map| format!("--source-map={map}")),
    );
    Ok(())
}

/// Runs this same pdbtop with `options` and returns what it printed.
/// Every value goes in its own argument as `--option=value`, so none can
/// be read as another option.
fn run_pdbtop(options: &[String], limit: Duration) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find pdbtop itself: {e}"))?;
    let mut command = Command::new(exe);
    command
        .args(options)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window for each recording.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start pdbtop: {e}"))?;

    // Read both pipes on threads so a full pipe never blocks the child.
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut pipe) = pipe {
                let mut bytes = Vec::new();
                let _ = pipe.read_to_end(&mut bytes);
                text = String::from_utf8_lossy(&bytes).into_owned();
            }
            text
        })
    };
    let stdout = read(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = read(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break Some(status);
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let mut text = stdout.join().unwrap_or_default();
    let notes = stderr.join().unwrap_or_default();
    if !notes.trim().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(notes.trim_end());
    }
    if text.len() > MAX_OUTPUT {
        let mut end = MAX_OUTPUT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n(cut here; ask for fewer rows with top)");
    }
    match status {
        Some(status) if status.success() => Ok(text),
        Some(_) => Err(text),
        None => Err(format!("{text}\npdbtop took too long and was stopped.")),
    }
}

fn optional_text(arguments: &Value, key: &str) -> Result<Option<String>, String> {
    match &arguments[key] {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        _ => Err(format!("{key} must be text.")),
    }
}

fn texts(arguments: &Value, key: &str) -> Result<Vec<String>, String> {
    match &arguments[key] {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{key} must be a list of text."))
            })
            .collect(),
        _ => Err(format!("{key} must be a list of text.")),
    }
}

fn optional_number(arguments: &Value, key: &str, max: u64) -> Result<Option<u64>, String> {
    match &arguments[key] {
        Value::Null => Ok(None),
        value => match value.as_u64() {
            Some(number) if number <= max => Ok(Some(number)),
            _ => Err(format!("{key} must be a whole number up to {max}.")),
        },
    }
}

fn number(arguments: &Value, key: &str, default: u64, max: u64) -> Result<u64, String> {
    match optional_number(arguments, key, max)? {
        Some(0) => Err(format!("{key} must be at least 1.")),
        Some(number) => Ok(number),
        None => Ok(default),
    }
}

fn flag(arguments: &Value, key: &str) -> Result<bool, String> {
    match &arguments[key] {
        Value::Null => Ok(false),
        Value::Bool(on) => Ok(*on),
        _ => Err(format!("{key} must be true or false.")),
    }
}

/// A program's file name: letters, digits and a few signs, no folders.
fn program_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    let allowed = |c: char| c.is_alphanumeric() || " ._-+()".contains(c);
    if name.is_empty() || name.len() > 100 || name.starts_with('-') || !name.chars().all(allowed) {
        return Err(format!(
            "{name:?} is not a program name. Give the file name, like app.exe."
        ));
    }
    Ok(name.to_string())
}

fn existing_folder(what: &str, folder: String) -> Result<String, String> {
    crate::folders::existing_folder(what, &folder)?;
    Ok(folder)
}

/// Only `.pdbtop` files are read or written, so a call cannot overwrite
/// any other file.
fn recording_path(path: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(path);
    let is_recording = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(RECORDING_EXTENSION));
    if !is_recording {
        return Err(format!(
            "{} must be a .{RECORDING_EXTENSION} file.",
            path.display()
        ));
    }
    Ok(path)
}

fn save_path(path: &str) -> Result<PathBuf, String> {
    let path = recording_path(path)?;
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty());
    if folder.is_some_and(|folder| !Path::new(folder).is_dir()) {
        return Err(format!("The folder of {} does not exist.", path.display()));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(line: &str) -> Value {
        handle(line, &Config::default()).expect("an answer")
    }

    #[test]
    fn answers_initialize_and_lists_tools() {
        let reply = ask(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        );
        assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
        let reply = ask(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
        let names: Vec<&str> = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "list_processes",
                "record",
                "read_recording",
                "compare_recordings"
            ]
        );
    }

    #[test]
    fn notifications_get_no_answer() {
        let line = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert!(handle(line, &Config::default()).is_none());
    }

    #[test]
    fn unknown_methods_are_errors() {
        let reply = ask(r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#);
        assert_eq!(reply["error"]["code"], -32601);
    }

    #[test]
    fn bad_arguments_fail_before_anything_runs() {
        let config = Config::default();
        let call = |arguments: Value| record(&arguments, &config).unwrap_err();
        assert!(call(json!({})).contains("pid or the name"));
        assert!(call(json!({"name": "--save=x"})).contains("not a program name"));
        assert!(call(json!({"name": "a\\b.exe"})).contains("not a program name"));
        assert!(call(json!({"pid": 1, "seconds": 100000})).contains("seconds"));
        assert!(call(json!({"pid": 1, "seconds": 0})).contains("at least 1"));
        assert!(call(json!({"pid": 1, "next_start": true})).contains("name"));
        assert!(call(json!({"pid": 1, "save": "notes.txt"})).contains(".pdbtop"));
        assert!(call(json!({"pid": 1, "symbols": ["/no/such/folder"]})).contains("symbols"));
    }

    #[test]
    fn only_recordings_are_read() {
        let config = Config::default();
        let error = read_recording(&json!({"path": "/etc/passwd"}), &config).unwrap_err();
        assert!(error.contains(".pdbtop"));
        let error =
            compare_recordings(&json!({"old": "a.pdbtop", "new": "/etc/passwd"})).unwrap_err();
        assert!(error.contains("not a file") || error.contains(".pdbtop"));
        let error = compare_recordings(&json!({"old": "a.pdbtop"})).unwrap_err();
        assert!(error.contains("not a file") || error.contains("new"));
    }

    #[test]
    fn program_names_keep_their_signs() {
        assert_eq!(
            program_name(" My App (x64).exe ").unwrap(),
            "My App (x64).exe"
        );
    }
}
