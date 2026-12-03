//! A 3D picture of the threads of one process. Each thread is a ball,
//! bigger when it uses more CPU and coloured by what it mostly did:
//! running, waiting, or waiting on a lock. A line joins two threads when
//! one woke the other, and dots run along it from the waker to the woken
//! thread, more and faster for more wakes. The picture turns slowly; drag
//! to turn it, right-drag to move it, scroll to zoom, click a ball to see
//! that thread in detail.
//!
//! Everything is drawn with the plain 2D painter, so it runs fine on a
//! machine without a graphics card.

use std::collections::HashMap;

use eframe::egui::{
    self, Align2, Color32, FontId, Painter, PointerButton, Pos2, Rect, Sense, Stroke, Ui, Vec2,
    vec2,
};

use super::theme::*;
use super::worker::{ThreadRow, ThreadState, WakeLink};
use crate::waits::duration_text;

type Vec3 = [f32; 3];

fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: Vec3, s: f32) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn length(a: Vec3) -> f32 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}

/// Turns per second while nobody drags.
const SPIN: f32 = 0.12;
/// Distance two linked threads settle at.
const LINK_LENGTH: f32 = 1.2;
/// Milliseconds between frames while the window has focus.
const FRAME: u64 = 80;
/// Most threads drawn; a process with more shows its busiest ones.
const MAX_NODES: usize = 300;
/// Threads that get a label without hovering.
const LABELLED: usize = 6;
/// Exited threads shown in their corner; the rest are only counted.
const MAX_EXITED: usize = 60;

const RUNNING: Color32 = Color32::from_rgb(0x4e, 0xc9, 0xb0);
const LOCKED: Color32 = Color32::from_rgb(0xf1, 0x4c, 0x4c);
const OTHER_PROCESS: Color32 = WAIT;

struct Node {
    position: Vec3,
    velocity: Vec3,
}

/// One ball in the picture, for this frame.
struct Ball {
    tid: u32,
    label: String,
    doing: String,
    /// 0 for a thread of another process.
    cpu_percent: f64,
    color: Color32,
    locked: bool,
    row: Option<usize>,
}

pub struct ThreadMap {
    nodes: HashMap<u32, Node>,
    yaw: f32,
    pitch: f32,
    zoom: f32,
    pan: Vec2,
    /// The pointer was on a ball last frame; the turning stops so it
    /// can be clicked.
    holding: bool,
}

impl Default for ThreadMap {
    fn default() -> Self {
        ThreadMap {
            nodes: HashMap::new(),
            yaw: 0.0,
            pitch: 0.0,
            zoom: 1.0,
            pan: Vec2::ZERO,
            holding: false,
        }
    }
}

fn state_color(state: ThreadState) -> Color32 {
    match state {
        ThreadState::Running => RUNNING,
        ThreadState::Waiting | ThreadState::Unknown => THREAD,
        ThreadState::Lock => LOCKED,
        ThreadState::Exited => TEXT_FAINT,
    }
}

