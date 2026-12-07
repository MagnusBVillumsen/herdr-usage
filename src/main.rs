mod limits;
mod machines;
mod shell;
mod view;

use std::io::{IsTerminal, Write, stdout};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use machines::clock;

use anyhow::Result;
use chrono::{Local, TimeZone};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::style::{Color, Print, ResetColor, SetForegroundColor};
use crossterm::{cursor, execute, queue, terminal};

use machines::History;
use view::{Line, Slot, State};

/// The cache decides when the network is asked; this only re-reads it.
const PLAN_PERIOD: Duration = Duration::from_secs(30);
const MACHINE_PERIOD: Duration = Duration::from_secs(3);
const OFFLINE_PERIOD: Duration = Duration::from_secs(15);
/// The sampler runs all day, so it asks less often.
const SAMPLE_PERIOD: Duration = Duration::from_secs(5);
const SAMPLE_OFFLINE_PERIOD: Duration = Duration::from_secs(30);
/// How often the history is shared through the cache file.
const SHARE_PERIOD: Duration = Duration::from_secs(3);
/// A sampler that has not written for this long has stopped.
const SAMPLER_STALE: f64 = 20.0;

fn draw(out: &mut impl Write, lines: &[Line], eol: &str, color: bool) -> Result<()> {
    for line in lines {
        for (c, text) in line {
            match c.filter(|_| color) {
                Some(c) => queue!(out, SetForegroundColor(c), Print(text), ResetColor)?,
                None => queue!(out, Print(text))?,
            }
        }
        queue!(out, Print(eol))?;
    }
    Ok(())
}

