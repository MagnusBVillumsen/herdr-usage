use std::collections::VecDeque;

use chrono::{Local, TimeZone};
use crossterm::style::Color;

use crate::limits::{Level, Plan, Plans, Window};
use crate::machines::{History, Load, Machine, Pressure, Status};

pub type Line = Vec<(Option<Color>, String)>;

pub struct Slot {
    pub machine: Machine,
    pub status: Option<Status>,
    pub history: History,
}

pub struct State {
    pub plans: Option<Plans>,
    pub machines: Vec<Slot>,
    pub probed: Option<i64>,
}

const DIM: Option<Color> = Some(Color::DarkGrey);

fn color(level: Level) -> Color {
    match level {
        Level::Fine => Color::Green,
        Level::Warn => Color::Yellow,
        Level::Critical => Color::Red,
    }
}

/// Fine below `warn`, critical from `crit`.
fn level_of(p: f64, warn: f64, crit: f64) -> Level {
    match p {
        p if p >= crit => Level::Critical,
        p if p >= warn => Level::Warn,
        _ => Level::Fine,
    }
}

fn bar(line: &mut Line, p: f64, width: usize, c: Color, mark: Option<f64>) {
    let filled = ((p / 100.0 * width as f64).round() as usize).min(width);
    let mark = mark.map(|m| ((m * width as f64) as usize).min(width.saturating_sub(1)));
    for i in 0..width {
        let (col, ch) = match (Some(i) == mark, i < filled) {
            (true, _) => (Color::White, "│"),
            (false, true) => (c, "█"),
            (false, false) => (Color::DarkGrey, "░"),
        };
        match line.last_mut() {
            Some((Some(last), s)) if *last == col => s.push_str(ch),
            _ => line.push((Some(col), ch.into())),
        }
    }
}

const SPARKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// The last `width` samples as bars scaled to `max`, newest on the right.
fn spark(line: &mut Line, samples: &VecDeque<Option<f64>>, width: usize, max: f64, c: Color) {
    let skip = samples.len().saturating_sub(width);
    let pad = width.saturating_sub(samples.len());
    line.push((DIM, "·".repeat(pad)));
    let mut text = String::new();
    for s in samples.iter().skip(skip) {
        text.push(match s {
            Some(v) if max > 0.0 => {
                let i = (v / max * SPARKS.len() as f64).ceil() as usize;
                SPARKS[i.clamp(1, SPARKS.len()) - 1]
            }
            _ => '·',
        });
    }
    line.push((Some(c), text));
}

pub fn until(ts: i64, now: i64) -> String {
    let d = (ts - now).max(0);
    let (days, hours, mins) = (d / 86400, d % 86400 / 3600, d % 3600 / 60);
    match (days, hours) {
        (0, 0) => format!("{mins}m"),
        (0, _) => format!("{hours}h {mins:02}m"),
        _ => format!("{days}d {hours}h"),
    }
}

pub fn clock(ts: i64, now: i64) -> String {
    let Some(t) = Local.timestamp_opt(ts, 0).single() else {
        return String::new();
    };
    if (ts - now).abs() < 20 * 3600 {
        t.format("%H:%M").to_string()
    } else {
        t.format("%a %H:%M").to_string()
    }
}

fn ago(secs: i64) -> String {
    match secs {
        s if s < 60 => "now".into(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86400 => format!("{}h {:02}m ago", s / 3600, s % 3600 / 60),
        s => format!("{}d {}h ago", s / 86400, s % 86400 / 3600),
    }
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1u64 << 30) as f64
}

fn size(bytes: u64) -> String {
    match gib(bytes) {
        g if g >= 1000.0 => format!("{:.1} TB", g / 1024.0),
        g if g >= 100.0 => format!("{g:.0} GB"),
        g => format!("{g:.1} GB"),
    }
}

fn rate(bps: f64) -> String {
    match bps {
        b if b >= 1024.0 * 1024.0 * 1024.0 => format!("{:.1} GB/s", b / 1073741824.0),
        b if b >= 1024.0 * 1024.0 => format!("{:.1} MB/s", b / 1048576.0),
        b if b >= 1024.0 => format!("{:.0} KB/s", b / 1024.0),
        b => format!("{b:.0} B/s"),
    }
}

