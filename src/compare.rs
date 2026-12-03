//! Puts two recordings side by side, for example of the version before a
//! change and the one after, to see which functions take more memory or
//! CPU than before.

use std::collections::HashMap;
use std::path::Path;

use crate::capture::Replay;
use crate::memory::heap_rows_with_freed;
use crate::profile::{Filter, Period, Resolver, Window, build_report};
use crate::ui::{System, byte_change, byte_size, cut, source_text};

/// What one recording shows for the program, by function name. Functions
/// are matched by name only, as addresses and process ids change from one
/// build or run to the next.
pub struct Summary {
    pub seconds: usize,
    pub process: String,
    /// The program's share of the machine's CPU time.
    pub cpu_percent: f64,
    /// Function -> share of the program's CPU time.
    cpu: HashMap<String, Place<f64>>,
    /// Function -> the most it held at one time. Without the heap kept
    /// second by second (older files), what it held at the end.
    memory: HashMap<String, Place<u64>>,
    /// The most all functions held together at one time.
    pub peak_held: Option<u64>,
}

struct Place<T> {
    value: T,
    file: Option<String>,
    line: u32,
}

/// One function in both recordings.
pub struct Change<T> {
    pub function: String,
    pub file: Option<String>,
    pub line: u32,
    pub old: T,
    pub new: T,
}