impl ThreadMap {
    /// Draws the map in the rest of `ui`. Returns the thread clicked.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        rows: &[ThreadRow],
        links: &[WakeLink],
        selected: Option<u32>,
    ) -> Option<u32> {
        let size = ui.available_size().max(vec2(200.0, 200.0));
        let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 4.0, SIDE);

        // Exited threads leave the picture and wait in a corner, so the
        // live ones are easy to see.
        let (balls, exited) = balls(rows, links);
        let all_links = links;
        let links: Vec<&WakeLink> = links
            .iter()
            .filter(|l| balls.iter().any(|b| b.tid == l.from))
            .filter(|l| balls.iter().any(|b| b.tid == l.to))
            .collect();
        self.nodes
            .retain(|tid, _| balls.iter().any(|b| b.tid == *tid));
        for ball in &balls {
            self.nodes.entry(ball.tid).or_insert_with(|| Node {
                position: seed(ball.tid),
                velocity: [0.0; 3],
            });
        }
        self.settle(&links);

        let dt = ui.input(|i| i.stable_dt).min(0.1);
        if response.dragged_by(PointerButton::Primary) {
            let delta = response.drag_delta();
            self.yaw += delta.x * 0.01;
            self.pitch = (self.pitch + delta.y * 0.01).clamp(-1.4, 1.4);
        } else if response.dragged_by(PointerButton::Secondary)
            || response.dragged_by(PointerButton::Middle)
        {
            self.pan += response.drag_delta();
        } else if !self.holding {
            self.yaw += SPIN * dt;
        }
        if response.hovered() {
            let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
            self.zoom = (self.zoom * (scroll * 0.003).exp() * pinch).clamp(0.3, 8.0);
        }
        if response.double_clicked() {
            self.zoom = 1.0;
            self.pan = Vec2::ZERO;
        }
        let time = ui.input(|i| i.time) as f32;

        // Fit the layout into the rectangle.
        let radius = self
            .nodes
            .values()
            .map(|n| length(n.position))
            .fold(1.0, f32::max);
        // The picked thread's panel covers the right side; the picture
        // moves left to make room.
        let picked = selected.and_then(|tid| {
            balls
                .iter()
                .chain(&exited)
                .find(|b| b.tid == tid && b.row.is_some())
        });
        let panel = match picked {
            Some(_) => details_area(rect),
            None => Rect::NOTHING,
        };
        let camera = Camera {
            center: rect.center() + self.pan
                - vec2(
                    if picked.is_some() {
                        panel.width() / 2.0
                    } else {
                        0.0
                    },
                    0.0,
                ),
            zoom: rect.width().min(rect.height()) * 0.42 / radius * self.zoom,
            distance: radius * 3.0,
            yaw: self.yaw,
            pitch: self.pitch,
        };
        let place = |tid: u32| camera.project(self.nodes[&tid].position);

        for link in &links {
            let (from, near_from) = place(link.from);
            let (to, near_to) = place(link.to);
            let near = (near_from + near_to) / 2.0;
            let width = 0.6 + (link.stats.total as f32 / 1e6).max(1.0).log10() * 0.4;
            painter.line_segment(
                [from, to],
                Stroke::new(width, WAIT.gamma_multiply(0.15 + 0.35 * near)),
            );
            // Dots run from the waker to the thread it woke.
            let dots = (link.stats.count as f32).log10().clamp(0.0, 3.0) as usize + 1;
            let speed = 0.15 + 0.1 * (link.stats.count as f32).log10().clamp(0.0, 4.0);
            let start = self.nodes[&link.from].position;
            let end = self.nodes[&link.to].position;
            for index in 0..dots {
                let t = (time * speed + index as f32 / dots as f32).fract();
                let (dot, near) = camera.project(add(start, scale(sub(end, start), t)));
                painter.circle_filled(dot, 1.5 + near, WAIT.gamma_multiply(0.5 + 0.5 * near));
            }
        }

        let max_cpu = balls.iter().map(|b| b.cpu_percent).fold(1.0, f64::max);
        let mut order: Vec<(f32, Pos2, &Ball)> = balls
            .iter()
            .map(|ball| {
                let (at, near) = place(ball.tid);
                (near, at, ball)
            })
            .collect();
        order.sort_by(|a, b| a.0.total_cmp(&b.0));

        let pointer = response.hover_pos();
        let mut hovered: Option<&Ball> = None;
        let busiest = busiest(&balls, LABELLED);
        let zoom = self.zoom.sqrt();
        let mut labels = Vec::new();
        for (near, at, ball) in order.iter().copied() {
            let size = 4.0 + 10.0 * (ball.cpu_percent / max_cpu).sqrt() as f32;
            let size = size * (0.7 + 0.5 * near) * zoom;
            let color = ball.color.gamma_multiply(0.45 + 0.55 * near);
            painter.circle_filled(at, size * 2.4, color.gamma_multiply(0.06));
            painter.circle_filled(at, size * 1.6, color.gamma_multiply(0.14));
            painter.circle_filled(at, size, color);
            painter.circle_filled(
                at - vec2(size, size) * 0.3,
                size * 0.35,
                Color32::from_white_alpha(60),
            );
            if ball.locked {
                // A slow pulse, so threads stuck on a lock catch the eye.
                let pulse = (time * 2.5).sin() * 0.5 + 0.5;
                painter.circle_stroke(
                    at,
                    size + 3.0 + 3.0 * pulse,
                    Stroke::new(1.2, LOCKED.gamma_multiply(0.3 + 0.5 * pulse)),
                );
            }
            if selected == Some(ball.tid) {
                painter.circle_stroke(at, size + 4.0, Stroke::new(1.5, ACCENT));
            }
            if pointer.is_some_and(|p| p.distance(at) < size + 4.0) {
                hovered = Some(ball);
            }
            let shown = busiest.contains(&ball.tid) || selected == Some(ball.tid) || ball.locked;
            if shown || hovered.is_some_and(|h| h.tid == ball.tid) {
                labels.push((at, size, ball, near));
            }
        }
        // On top of every ball, so a ball in front never hides a label.
        // The picked thread, threads stuck on a lock and the busiest go
        // first; a label that would cover another one waits for the pointer.
        labels.sort_by(|a, b| {
            let rank = |ball: &Ball| (selected == Some(ball.tid), ball.locked);
            rank(b.2)
                .cmp(&rank(a.2))
                .then(b.2.cpu_percent.total_cmp(&a.2.cpu_percent))
        });
        // Labels keep off the legend and off the labelled balls.
        let mut taken = vec![legend(&painter, rect), panel];
        taken.extend(
            labels
                .iter()
                .map(|(at, size, ..)| Rect::from_center_size(*at, Vec2::splat(size * 2.0))),
        );
        for (at, size, ball, near) in labels {
            let hovering = hovered.is_some_and(|h| h.tid == ball.tid);
            label(&painter, at, size, ball, near, &mut taken, hovering);
        }
        let right = if picked.is_some() {
            panel.left() - 12.0
        } else {
            rect.right() - 12.0
        };
        let corner = Pos2::new(right, rect.bottom() - 12.0);
        if let Some(ball) = exited_corner(&painter, corner, &exited, pointer, selected) {
            hovered = Some(ball);
        }

        let hint = if links.is_empty() {
            "Record running and waiting to see which thread wakes which."
        } else {
            "Drag to turn, right-drag to move, scroll to zoom, double-click to reset."
        };
        painter.text(
            rect.left_bottom() + vec2(12.0, -12.0),
            Align2::LEFT_BOTTOM,
            hint,
            FontId::proportional(12.0),
            TEXT_FAINT,
        );

        if let Some(ball) = picked
            && let Some(row) = ball.row.map(|index| &rows[index])
        {
            details(ui, panel, ball, row, all_links, rows);
        }

        self.holding = hovered.is_some();
        let mut clicked = None;
        if let Some(ball) = hovered
            && response.clicked()
            && ball.row.is_some()
        {
            clicked = Some(ball.tid);
        }

        // Twelve frames a second is smooth enough for slow motion and keeps
        // software drawing (no graphics card) cheap. In the background the
        // picture only follows the data.
        let focused = ui.input(|i| i.focused);
        let frame = if focused { FRAME } else { 1000 };
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(frame));
        clicked
    }

    /// One step of a spring layout: every two threads push each other
    /// away, linked threads pull together, everything drifts to the middle.
    fn settle(&mut self, links: &[&WakeLink]) {
        let tids: Vec<u32> = self.nodes.keys().copied().collect();
        let mut forces: HashMap<u32, Vec3> = tids.iter().map(|tid| (*tid, [0.0; 3])).collect();
        for (i, a) in tids.iter().enumerate() {
            for b in &tids[i + 1..] {
                let apart = sub(self.nodes[a].position, self.nodes[b].position);
                let distance = length(apart).max(0.05);
                let push = scale(apart, 0.08 / (distance * distance * distance));
                forces.insert(*a, add(forces[a], push));
                forces.insert(*b, sub(forces[b], push));
            }
        }
        for link in links {
            if link.from == link.to {
                continue;
            }
            let apart = sub(
                self.nodes[&link.to].position,
                self.nodes[&link.from].position,
            );
            let distance = length(apart).max(0.05);
            let pull = scale(apart, 0.05 * (distance - LINK_LENGTH) / distance);
            forces.insert(link.from, add(forces[&link.from], pull));
            forces.insert(link.to, sub(forces[&link.to], pull));
        }
        for (tid, node) in &mut self.nodes {
            let force = sub(forces[tid], scale(node.position, 0.02));
            node.velocity = scale(add(node.velocity, force), 0.8);
            let speed = length(node.velocity);
            if speed > 0.2 {
                node.velocity = scale(node.velocity, 0.2 / speed);
            }
            node.position = add(node.position, node.velocity);
        }
    }
}