pub fn first_line(e: &str, max: usize) -> String {
    let line = e.lines().next().unwrap_or_default();
    match line.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

fn plan_lines(lines: &mut Vec<Line>, name: &str, plan: Option<&Plan>, width: usize, now: i64) {
    let head = format!("  {name:<9}");
    let Some(plan) = plan else {
        lines.push(vec![(None, head), (DIM, "loading…".into())]);
        return;
    };
    let windows = plan.windows.as_deref().unwrap_or_default();
    if windows.is_empty() {
        let (c, text) = match &plan.error {
            Some(e) => (Some(Color::Yellow), first_line(e, 70)),
            None if plan.windows.is_some() => (DIM, "no limits reported".into()),
            None => (DIM, "no data yet".into()),
        };
        lines.push(vec![(None, head), (c, text)]);
        return;
    }
    let bw = width.saturating_sub(11 + 7 + 5 + 11 + 10).clamp(6, 24);
    for (i, w) in windows.iter().enumerate() {
        let label = if i == 0 { head.clone() } else { " ".repeat(11) };
        lines.push(window_line(label, w, bw, width, now));
    }
    let age = plan.read.map(|t| now - t).unwrap_or(0);
    let indent = (None, " ".repeat(18));
    if let Some(e) = &plan.error {
        lines.push(vec![
            indent,
            (Some(Color::Yellow), first_line(e, 60)),
            (DIM, format!(" · read {}", ago(age))),
        ]);
    } else if age >= 600 {
        let c = if age >= 3600 {
            Color::Yellow
        } else {
            Color::DarkGrey
        };
        lines.push(vec![indent, (Some(c), format!("read {}", ago(age)))]);
    }
}

fn window_line(label: String, w: &Window, bw: usize, width: usize, now: i64) -> Line {
    let mut line = vec![(None, label), (None, format!("{:<7}", w.label))];
    let used = w.used_at(now);
    let c = color(w.level(now));
    bar(&mut line, used, bw, c, w.passed(now));
    if w.is_reset(now) {
        line.push((DIM, format!(" {:>3.0}%   reset", used)));
        return line;
    }
    line.push((Some(c), format!(" {:>3.0}%", used)));
    if let Some(p) = w.pace(now) {
        let pc = color(level_of(p, 85.0, 100.0));
        line.push((DIM, "  pace ".into()));
        line.push((Some(pc), format!("{:<4}", format!("{p:.0}%"))));
    } else {
        line.push((None, " ".repeat(11)));
    }
    if let Some(ts) = w.resets {
        let used: usize = line.iter().map(|(_, t)| t.chars().count()).sum();
        let left = width.saturating_sub(used);
        let full = format!("  resets in {} · {}", until(ts, now), clock(ts, now));
        let short = format!("  ↻ {}", until(ts, now));
        if let Some(t) = [full, short]
            .into_iter()
            .find(|t| t.chars().count() <= left)
        {
            line.push((DIM, t));
        }
    }
    line
}

fn agents_text(line: &mut Line, s: &Status) {
    let Some(a) = &s.agents else { return };
    let parts = [
        (a.blocked, "blocked", Color::Red),
        (a.done, "done", Color::Green),
        (a.working, "working", Color::Cyan),
        (a.idle, "idle", Color::DarkGrey),
    ];
    line.push((None, "  ".into()));
    let mut first = true;
    for (n, what, c) in parts.into_iter().filter(|p| p.0 > 0) {
        if !first {
            line.push((DIM, " · ".into()));
        }
        first = false;
        line.push((Some(c), format!("{n} {what}")));
    }
    if first {
        line.push((DIM, "no agents".into()));
    }
}

/// Columns before a graph: indent, label, bar, value.
const ROW: usize = 4 + 6 + 12 + 2 + 14;

fn row(label: &str, p: f64, c: Color, value: String) -> Line {
    let mut line = vec![(None, "    ".into()), (DIM, format!("{label:<6}"))];
    bar(&mut line, p, 12, c, None);
    line.push((Some(c), format!("  {value:<14}")));
    line
}

fn machine_lines(lines: &mut Vec<Line>, slot: &Slot, width: usize, graphs: bool) {
    let name = format!("{:<12}", first_line(&slot.machine.label, 11));
    let Some(s) = &slot.status else {
        lines.push(vec![
            (DIM, "  · ".into()),
            (None, name),
            (DIM, "checking…".into()),
        ]);
        return;
    };
    let l: &Load = match &s.load {
        Ok(l) => l,
        Err(e) => {
            let msg = format!(
                "offline  {}",
                first_line(&e.to_string(), width.saturating_sub(26))
            );
            lines.push(vec![(DIM, "  ○ ".into()), (DIM, name), (DIM, msg)]);
            return;
        }
    };
    let mut head = vec![(Some(Color::Green), "  ● ".into()), (None, name)];
    head.push((DIM, format!("{} · load {:.1}/{}", l.os, l.load, l.cores)));
    agents_text(&mut head, s);
    lines.push(head);

    let gw = if graphs {
        width.saturating_sub(ROW + 1).min(40)
    } else {
        0
    };
    let gw = if gw >= 8 { gw } else { 0 };
    let h = &slot.history;

    let c = color(level_of(l.cpu, 85.0, 95.0));
    let mut cpu = row("CPU", l.cpu, c, format!("{:.0}%", l.cpu));
    if gw > 0 {
        spark(&mut cpu, &h.cpu, gw, 100.0, Color::Cyan);
    }
    lines.push(cpu);

    let mem = l.mem_used as f64 / l.mem_total as f64 * 100.0;
    let mc = match l.pressure {
        Some(Pressure::Critical) => Color::Red,
        Some(Pressure::Warn) => Color::Yellow,
        Some(Pressure::Normal) => Color::Green,
        None => color(level_of(mem, 85.0, 95.0)),
    };
    let total = gib(l.mem_total);
    let mut m = row(
        "Mem",
        mem,
        mc,
        format!("{:.1}/{total:.0} GB", gib(l.mem_used)),
    );
    if gw > 0 {
        spark(&mut m, &h.mem, gw, 100.0, Color::Cyan);
    }
    lines.push(m);

    let mut swap = if l.swap_total == 0 {
        let mut line = vec![(None, "    ".into()), (DIM, format!("{:<6}", "Swap"))];
        line.push((DIM, format!("{:<28}", "none")));
        line
    } else {
        let p = l.swap_used as f64 / l.swap_total as f64 * 100.0;
        let value = format!("{:.1}/{:.0} GB", gib(l.swap_used), gib(l.swap_total));
        row("Swap", p, color(level_of(p, 85.0, 95.0)), value)
    };
    let disk_total = l.disk_used + l.disk_free;
    let disk = (disk_total > 0).then(|| {
        let p = l.disk_used as f64 / disk_total as f64 * 100.0;
        row(
            "Disk",
            p,
            color(level_of(p, 90.0, 95.0)),
            format!("{} free", size(l.disk_free)),
        )
    });
    match disk {
        Some(d) if width >= 2 * ROW => {
            swap.extend(d.into_iter().skip(1));
            lines.push(swap);
        }
        Some(d) => {
            lines.push(swap);
            lines.push(d);
        }
        None => lines.push(swap),
    }

    let (rx, tx) = (
        h.rx.back().copied().flatten(),
        h.tx.back().copied().flatten(),
    );
    let show = |r: Option<f64>| r.map(rate).unwrap_or_else(|| "…".into());
    let mut net = vec![(None, "    ".into()), (DIM, format!("{:<6}", "Net"))];
    net.push((Some(Color::Cyan), format!("↓ {:<12}", show(rx))));
    net.push((Some(Color::Magenta), format!("↑ {:<16}", show(tx))));
    if gw >= 9 {
        let max =
            h.rx.iter()
                .chain(h.tx.iter())
                .flatten()
                .fold(100.0 * 1024.0, |a: f64, b| a.max(*b));
        let half = (gw - 1) / 2;
        spark(&mut net, &h.rx, half, max, Color::Cyan);
        net.push((None, " ".into()));
        spark(&mut net, &h.tx, half, max, Color::Magenta);
    }
    lines.push(net);
}

pub fn render(state: &State, width: usize, graphs: bool, now: i64) -> Vec<Line> {
    let title = |s: &str| vec![(DIM, s.to_owned())];
    let mut lines = vec![title(" Plan limits"), vec![]];
    let plans = state.plans.as_ref();
    plan_lines(&mut lines, "Claude", plans.map(|p| &p.claude), width, now);
    plan_lines(&mut lines, "Codex", plans.map(|p| &p.codex), width, now);
    lines.push(vec![]);
    lines.push(title(" Machines"));
    for slot in &state.machines {
        lines.push(vec![]);
        machine_lines(&mut lines, slot, width, graphs);
    }
    lines
}

/// Cuts a line to `width` columns.
pub fn clip(line: &Line, width: usize) -> Line {
    let mut left = width;
    let mut out = Line::new();
    for (c, text) in line {
        if left == 0 {
            break;
        }
        let n = text.chars().count();
        if n <= left {
            out.push((*c, text.clone()));
            left -= n;
        } else {
            out.push((*c, text.chars().take(left).collect()));
            left = 0;
        }
    }
    out
}

/// One line for Herdr's tab bar: `Claude 5h 38% wk 41% · Codex 5h 12% wk 54%`.
/// The tab bar drops colors, so a red or yellow dot marks a plan in trouble.
pub fn status_line(plans: &Plans, now: i64) -> String {
    let mut parts = Vec::new();
    for (name, plan) in [("Claude", &plans.claude), ("Codex", &plans.codex)] {
        let windows = plan.windows.as_deref().unwrap_or_default();
        if windows.is_empty() {
            if plan.error.is_some() {
                parts.push(format!("{name} ?"));
            }
            continue;
        }
        let shown = &windows[..windows.len().min(2)];
        let worst = shown
            .iter()
            .map(|w| w.level(now))
            .max()
            .unwrap_or(Level::Fine);
        let mut s = match worst {
            Level::Critical => "🔴 ".to_owned(),
            Level::Warn => "🟡 ".to_owned(),
            Level::Fine => String::new(),
        };
        s.push_str(name);
        for w in shown {
            let label = if w.label == "week" { "wk" } else { &w.label };
            s.push_str(&format!(" {label} {:.0}%", w.used_at(now)));
        }
        if plan.read.is_some_and(|t| now - t >= 3600) {
            s.push_str(" (old)");
        }
        parts.push(s);
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(windows: Vec<(f64, i64)>, now: i64) -> Plan {
        Plan {
            windows: Some(
                windows
                    .into_iter()
                    .zip(["5h", "week"])
                    .map(|((used, left), label)| Window {
                        label: label.into(),
                        used,
                        resets: Some(now + left),
                        period: Some(if label == "5h" { 18000 } else { 604800 }),
                    })
                    .collect(),
            ),
            read: Some(now),
            ..Plan::default()
        }
    }

    #[test]
    fn status_line_marks_plans_in_trouble() {
        let now = 1_000_000;
        let plans = Plans {
            claude: plan(vec![(38.0, 9000), (41.0, 300000)], now),
            codex: plan(vec![(92.0, 3600), (54.0, 300000)], now),
        };
        assert_eq!(
            status_line(&plans, now),
            "Claude 5h 38% wk 41% · 🔴 Codex 5h 92% wk 54%"
        );
        let empty = Plans {
            claude: Plan {
                error: Some("x".into()),
                ..Plan::default()
            },
            codex: Plan::default(),
        };
        assert_eq!(status_line(&empty, now), "Claude ?");
    }

    #[test]
    fn bars_carry_the_pace_mark() {
        let mut line = Line::new();
        bar(&mut line, 50.0, 10, Color::Green, Some(0.8));
        let text: String = line.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(text, "█████░░░│░");
    }

    #[test]
    fn sparks_scale_and_pad() {
        let mut line = Line::new();
        let q: VecDeque<_> = [Some(0.0), None, Some(50.0), Some(100.0)].into();
        spark(&mut line, &q, 6, 100.0, Color::Cyan);
        let text: String = line.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(text, "··▁·▄█");
    }

    #[test]
    fn clip_cuts_at_the_width() {
        let line = vec![(None, "abc".to_owned()), (DIM, "défg".to_owned())];
        let text: String = clip(&line, 5).iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(text, "abcdé");
    }
}
