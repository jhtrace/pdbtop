//! Reading a few lines of source around a hot line.

use std::fs;
use std::path::{Path, PathBuf};

use crate::text::printable;

/// Files bigger than this are not shown. Source files never get close;
/// this only guards against a PDB pointing at something odd.
const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

/// Finds the local copy of a source file whose path in the PDB is from
/// the build machine.
///
/// `--source-map FROM=TO` rewrites a known prefix, for example
/// `D:\agent\_work\1\s` -> `C:\src\product`. `--source DIR` needs no
/// prefix: the end of the build path is looked up under each folder,
/// longest match first, so `D:\a\1\s\lib\parser.cpp` finds
/// `C:\copy\lib\parser.cpp`, or `C:\copy\parser.cpp` as a last resort.
#[derive(Clone, Debug, Default)]
pub struct SourceMap {
    pairs: Vec<(String, String)>,
    folders: Vec<PathBuf>,
}

impl SourceMap {
    pub fn new(maps: &[String], folders: Vec<PathBuf>) -> Result<Self, String> {
        let mut map = SourceMap::parse(maps)?;
        map.folders = folders;
        Ok(map)
    }

    /// Parses `--source-map FROM=TO` values.
    fn parse(values: &[String]) -> Result<Self, String> {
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
        Ok(SourceMap {
            pairs,
            folders: Vec::new(),
        })
    }

    /// Returns the path to read for `path` from the PDB. When nothing local
    /// matches, the mapped path is returned so the error names it.
    pub fn find(&self, path: &str) -> String {
        let mapped = self.apply(path);
        if self.folders.is_empty() || Path::new(&mapped).is_file() {
            return mapped;
        }
        let parts = trusted_tail(path);
        for start in 0..parts.len() {
            for folder in &self.folders {
                let mut candidate = folder.clone();
                candidate.extend(&parts[start..]);
                if candidate.is_file() {
                    return candidate.display().to_string();
                }
            }
        }
        mapped
    }

    fn apply(&self, path: &str) -> String {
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

/// The path components after the last one that could leave a folder
/// (`..`, `.`, or a drive like `D:`), so a joined candidate always stays
/// inside the folder it was joined to.
fn trusted_tail(path: &str) -> Vec<&str> {
    let parts: Vec<&str> = path.split(['\\', '/']).filter(|p| !p.is_empty()).collect();
    let unsafe_part = |part: &&str| *part == "." || *part == ".." || part.contains(':');
    match parts.iter().rposition(unsafe_part) {
        Some(last) => parts[last + 1..].to_vec(),
        None => parts,
    }
}

/// A numbered source line.
#[derive(Clone)]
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
    let text = decode(&bytes);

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

/// Source files are UTF-8, UTF-16 with a BOM (both found by the BOM), or
/// in an older Korean code page (CP949), which Visual Studio still uses
/// for files saved on a Korean Windows.
fn decode(bytes: &[u8]) -> String {
    let (text, _, had_errors) = encoding_rs::UTF_8.decode(bytes);
    if !had_errors {
        return text.into_owned();
    }
    let (text, _, had_errors) = encoding_rs::EUC_KR.decode(bytes);
    if !had_errors {
        return text.into_owned();
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn decodes_utf8_utf16_and_korean_code_page() {
        assert_eq!(super::decode("// 한글 주석".as_bytes()), "// 한글 주석");
        let cp949 = encoding_rs::EUC_KR.encode("// 한글 주석").0;
        assert_eq!(super::decode(&cp949), "// 한글 주석");
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "// 한글".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(super::decode(&utf16), "// 한글");
    }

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
    fn finds_sources_by_the_end_of_the_build_path() {
        let root = std::env::temp_dir().join(format!("pdbtop-src-{}", std::process::id()));
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("lib").join("parser.cpp"), "").unwrap();
        fs::write(root.join("parser.cpp"), "").unwrap();
        fs::write(root.join("main.cpp"), "").unwrap();
        let map = SourceMap::new(&[], vec![root.clone()]).unwrap();
        let found = |path: &str| PathBuf::from(map.find(path));

        assert_eq!(
            found(r"D:\a\1\s\lib\parser.cpp"),
            root.join("lib").join("parser.cpp")
        );
        assert_eq!(found(r"D:\a\1\s\other\parser.cpp"), root.join("parser.cpp"));
        assert_eq!(found("/home/ci/app/main.cpp"), root.join("main.cpp"));
        assert_eq!(map.find(r"D:\a\missing.cpp"), r"D:\a\missing.cpp");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lookups_stay_inside_the_folder() {
        assert_eq!(trusted_tail(r"D:\a\..\..\secret.txt"), vec!["secret.txt"]);
        assert_eq!(trusted_tail(r"src\C:x\a.cpp"), vec!["a.cpp"]);
        assert_eq!(trusted_tail("/a/./b.cpp"), vec!["b.cpp"]);
        assert_eq!(trusted_tail(r"D:\src\a.cpp"), vec!["src", "a.cpp"]);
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