struct Camera {
    center: Pos2,
    zoom: f32,
    distance: f32,
    yaw: f32,
    pitch: f32,
}

impl Camera {
    /// The point on screen, and how near it is: 1 in front, 0 at the back.
    fn project(&self, point: Vec3) -> (Pos2, f32) {
        let [x, y, z] = point;
        let (sin, cos) = self.yaw.sin_cos();
        let (x, z) = (x * cos + z * sin, z * cos - x * sin);
        let (sin, cos) = self.pitch.sin_cos();
        let (y, z) = (y * cos - z * sin, y * sin + z * cos);
        let perspective = self.distance / (self.distance + z);
        let at = self.center + vec2(x, y) * self.zoom * perspective;
        let near = (0.5 - z / (self.distance * 0.66)).clamp(0.0, 1.0);
        (at, near)
    }
}

/// The threads to draw: the process's own live ones, then threads of
/// other processes that woke them. Exited threads come back apart.
fn balls(rows: &[ThreadRow], links: &[WakeLink]) -> (Vec<Ball>, Vec<Ball>) {
    let ball = |(index, row): (usize, &ThreadRow)| Ball {
        tid: row.tid,
        label: row.label(),
        doing: row.doing.clone(),
        cpu_percent: row.cpu_percent,
        color: state_color(row.state),
        locked: row.state == ThreadState::Lock,
        row: Some(index),
    };
    let (live, exited): (Vec<_>, Vec<_>) = rows
        .iter()
        .enumerate()
        .partition(|(_, row)| row.state != ThreadState::Exited);
    let exited = exited.into_iter().map(ball).collect();
    let mut balls: Vec<Ball> = live.into_iter().take(MAX_NODES).map(ball).collect();
    for link in links {
        if balls.len() >= MAX_NODES {
            break;
        }
        let known =
            balls.iter().any(|b| b.tid == link.from) || rows.iter().any(|r| r.tid == link.from);
        if !known {
            balls.push(Ball {
                tid: link.from,
                label: format!("{} in {}", link.from, link.from_process),
                doing: "thread of another process".to_string(),
                cpu_percent: 0.0,
                color: OTHER_PROCESS,
                locked: false,
                row: None,
            });
        }
    }
    (balls, exited)
}