/// Plays a recording through and keeps what the comparison needs. Uses
/// the recording's own process unless `filter` names one.
pub fn summarize(replay: &mut Replay, filter: &Filter) -> Result<Summary, String> {
    if replay.has_heap() {
        replay.start_heap(&[])?;
    }
    let filter = Filter {
        pid: filter.pid.or(replay.pid()),
        name: filter.name.clone(),
    };
    let by_second = replay.heap_over_time();
    let mut window = Window::new(Period::All);
    let mut memory: HashMap<String, Place<u64>> = HashMap::new();
    let mut peak_held = None;
    for second in 0..replay.replay_seconds() {
        window.push(replay.take_tick());
        let last = second + 1 == replay.replay_seconds();
        if !(by_second || last) {
            continue;
        }
        let Some(snapshot) = replay.heap_snapshot() else {
            continue;
        };
        let rows = heap_rows_with_freed(&snapshot, &filter, replay);
        let held: u64 = rows.iter().map(|row| row.live_bytes).sum();
        peak_held = Some(peak_held.unwrap_or(0).max(held));
        // A function can have several rows (heap and VirtualAlloc), so
        // add them up for this second before keeping the highest.
        let mut now: HashMap<String, Place<u64>> = HashMap::new();
        for row in rows {
            now.entry(row.function)
                .or_insert(Place {
                    value: 0,
                    file: row.file,
                    line: row.line,
                })
                .value += row.live_bytes;
        }
        for (function, held) in now {
            let place = memory.entry(function).or_insert(Place {
                value: 0,
                file: held.file,
                line: held.line,
            });
            place.value = place.value.max(held.value);
        }
    }

    let report = build_report(&window, &filter, replay);
    let program_samples: u64 = report.rows.iter().map(|row| row.samples).sum();
    let mut cpu: HashMap<String, Place<f64>> = HashMap::new();
    for row in &report.rows {
        cpu.entry(row.function.clone())
            .or_insert(Place {
                value: 0.0,
                file: row.file.clone(),
                line: row.line,
            })
            .value += percent(row.samples, program_samples);
    }
    let process = match filter.pid {
        Some(pid) => replay.process_name(pid),
        None => filter
            .name
            .clone()
            .unwrap_or_else(|| "all processes".to_string()),
    };
    Ok(Summary {
        seconds: report.seconds,
        process,
        cpu_percent: report.rows.iter().map(|row| row.total_percent).sum(),
        cpu,
        memory,
        peak_held,
    })
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

/// Every function in either recording, the one that grew the most first.
/// A function missing from one counts as 0 there.
fn changes<T: Copy + Default>(
    old: &HashMap<String, Place<T>>,
    new: &HashMap<String, Place<T>>,
    growth: impl Fn(T, T) -> f64,
) -> Vec<Change<T>> {
    let mut changes: Vec<Change<T>> = old
        .keys()
        .chain(new.keys().filter(|function| !old.contains_key(*function)))
        .map(|function| {
            // The source line from the new version, where the work is.
            let place = new.get(function).or(old.get(function));
            Change {
                function: function.clone(),
                file: place.and_then(|p| p.file.clone()),
                line: place.map_or(0, |p| p.line),
                old: old.get(function).map_or_else(T::default, |p| p.value),
                new: new.get(function).map_or_else(T::default, |p| p.value),
            }
        })
        .collect();
    changes.sort_by(|a, b| {
        growth(b.old, b.new)
            .total_cmp(&growth(a.old, a.new))
            .then_with(|| growth(T::default(), b.new).total_cmp(&growth(T::default(), a.new)))
            .then_with(|| a.function.cmp(&b.function))
    });
    changes
}

pub fn memory_changes(old: &Summary, new: &Summary) -> Vec<Change<u64>> {
    changes(&old.memory, &new.memory, |old, new| new as f64 - old as f64)
}

pub fn cpu_changes(old: &Summary, new: &Summary) -> Vec<Change<f64>> {
    changes(&old.cpu, &new.cpu, |old, new| new - old)
}

/// Opens both files and prints the comparison.
pub fn print_comparison(
    old_path: &Path,
    new_path: &Path,
    filter: &Filter,
    top: usize,
) -> Result<(), String> {
    let mut summaries = Vec::new();
    for path in [old_path, new_path] {
        let mut replay = Replay::open(path)?;
        summaries.push(summarize(&mut replay, filter)?);
    }
    let (old, new) = (&summaries[0], &summaries[1]);
    println!(
        "Old: {} ({}, {} s)",
        old_path.display(),
        old.process,
        old.seconds
    );
    println!(
        "New: {} ({}, {} s)",
        new_path.display(),
        new.process,
        new.seconds
    );

    println!();
    match (old.peak_held, new.peak_held) {
        (Some(old_peak), Some(new_peak)) => {
            println!(
                "Memory: at most {} held at once before, {} now ({}). By function, the most \
                 each held at one time:",
                byte_size(old_peak),
                byte_size(new_peak),
                byte_change(signed(new_peak).saturating_sub(signed(old_peak)))
            );
            println!();
            println!(
                "{:>10} {:>10} {:>10}  {:<40} SOURCE",
                "BEFORE", "NOW", "CHANGE", "FUNCTION"
            );
            for change in memory_changes(old, new).iter().take(top) {
                println!(
                    "{:>10} {:>10} {:>10}  {:<40} {}",
                    byte_size(change.old),
                    byte_size(change.new),
                    byte_change(signed(change.new).saturating_sub(signed(change.old))),
                    cut(&change.function, 40),
                    source_text(&change.file, change.line)
                );
            }
        }
        _ => println!(
            "Memory: not compared, as {} has no heap recording. Record both with the heap on.",
            if old.peak_held.is_none() {
                "the old file"
            } else {
                "the new file"
            }
        ),
    }

    println!();
    println!(
        "CPU: the program used {:.1}% of the machine before, {:.1}% now. By function, its \
         share of the program's CPU time:",
        old.cpu_percent, new.cpu_percent
    );
    println!();
    println!(
        "{:>7} {:>7} {:>8}  {:<40} SOURCE",
        "BEFORE", "NOW", "CHANGE", "FUNCTION"
    );
    for change in cpu_changes(old, new).iter().take(top) {
        println!(
            "{:>6.1}% {:>6.1}% {:>+7.1}%  {:<40} {}",
            change.old,
            change.new,
            change.new - change.old,
            cut(&change.function, 40),
            source_text(&change.file, change.line)
        );
    }
    if (old.seconds as f64 - new.seconds as f64).abs() > old.seconds.max(new.seconds) as f64 * 0.2 {
        println!();
        println!(
            "The recordings differ in length. Compare runs that do the same work for about the \
             same time."
        );
    }
    Ok(())
}

fn signed(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places<T>(values: &[(&str, T)]) -> HashMap<String, Place<T>>
    where
        T: Copy,
    {
        values
            .iter()
            .map(|(function, value)| {
                (
                    function.to_string(),
                    Place {
                        value: *value,
                        file: None,
                        line: 0,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn the_function_that_grew_most_comes_first() {
        let old = places(&[
            ("Cache::Insert", 1000u64),
            ("Parser::Parse", 500),
            ("Gone", 300),
        ]);
        let new = places(&[
            ("Cache::Insert", 1200u64),
            ("Parser::Parse", 400),
            ("Image::Decode", 900),
        ]);
        let changes = changes(&old, &new, |old, new| new as f64 - old as f64);
        let order: Vec<(&str, u64, u64)> = changes
            .iter()
            .map(|c| (c.function.as_str(), c.old, c.new))
            .collect();
        assert_eq!(
            order,
            [
                ("Image::Decode", 0, 900),
                ("Cache::Insert", 1000, 1200),
                ("Parser::Parse", 500, 400),
                ("Gone", 300, 0),
            ]
        );
    }

    #[test]
    fn two_demo_recordings_compare() {
        use crate::capture::Taped;
        use crate::demo::DemoSystem;

        let folder = std::env::temp_dir();
        let path = |name: &str| {
            folder.join(format!(
                "pdbtop-compare-{name}-{}.pdbtop",
                std::process::id()
            ))
        };
        let mut summaries = Vec::new();
        for (name, seconds) in [("old", 5), ("new", 20)] {
            let mut taped = Taped::new(Box::new(DemoSystem::new(true)), Some(4242));
            for _ in 0..seconds {
                taped.take_tick();
            }
            taped.save(&path(name)).unwrap();
            let mut replay = Replay::open(&path(name)).unwrap();
            std::fs::remove_file(path(name)).ok();
            summaries.push(summarize(&mut replay, &Filter::default()).unwrap());
        }
        let memory = memory_changes(&summaries[0], &summaries[1]);
        assert!(memory[0].new > memory[0].old);
        assert!(summaries[1].peak_held > summaries[0].peak_held);
        assert!(!cpu_changes(&summaries[0], &summaries[1]).is_empty());
    }
}
