//! Folders given on the command line.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

/// How deep and how wide the PDB search goes, so pointing `--symbols` at
/// a drive root does not stall startup.
const MAX_DEPTH: usize = 6;
const MAX_FOLDERS_VISITED: usize = 5000;
const MAX_PDB_FOLDERS: usize = 64;

/// Checks that `value` is a folder that exists.
pub fn existing_folder(option: &str, value: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(value);
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_dir() => Ok(path),
        Ok(_) => Err(format!("{option} {value}: not a folder")),
        Err(e) => Err(format!("{option} {value}: {e}")),
    }
}

/// Returns `root` and every folder under it that holds a `.pdb` file, so a
/// copied build output tree can be given as one folder. Links are not
/// followed.
pub fn pdb_folders(root: &Path) -> Vec<PathBuf> {
    let mut found = vec![root.to_path_buf()];
    let mut queue = VecDeque::from([(root.to_path_buf(), 0)]);
    let mut visited = 0;

    while let Some((folder, depth)) = queue.pop_front() {
        visited += 1;
        if visited > MAX_FOLDERS_VISITED || found.len() >= MAX_PDB_FOLDERS {
            break;
        }
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        let mut has_pdb = false;
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && depth < MAX_DEPTH {
                queue.push_back((entry.path(), depth + 1));
            } else if kind.is_file() && is_pdb(&entry.path()) {
                has_pdb = true;
            }
        }
        if has_pdb && folder != root {
            found.push(folder);
        }
    }
    found
}

/// Counts the files under `root` that `wanted` accepts, with the same
/// limits as the PDB search. Returns None when `root` is not a folder.
pub fn count_files(root: &Path, wanted: fn(&Path) -> bool) -> Option<usize> {
    if !root.is_dir() {
        return None;
    }
    let mut count = 0;
    let mut queue = VecDeque::from([(root.to_path_buf(), 0)]);
    let mut visited = 0;
    while let Some((folder, depth)) = queue.pop_front() {
        visited += 1;
        if visited > MAX_FOLDERS_VISITED {
            break;
        }
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && depth < MAX_DEPTH {
                queue.push_back((entry.path(), depth + 1));
            } else if kind.is_file() && wanted(&entry.path()) {
                count += 1;
            }
        }
    }
    Some(count)
}

/// Files that can hold debug symbols: PDBs on Windows, any file elsewhere
/// (debug files there often have no extension).
pub fn is_symbol_file(path: &Path) -> bool {
    !cfg!(windows) || is_pdb(path)
}

pub fn is_source_file(path: &Path) -> bool {
    const SOURCE: &[&str] = &[
        "c", "cc", "cpp", "cxx", "c++", "h", "hh", "hpp", "hxx", "inl", "ipp", "m", "mm", "rs",
        "cs", "asm", "s",
    ];
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| SOURCE.iter().any(|s| extension.eq_ignore_ascii_case(s)))
}

fn is_pdb(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdb"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_folders_with_pdbs() {
        let root = std::env::temp_dir().join(format!("pdbtop-pdbs-{}", std::process::id()));
        let with_pdb = root.join("out").join("bin");
        let without = root.join("src");
        fs::create_dir_all(&with_pdb).unwrap();
        fs::create_dir_all(&without).unwrap();
        fs::write(with_pdb.join("app.PDB"), "").unwrap();
        fs::write(without.join("main.cpp"), "").unwrap();

        assert_eq!(pdb_folders(&root), vec![root.clone(), with_pdb]);
        assert_eq!(count_files(&root, is_source_file), Some(1));
        assert_eq!(count_files(&root.join("missing"), is_source_file), None);
        assert!(existing_folder("--symbols", root.to_str().unwrap()).is_ok());
        assert!(existing_folder("--symbols", without.join("main.cpp").to_str().unwrap()).is_err());
        assert!(existing_folder("--symbols", root.join("missing").to_str().unwrap()).is_err());

        fs::remove_dir_all(&root).unwrap();
    }
}