/// The thread's name, and below it what it does, in its state's colour.
/// The thread's name, and below it what it does in its state's colour,
/// on a dark backing so it stays readable over balls and lines. Skipped
/// when every spot around the ball would cover something already there,
/// unless `always`.
fn label(
    painter: &Painter,
    at: Pos2,
    radius: f32,
    ball: &Ball,
    near: f32,
    taken: &mut Vec<Rect>,
    always: bool,
) {
    let fade = 0.5 + 0.5 * near;
    let name = painter.layout_no_wrap(
        ball.label.clone(),
        FontId::proportional(11.5),
        TEXT.gamma_multiply(fade),
    );
    let doing = painter.layout_no_wrap(
        ball.doing.clone(),
        FontId::proportional(10.5),
        ball.color.gamma_multiply(0.85 * fade),
    );
    let size = vec2(
        name.size().x.max(doing.size().x),
        name.size().y + doing.size().y,
    );
    // Right of the ball, left of it, above it, below it.
    let spots = [
        Pos2::new(at.x + radius + 6.0, at.y - name.size().y),
        Pos2::new(at.x - radius - 6.0 - size.x, at.y - name.size().y),
        Pos2::new(at.x - size.x / 2.0, at.y - radius - 4.0 - size.y),
        Pos2::new(at.x - size.x / 2.0, at.y + radius + 4.0),
    ];
    let backing = |top: Pos2| Rect::from_min_size(top, size).expand2(vec2(4.0, 1.0));
    let free = spots
        .into_iter()
        .find(|top| !taken.iter().any(|r| r.intersects(backing(*top))));
    let Some(top) = free.or(always.then_some(spots[0])) else {
        return;
    };
    let backing = backing(top);
    taken.push(backing);
    painter.rect_filled(backing, 3.0, SIDE.gamma_multiply(0.8));
    let line = name.size().y;
    painter.galley(top, name, TEXT);
    painter.galley(top + vec2(0.0, line), doing, TEXT);
}

