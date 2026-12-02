//! Reading a few lines of source around a hot line.

use std::fs;

use crate::text::printable;

/// Files bigger than this are not shown. Source files never get close;
/// this only guards against a PDB pointing at something odd.
const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

/// Rewrites build machine paths to local paths, for example
/// `D:\agent\_work\1\s` -> `C:\src\product`.
#[derive(Clone, Debug, Default)]
pub struct SourceMap {
    pairs: Vec<(String, String)>,
}

impl SourceMap {
    /// Parses `--source-map FROM=TO` values.
    pub fn parse(values: &[String]) -> Result<Self, String> {
        let mut pairs = Vec::new();
        for value in values {
            let (from, to) = value
                .split_once('=')
                .ok_or_else(|| format!("--source-map expects FROM=TO, got '{value}'"))?;
            if from.is_empty() {
                return Err(format!("--source-map has an empty FROM in '{value}'"));
            }
            pairs.push((from.to_string(), to.to_string()));
        }
        Ok(SourceMap { pairs })
    }

    pub fn apply(&self, path: &str) -> String {
        for (from, to) in &self.pairs {
            if starts_with_ignore_case(path, from) {
                return format!("{to}{}", &path[from.len()..]);
            }
        }
        path.to_string()
    }
}

/// Windows paths are case insensitive, so the prefix match is too.
fn starts_with_ignore_case(path: &str, prefix: &str) -> bool {
    path.len() >= prefix.len()
        && path.is_char_boundary(prefix.len())
        && path[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// A numbered source line.
pub struct SourceLine {
    pub number: u32,
    pub text: String,
}

/// Returns up to `context` lines before and after `line` (1-based).
pub fn read_around(path: &str, line: u32, context: u32) -> Result<Vec<SourceLine>, String> {
    let metadata = fs::metadata(path).map_err(|e| format!("cannot open {path}: {e}"))?;
    if !metadata.is_file() || metadata.len() > MAX_SOURCE_BYTES {
        return Err(format!("{path} is not a source file pdbtop can show"));
    }
    let bytes = fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let text = String::from_utf8_lossy(&bytes);

    let first = line.saturating_sub(context).max(1);
    let last = line.saturating_add(context);
    Ok(text
        .lines()
        .enumerate()
        .map(|(index, text)| (index as u32 + 1, text))
        .filter(|(number, _)| *number >= first && *number <= last)
        .map(|(number, text)| SourceLine {
            number,
            text: printable(&text.replace('\t', "    ")),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_map_replaces_prefix_ignoring_case() {
        let map = SourceMap::parse(&[r"D:\build=C:\src".to_string()]).unwrap();
        assert_eq!(map.apply(r"d:\BUILD\app\main.cpp"), r"C:\src\app\main.cpp");
        assert_eq!(map.apply(r"E:\other\main.cpp"), r"E:\other\main.cpp");
    }

    #[test]
    fn source_map_rejects_bad_values() {
        assert!(SourceMap::parse(&["nothing".to_string()]).is_err());
        assert!(SourceMap::parse(&["=C:\\src".to_string()]).is_err());
    }

    #[test]
    fn reads_lines_around_the_hot_line() {
        let dir = std::env::temp_dir().join(format!("pdbtop-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.cpp");
        fs::write(&file, "one\ntwo\nthree\nfour\nfive\n").unwrap();

        let lines = read_around(file.to_str().unwrap(), 1, 1).unwrap();
        let numbers: Vec<u32> = lines.iter().map(|l| l.number).collect();
        assert_eq!(numbers, vec![1, 2]);

        let lines = read_around(file.to_str().unwrap(), 4, 1).unwrap();
        assert_eq!(lines[0].text, "three");
        assert_eq!(lines.len(), 3);

        fs::remove_dir_all(&dir).unwrap();
    }
}