/// Runs `work` now and then every `period`, or sooner when woken. The flag
/// tells `work` whether it was woken.
fn every(period: Duration, wake: mpsc::Receiver<()>, mut work: impl FnMut(bool)) {
    let mut woken = false;
    loop {
        work(woken);
        match wake.recv_timeout(period) {
            Ok(()) => woken = true,
            Err(mpsc::RecvTimeoutError::Timeout) => woken = false,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn probe_machines(state: &Mutex<State>, machines: &[machines::Machine]) {
    let statuses: Vec<_> = thread::scope(|s| {
        let handles: Vec<_> = machines
            .iter()
            .map(|m| s.spawn(move || machines::probe(m)))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let at = clock();
    let mut st = state.lock().unwrap();
    for (slot, status) in st.machines.iter_mut().zip(statuses) {
        slot.history.record(status.load.as_ref().ok(), at);
        slot.status = Some(status);
    }
    st.probed = Some(limits::now());
}

/// Probes one machine until the screen closes; an offline machine is asked
/// less often, so its SSH timeouts do not hold up the others.
fn watch_machine(state: &Mutex<State>, i: usize, m: &machines::Machine, wake: mpsc::Receiver<()>) {
    loop {
        let status = machines::probe(m);
        let period = if status.load.is_ok() {
            MACHINE_PERIOD
        } else {
            OFFLINE_PERIOD
        };
        {
            let mut st = state.lock().unwrap();
            let slot = &mut st.machines[i];
            slot.history.record(status.load.as_ref().ok(), clock());
            slot.status = Some(status);
            st.probed = Some(limits::now());
        }
        if let Err(mpsc::RecvTimeoutError::Disconnected) = wake.recv_timeout(period) {
            break;
        }
    }
}

/// Starts each machine's graphs from the last saved history.
fn seed(state: &mut State) {
    let Some(saved) = machines::load_saved() else {
        return;
    };
    for slot in &mut state.machines {
        if let Some(h) = saved.machines.get(&slot.machine.label) {
            slot.history = h.clone();
        }
    }
}

fn save(state: &State) -> Result<()> {
    machines::save(
        state
            .machines
            .iter()
            .map(|s| (s.machine.label.as_str(), &s.history)),
    )
}

/// While the sampler runs, its history is the fuller one, so the popup shows
/// it. Without a sampler, the popup saves its own for the next time.
fn share_history(state: &Mutex<State>) {
    let saved = machines::load_saved();
    let mut st = state.lock().unwrap();
    match saved {
        Some(s) if s.pid != std::process::id() && clock() - s.written < SAMPLER_STALE => {
            for slot in &mut st.machines {
                if let Some(h) = s.machines.get(&slot.machine.label) {
                    slot.history = h.clone();
                }
            }
        }
        _ => {
            let _ = save(&st);
        }
    }
}

/// Samples every machine for good, so the popup opens on full graphs.
fn sampler() -> Result<()> {
    let (mut state, machines) = new_state();
    seed(&mut state);
    let state = Arc::new(Mutex::new(state));
    for (i, m) in machines.into_iter().enumerate() {
        let state = state.clone();
        thread::spawn(move || {
            loop {
                let load = machines::sample(&m);
                let period = if load.is_ok() {
                    SAMPLE_PERIOD
                } else {
                    SAMPLE_OFFLINE_PERIOD
                };
                state.lock().unwrap().machines[i]
                    .history
                    .record(load.as_ref().ok(), clock());
                thread::sleep(period);
            }
        });
    }
    loop {
        thread::sleep(SAMPLE_PERIOD);
        if let Err(e) = save(&state.lock().unwrap()) {
            eprintln!("herdr-usage: saving the history: {e:#}");
        }
    }
}

fn new_state() -> (State, Vec<machines::Machine>) {
    let machines = machines::list();
    let state = State {
        plans: None,
        machines: machines
            .iter()
            .map(|m| Slot {
                machine: m.clone(),
                status: None,
                history: History::default(),
            })
            .collect(),
        probed: None,
    };
    (state, machines)
}

fn once() -> Result<()> {
    let (state, machines) = new_state();
    let state = Mutex::new(state);
    thread::scope(|s| {
        s.spawn(|| state.lock().unwrap().plans = Some(limits::load(false)));
        s.spawn(|| probe_machines(&state, &machines));
    });
    let lines = view::render(&state.lock().unwrap(), 100, false, limits::now());
    let mut out = stdout();
    let color = out.is_terminal();
    draw(&mut out, &lines, "\n", color)?;
    Ok(out.flush()?)
}

struct Screen;

impl Screen {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        execute!(stdout(), terminal::EnterAlternateScreen, cursor::Hide)?;
        Ok(Screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(stdout(), cursor::Show, terminal::LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

fn interactive() -> Result<()> {
    let (mut state, machines) = new_state();
    seed(&mut state);
    let state = Arc::new(Mutex::new(state));
    let (plan_wake, plan_rx) = mpsc::channel();
    {
        let state = state.clone();
        thread::spawn(move || {
            every(PLAN_PERIOD, plan_rx, |force| {
                let plans = limits::load(force);
                state.lock().unwrap().plans = Some(plans);
            })
        });
    }
    let machine_wake: Vec<_> = machines
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            let (wake, rx) = mpsc::channel();
            let state = state.clone();
            thread::spawn(move || watch_machine(&state, i, &m, rx));
            wake
        })
        .collect();

    let _screen = Screen::enter()?;
    let mut out = stdout();
    let mut scroll = 0usize;
    let mut shared = Instant::now() - SHARE_PERIOD;
    loop {
        if shared.elapsed() >= SHARE_PERIOD {
            share_history(&state);
            shared = Instant::now();
        }
        let (cols, rows) = terminal::size()?;
        let (width, height) = (cols as usize, (rows as usize).max(3));
        let now = limits::now();
        let st = state.lock().unwrap();
        let updated = st
            .probed
            .and_then(|ts| Local.timestamp_opt(ts, 0).single())
            .map(|t| format!("updated {}", t.format("%H:%M:%S")))
            .unwrap_or_default();
        let body = view::render(&st, width, true, now);
        drop(st);

        let room = height - 2;
        scroll = scroll.min(body.len().saturating_sub(room));
        let keys = if body.len() > room {
            " r refresh · j/k scroll · q close"
        } else {
            " r refresh · q close"
        };
        let used = keys.chars().count() + updated.len() + 1;
        let updated = if used < width { updated } else { String::new() };
        let gap = width.saturating_sub(keys.chars().count() + updated.len() + 1);
        let footer = vec![(
            Some(Color::DarkGrey),
            format!("{keys}{}{updated} ", " ".repeat(gap)),
        )];

        let mut lines = vec![vec![]];
        lines.extend(
            body.iter()
                .skip(scroll)
                .take(room)
                .map(|l| view::clip(l, width)),
        );
        lines.resize(height - 1, vec![]);
        lines.push(view::clip(&footer, width));
        // Overwrite in place and flush once, so a frame never shows half drawn.
        let (last, rest) = lines.split_last().unwrap();
        queue!(out, cursor::MoveTo(0, 0))?;
        draw(&mut out, rest, "\x1b[K\r\n", true)?;
        draw(&mut out, std::slice::from_ref(last), "\x1b[K", true)?;
        out.flush()?;

        if !event::poll(Duration::from_millis(500))? {
            continue;
        }
        let Event::Key(k) = event::read()? else {
            continue;
        };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        let page = room.saturating_sub(1).max(1);
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => break,
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => break,
            KeyCode::Char('r') => {
                let _ = plan_wake.send(());
                for w in &machine_wake {
                    let _ = w.send(());
                }
            }
            KeyCode::Char('j') | KeyCode::Down => scroll += 1,
            KeyCode::Char('k') | KeyCode::Up => scroll = scroll.saturating_sub(1),
            KeyCode::Char(' ') | KeyCode::PageDown => scroll += page,
            KeyCode::PageUp => scroll = scroll.saturating_sub(page),
            KeyCode::Char('g') | KeyCode::Home => scroll = 0,
            KeyCode::Char('G') | KeyCode::End => scroll = usize::MAX,
            _ => {}
        }
    }
    share_history(&state);
    Ok(())
}

fn main() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("--once") => once(),
        Some("bar") => {
            println!("{}", view::status_line(&limits::load(false), limits::now()));
            Ok(())
        }
        Some("sample") => sampler(),
        Some("-h" | "--help") => {
            println!("herdr-usage          plan limits and machines, live");
            println!("herdr-usage --once   the same, printed once");
            println!("herdr-usage bar      one line of plan limits for Herdr's tab bar");
            println!("herdr-usage sample   keep sampling machines, so the graphs open full");
            Ok(())
        }
        _ => interactive(),
    }
}