/// Exited threads as small dots in a box whose bottom right corner is
/// `corner`. Returns the one under the pointer.
fn exited_corner<'a>(
    painter: &Painter,
    corner: Pos2,
    exited: &'a [Ball],
    pointer: Option<Pos2>,
    selected: Option<u32>,
) -> Option<&'a Ball> {
    if exited.is_empty() {
        return None;
    }
    const STEP: f32 = 14.0;
    let shown = &exited[..exited.len().min(MAX_EXITED)];
    let columns = shown.len().min(12);
    let rows = shown.len().div_ceil(columns);
    let size = vec2(
        (columns as f32 * STEP + 16.0).max(90.0),
        rows as f32 * STEP + 30.0,
    );
    let area = Rect::from_min_max(corner - size, corner);
    painter.rect_filled(area, 4.0, SIDE.gamma_multiply(0.9));
    let title = if exited.len() > shown.len() {
        format!("{} exited (showing {})", exited.len(), shown.len())
    } else {
        format!("{} exited", exited.len())
    };
    painter.text(
        area.left_top() + vec2(8.0, 8.0),
        Align2::LEFT_TOP,
        title,
        FontId::proportional(11.0),
        TEXT_DIM,
    );
    let mut hovered = None;
    for (index, ball) in shown.iter().enumerate() {
        let (row, column) = (index / columns, index % columns);
        let at = area.left_top()
            + vec2(
                8.0 + STEP / 2.0 + column as f32 * STEP,
                26.0 + STEP / 2.0 + row as f32 * STEP,
            );
        painter.circle_filled(at, 4.0, ball.color);
        if selected == Some(ball.tid) {
            painter.circle_stroke(at, 7.0, Stroke::new(1.5, ACCENT));
        }
        if pointer.is_some_and(|p| p.distance(at) < 7.0) {
            hovered = Some((at, ball));
        }
    }
    let (at, ball) = hovered?;
    // The label goes left of the dot, away from the window's edge.
    let mut taken = vec![Rect::from_min_max(
        at,
        Pos2::new(corner.x + 400.0, at.y + 1.0),
    )];
    label(painter, at, 4.0, ball, 1.0, &mut taken, true);
    Some(ball)
}

/// What the size, the colours and the moving dots mean. Returns the
/// space it covers.
fn legend(painter: &Painter, rect: Rect) -> Rect {
    let entries: [(Color32, &str); 5] = [
        (RUNNING, "mostly running"),
        (THREAD, "mostly waiting"),
        (LOCKED, "waiting on a lock"),
        (TEXT_FAINT, "exited"),
        (OTHER_PROCESS, "thread of another process"),
    ];
    let font = FontId::proportional(11.0);
    let mut at = rect.left_top() + vec2(14.0, 16.0);
    for (color, text) in entries {
        painter.circle_filled(at, 4.0, color);
        painter.text(
            at + vec2(10.0, 0.0),
            Align2::LEFT_CENTER,
            text,
            font.clone(),
            TEXT_DIM,
        );
        at.y += 16.0;
    }
    at.y += 4.0;
    for text in [
        "bigger ball: more CPU",
        "moving dots: one thread waking another",
    ] {
        painter.text(
            at - vec2(4.0, 0.0),
            Align2::LEFT_CENTER,
            text,
            font.clone(),
            TEXT_FAINT,
        );
        at.y += 16.0;
    }
    Rect::from_min_max(rect.left_top(), Pos2::new(rect.left() + 230.0, at.y))
}

