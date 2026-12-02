//! The live terminal screen and the plain text report.

use std::io;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Row as TableRow, Table, TableState};
use ratatui::{DefaultTerminal, Frame};

use crate::profile::{
    CallPath, Filter, KERNEL_FUNCTION, Location, Report, Resolver, Row, Tick, Window, build_report,
    call_paths,
};
use crate::source::{self, SourceMap};

/// Memory use of one process, in bytes.
pub struct Memory {
    pub private_bytes: u64,
    pub working_set: u64,
}

/// What the screen needs from the operating system.
pub trait System: Resolver {
    fn take_tick(&mut self) -> Tick;
    fn memory(&mut self, pid: u32) -> Option<Memory>;
}

pub struct Options {
    pub filter: Filter,
    pub window_seconds: usize,
    pub source_map: SourceMap,
}

const REFRESH: Duration = Duration::from_secs(1);
const CALL_PATHS_SHOWN: usize = 5;
const SOURCE_CONTEXT: u32 = 6;

// ---------------------------------------------------------------------------
// Plain text report (for `--seconds N`, scripts and CI)
// ---------------------------------------------------------------------------

pub fn print_report(system: &mut dyn System, options: &Options, seconds: u64, top: usize) {
    let mut window = Window::new(seconds as usize);
    for _ in 0..seconds {
        std::thread::sleep(REFRESH);
        window.push(system.take_tick());
    }

    let report = build_report(&window, &options.filter, system);
    println!(
        "CPU busy {:.1}% over {}s ({} samples)",
        report.busy_percent, report.seconds, report.samples
    );
    println!();
    println!(
        "{:>7} {:>7}  {:<40} {:<32} {:<20} PROCESS",
        "TOTAL%", "PROC%", "FUNCTION", "SOURCE", "MODULE"
    );
    for row in report.rows.iter().take(top) {
        println!(
            "{:>7.2} {:>7.2}  {:<40} {:<32} {:<20} {} ({})",
            row.total_percent,
            row.process_percent,
            cut(&row.function, 40),
            cut(&short_source(row), 32),
            cut(&row.module, 20),
            row.process,
            row.pid
        );
    }

    let Some(hottest) = report.rows.first() else {
        println!("No samples matched.");
        return;
    };
    println!();
    println!("Hottest: {} in {}", hottest.function, hottest.process);
    for (index, path) in call_paths(&window, hottest, system, 3).iter().enumerate() {
        println!();
        println!("  call path {} ({} samples)", index + 1, path.samples);
        for frame in &path.frames {
            println!(
                "    {:<50} {}",
                cut(&frame.function, 50),
                frame_source(frame)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Live screen
// ---------------------------------------------------------------------------

struct Screen {
    window: Window,
    report: Report,
    table: TableState,
    selected: Option<(u32, String, String)>,
    detail: Option<Detail>,
    paused: bool,
}

struct Detail {
    row: Row,
    paths: Vec<CallPath>,
    source: Result<Vec<source::SourceLine>, String>,
    source_path: Option<String>,
}

pub fn run_live(system: &mut dyn System, options: &Options) -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = live_loop(&mut terminal, system, options);
    ratatui::restore();
    result
}

fn live_loop(
    terminal: &mut DefaultTerminal,
    system: &mut dyn System,
    options: &Options,
) -> io::Result<()> {
    let mut screen = Screen {
        window: Window::new(options.window_seconds),
        report: Report {
            rows: Vec::new(),
            busy_percent: 0.0,
            samples: 0,
            seconds: 0,
        },
        table: TableState::default(),
        selected: None,
        detail: None,
        paused: false,
    };
    let mut next_refresh = Instant::now() + REFRESH;

    loop {
        terminal.draw(|frame| draw(frame, &mut screen, system, options))?;

        let timeout = next_refresh.saturating_duration_since(Instant::now());
        if event::poll(timeout)?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            let ctrl_c =
                key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
            if ctrl_c || key.code == KeyCode::Char('q') {
                return Ok(());
            }
            handle_key(key.code, &mut screen, system, options);
        }

        if Instant::now() >= next_refresh {
            next_refresh = Instant::now() + REFRESH;
            // Always drain the session, even when paused, so nothing piles up.
            let tick = system.take_tick();
            if !screen.paused {
                screen.window.push(tick);
                refresh(&mut screen, system, options);
            }
        }
    }
}

fn refresh(screen: &mut Screen, system: &mut dyn System, options: &Options) {
    screen.report = build_report(&screen.window, &options.filter, system);

    let index = screen
        .selected
        .as_ref()
        .and_then(|key| {
            screen
                .report
                .rows
                .iter()
                .position(|row| row_key(row) == *key)
        })
        .unwrap_or(0);
    select(screen, index);

    // Keep the open detail view in step with the new numbers.
    if let Some(detail) = &screen.detail {
        let key = row_key(&detail.row);
        let row = screen
            .report
            .rows
            .iter()
            .find(|row| row_key(row) == key)
            .cloned()
            .unwrap_or_else(|| detail.row.clone());
        screen.detail = Some(build_detail(&screen.window, row, system, options));
    }
}

fn handle_key(code: KeyCode, screen: &mut Screen, system: &mut dyn System, options: &Options) {
    if screen.detail.is_some() {
        if matches!(code, KeyCode::Esc | KeyCode::Backspace | KeyCode::Left) {
            screen.detail = None;
        }
        if code == KeyCode::Char('p') {
            screen.paused = !screen.paused;
        }
        return;
    }

    let current = screen.table.selected().unwrap_or(0);
    match code {
        KeyCode::Down | KeyCode::Char('j') => select(screen, current + 1),
        KeyCode::Up | KeyCode::Char('k') => select(screen, current.saturating_sub(1)),
        KeyCode::PageDown => select(screen, current + 20),
        KeyCode::PageUp => select(screen, current.saturating_sub(20)),
        KeyCode::Home => select(screen, 0),
        KeyCode::Char('p') => screen.paused = !screen.paused,
        KeyCode::Enter | KeyCode::Right => {
            if let Some(row) = screen.report.rows.get(current).cloned() {
                screen.detail = Some(build_detail(&screen.window, row, system, options));
            }
        }
        _ => {}
    }
}

fn select(screen: &mut Screen, index: usize) {
    let rows = &screen.report.rows;
    if rows.is_empty() {
        screen.table.select(None);
        return;
    }
    let index = index.min(rows.len() - 1);
    screen.table.select(Some(index));
    screen.selected = Some(row_key(&rows[index]));
}

fn row_key(row: &Row) -> (u32, String, String) {
    (row.pid, row.module.clone(), row.function.clone())
}

fn build_detail(window: &Window, row: Row, system: &mut dyn System, options: &Options) -> Detail {
    let paths = call_paths(window, &row, system, CALL_PATHS_SHOWN);
    let source_path = row
        .file
        .as_deref()
        .map(|file| options.source_map.apply(file));
    let source = match &source_path {
        Some(path) => source::read_around(path, row.line, SOURCE_CONTEXT),
        None => Err("no line information (is the PDB next to the binary?)".to_string()),
    };
    Detail {
        row,
        paths,
        source,
        source_path,
    }
}

fn draw(frame: &mut Frame, screen: &mut Screen, system: &mut dyn System, options: &Options) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    draw_header(frame, header, screen, system, options);
    match &screen.detail {
        Some(detail) => draw_detail(frame, body, detail),
        None => draw_table(frame, body, screen),
    }

    let keys = if screen.detail.is_some() {
        " Esc back   p pause   q quit"
    } else {
        " ↑↓ select   Enter call stacks and source   p pause   q quit"
    };
    frame.render_widget(Paragraph::new(keys).dark_gray(), footer);
}

fn draw_header(
    frame: &mut Frame,
    area: Rect,
    screen: &Screen,
    system: &mut dyn System,
    options: &Options,
) {
    let report = &screen.report;
    let mut first = vec![
        "pdbtop".bold(),
        Span::raw(format!(
            "   CPU busy {:.1}%   last {}s   {} samples",
            report.busy_percent, report.seconds, report.samples
        )),
    ];
    if screen.paused {
        first.push("   PAUSED".yellow().bold());
    }

    // With a filter, show how much the chosen process uses in total.
    let mut second = Vec::new();
    if options.filter.pid.is_some() || options.filter.name.is_some() {
        let mut pids: Vec<u32> = report.rows.iter().map(|row| row.pid).collect();
        pids.sort_unstable();
        pids.dedup();
        for pid in pids.into_iter().take(3) {
            let cpu: f64 = report
                .rows
                .iter()
                .filter(|row| row.pid == pid)
                .map(|row| row.total_percent)
                .sum();
            let mut text = format!("{} ({pid})  CPU {cpu:.1}%", system.process_name(pid));
            if let Some(memory) = system.memory(pid) {
                text.push_str(&format!(
                    "  private {}  working set {}",
                    megabytes(memory.private_bytes),
                    megabytes(memory.working_set)
                ));
            }
            second.push(Span::raw(text + "    "));
        }
        if second.is_empty() {
            second.push(Span::raw("waiting for the process to use CPU...").dark_gray());
        }
    }

    let text = vec![Line::from(first), Line::from(second)];
    frame.render_widget(Paragraph::new(text), area);
}

fn draw_table(frame: &mut Frame, area: Rect, screen: &mut Screen) {
    let header = TableRow::new(["TOTAL%", "PROC%", "FUNCTION", "SOURCE", "MODULE", "PROCESS"])
        .style(Style::new().bold().reversed());

    let rows = screen.report.rows.iter().map(|row| {
        let style = if row.function == KERNEL_FUNCTION {
            Style::new().dark_gray()
        } else {
            Style::new()
        };
        TableRow::new(vec![
            format!("{:6.2}", row.total_percent),
            format!("{:6.2}", row.process_percent),
            row.function.clone(),
            short_source(row),
            row.module.clone(),
            format!("{} ({})", row.process, row.pid),
        ])
        .style(style)
    });

    let widths = [
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Fill(3),
        Constraint::Fill(2),
        Constraint::Fill(1),
        Constraint::Fill(1),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(table, area, &mut screen.table);
}

fn draw_detail(frame: &mut Frame, area: Rect, detail: &Detail) {
    let [stacks_area, source_area] =
        Layout::vertical([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(area);

    let row = &detail.row;
    let title = format!(
        " {} | {} | {} ({}) | {:.2}% of all CPU ",
        row.function, row.module, row.process, row.pid, row.total_percent
    );

    let mut lines = Vec::new();
    if detail.paths.is_empty() {
        lines.push(Line::from("No call stacks in the current window."));
    }
    for (index, path) in detail.paths.iter().enumerate() {
        lines.push(Line::from(
            format!(
                "#{}  {:.0}% of this function",
                index + 1,
                path.samples as f64 * 100.0 / row.samples.max(1) as f64
            )
            .bold(),
        ));
        for frame in &path.frames {
            lines.push(Line::from(vec![
                Span::raw(format!("    {}", frame.function)),
                Span::raw(format!("  {}", frame_source(frame))).dark_gray(),
            ]));
        }
    }
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(title)),
        stacks_area,
    );

    let source_title = match &detail.source_path {
        Some(path) => format!(" {}:{} ", path, row.line),
        None => " source ".to_string(),
    };
    let source_lines: Vec<Line> = match &detail.source {
        Ok(lines) => lines
            .iter()
            .map(|line| {
                let text = format!("{:>6}  {}", line.number, line.text);
                if line.number == row.line {
                    Line::from(text).reversed()
                } else {
                    Line::from(text)
                }
            })
            .collect(),
        Err(message) => vec![Line::from(message.clone()).dark_gray()],
    };
    frame.render_widget(
        Paragraph::new(source_lines).block(Block::bordered().title(source_title)),
        source_area,
    );
}

// ---------------------------------------------------------------------------
// Small formatting helpers
// ---------------------------------------------------------------------------

fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

fn short_source(row: &Row) -> String {
    match &row.file {
        Some(file) => format!("{}:{}", file_name(file), row.line),
        None => String::new(),
    }
}

fn frame_source(frame: &Location) -> String {
    match &frame.file {
        Some(file) => format!("{}:{}", file_name(file), frame.line),
        None => frame.module.clone(),
    }
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// Shortens text to `width` characters for the plain text table.
fn cut(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}~")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_handles_both_separators() {
        assert_eq!(file_name(r"C:\src\app\main.cpp"), "main.cpp");
        assert_eq!(file_name("src/main.cpp"), "main.cpp");
        assert_eq!(file_name("main.cpp"), "main.cpp");
    }

    #[test]
    fn cut_keeps_short_text_and_marks_long_text() {
        assert_eq!(cut("short", 10), "short");
        assert_eq!(cut("abcdefghijk", 5), "abcd~");
    }
}
