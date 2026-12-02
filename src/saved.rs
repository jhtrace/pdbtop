//! The folder lists the window remembers between runs, in a small text
//! file in the user's profile:
//!
//! ```text
//! symbols C:\build\out
//! source D:\src\game
//! ```
//!
//! The file may be read by an elevated process, so it is treated as
//! untrusted: it is size limited, unknown lines are skipped, and only
//! absolute paths are kept. The paths are only ever listed and read.

use std::fs;
use std::path::{Path, PathBuf};

const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_FOLDERS: usize = 100;
const MAX_PATH_CHARS: usize = 1024;

#[derive(Default, Debug, PartialEq)]
pub struct Folders {
    pub symbols: Vec<PathBuf>,
    pub sources: Vec<PathBuf>,
}

/// The saved folders, or empty lists when there is no file or it cannot
/// be read.
pub fn load() -> Folders {
    let Some(file) = file() else {
        return Folders::default();
    };
    match fs::metadata(&file) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_FILE_BYTES => {}
        _ => return Folders::default(),
    }
    fs::read_to_string(&file)
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// Writes the folder lists. Failing to save only costs the user typing
/// the folders again, so the error is returned for display, not fatal.
pub fn save(folders: &Folders) -> Result<(), String> {
    let file = file().ok_or("no folder for settings in this profile")?;
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&file, format(folders)).map_err(|e| e.to_string())
}

fn parse(text: &str) -> Folders {
    let mut folders = Folders::default();
    for line in text.lines() {
        let Some((kind, path)) = line.split_once(' ') else {
            continue;
        };
        let list = match kind {
            "symbols" => &mut folders.symbols,
            "source" => &mut folders.sources,
            _ => continue,
        };
        let path = path.trim();
        if path.is_empty() || path.chars().count() > MAX_PATH_CHARS || path.contains('\0') {
            continue;
        }
        let path = PathBuf::from(path);
        if path.is_absolute() && list.len() < MAX_FOLDERS && !list.contains(&path) {
            list.push(path);
        }
    }
    folders
}

fn format(folders: &Folders) -> String {
    let mut text = String::new();
    let lines = [("symbols", &folders.symbols), ("source", &folders.sources)];
    for (kind, list) in lines {
        for path in list.iter().take(MAX_FOLDERS) {
            // A relative path (from the command line) would mean
            // something else when started from another folder.
            let Ok(path) = std::path::absolute(path) else {
                continue;
            };
            // A path with a line break would split into two entries.
            let path = path.display().to_string();
            if !path.contains(['\n', '\r']) {
                text.push_str(&format!("{kind} {path}\n"));
            }
        }
    }
    text
}

/// Where the file lives: %APPDATA%\pdbtop on Windows, the XDG config
/// folder on Linux, Application Support on macOS.
fn file() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        env_folder("APPDATA")?
    } else if cfg!(target_os = "macos") {
        env_folder("HOME")?.join("Library/Application Support")
    } else {
        env_folder("XDG_CONFIG_HOME").or_else(|| Some(env_folder("HOME")?.join(".config")))?
    };
    Some(base.join("pdbtop").join("folders.txt"))
}

fn env_folder(name: &str) -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os(name)?);
    path.is_absolute().then_some(path)
}

/// Puts the folders given on the command line first, then the saved ones
/// that are not already there.
pub fn merge(first: Vec<PathBuf>, saved: &[PathBuf]) -> Vec<PathBuf> {
    let mut list = first;
    for path in saved {
        if !list.iter().any(|p| same(p, path)) {
            list.push(path.clone());
        }
    }
    list
}

fn same(a: &Path, b: &Path) -> bool {
    a == b
        || fs::canonicalize(a)
            .ok()
            .is_some_and(|a| fs::canonicalize(b).ok() == Some(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_back_what_it_writes() {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let folders = Folders {
            symbols: vec![PathBuf::from(format!("{root}build out"))],
            sources: vec![PathBuf::from(format!("{root}src"))],
        };
        assert_eq!(parse(&format(&folders)), folders);
    }

    #[test]
    fn skips_lines_it_does_not_trust() {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let text = format!(
            "symbols relative\nsource {root}a\nsource {root}a\nrun {root}x\nnonsense\nsymbols {}\n",
            "x".repeat(MAX_PATH_CHARS + 1)
        );
        let folders = parse(&text);
        assert!(folders.symbols.is_empty());
        assert_eq!(folders.sources, vec![PathBuf::from(format!("{root}a"))]);

        let many: String = (0..MAX_FOLDERS + 10)
            .map(|i| format!("source {root}f{i}\n"))
            .collect();
        assert_eq!(parse(&many).sources.len(), MAX_FOLDERS);
    }
}