/// Where the panel about the picked thread goes: the top right corner.
fn details_area(rect: Rect) -> Rect {
    let width = 300.0;
    Rect::from_min_size(
        rect.right_top() + vec2(-width - 12.0, 12.0),
        vec2(width, rect.height() - 24.0),
    )
}

/// A panel in the top right corner about the picked thread.
fn details(
    ui: &mut Ui,
    area: Rect,
    ball: &Ball,
    row: &ThreadRow,
    links: &[WakeLink],
    rows: &[ThreadRow],
) {
    let name = |tid: u32| {
        if let Some(row) = rows.iter().find(|r| r.tid == tid) {
            return row.label();
        }
        match links.iter().find(|l| l.from == tid) {
            Some(link) => format!("{tid} in {}", link.from_process),
            None => tid.to_string(),
        }
    };
    let mut woken_by: Vec<&WakeLink> = links.iter().filter(|l| l.to == row.tid).collect();
    woken_by.sort_by_key(|l| std::cmp::Reverse(l.stats.count));
    let mut woke: Vec<&WakeLink> = links.iter().filter(|l| l.from == row.tid).collect();
    woke.sort_by_key(|l| std::cmp::Reverse(l.stats.count));

    let width = area.width();
    let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(area));
    egui::Frame::new()
        .fill(EDITOR.gamma_multiply(0.94))
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(6)
        .inner_margin(12)
        .show(&mut ui, |ui| {
            ui.set_width(width - 24.0);
            let small = |text: String| egui::RichText::new(text).color(TEXT_DIM).small();
            ui.label(egui::RichText::new(&ball.label).color(TEXT_BRIGHT).strong());
            if !ball.doing.is_empty() {
                ui.label(egui::RichText::new(&ball.doing).color(ball.color));
            }
            if let Some(start) = &row.start {
                ui.label(small(format!("started in {}", start.function)));
            }
            ui.add_space(6.0);
            ui.label(small(format!(
                "CPU {:.1}%   running {}   waiting {}",
                row.cpu_percent,
                duration_text(row.stats.running),
                duration_text(row.stats.waiting)
            )));
            ui.label(small(format!("{} waits", row.stats.waits)));
            let list =
                |ui: &mut Ui, title: &str, links: &[&WakeLink], other: fn(&WakeLink) -> u32| {
                    if links.is_empty() {
                        return;
                    }
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(title).color(TEXT).small());
                    for link in links.iter().take(4) {
                        ui.label(small(format!(
                            "  {}  ({} times)",
                            name(other(link)),
                            link.stats.count
                        )));
                    }
                };
            list(ui, "Woken most by", &woken_by, |l| l.from);
            list(ui, "Woke most", &woke, |l| l.to);
        });
}

fn busiest(balls: &[Ball], count: usize) -> Vec<u32> {
    let mut by_cpu: Vec<&Ball> = balls.iter().filter(|b| b.row.is_some()).collect();
    by_cpu.sort_by(|a, b| b.cpu_percent.total_cmp(&a.cpu_percent));
    by_cpu.iter().take(count).map(|b| b.tid).collect()
}

/// A starting place that depends only on the thread id, so the picture
/// comes out the same each time.
fn seed(tid: u32) -> Vec3 {
    let hash = tid.wrapping_mul(2_654_435_761);
    let part = |shift: u32| ((hash >> shift) & 0xff) as f32 / 255.0 - 0.5;
    [part(0) * 2.0, part(8) * 2.0, part(16) * 2.0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_puts_the_middle_in_the_middle() {
        let camera = Camera {
            center: Pos2::new(100.0, 50.0),
            zoom: 10.0,
            distance: 3.0,
            yaw: 0.7,
            pitch: 0.3,
        };
        let (at, near) = camera.project([0.0; 3]);
        assert_eq!(at, Pos2::new(100.0, 50.0));
        assert!(near > 0.0 && near < 1.0);
    }

    #[test]
    fn seeds_are_spread_out() {
        assert_ne!(seed(1), seed(2));
        assert!(seed(1234).iter().all(|v| v.abs() <= 1.0));
    }
}
