use std::collections::VecDeque;
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::shell;

/// Samples kept for the graphs.
pub const HISTORY: usize = 40;

#[derive(Clone)]
pub struct Machine {
    pub label: String,
    /// The saved Herdr machine's SSH target; `None` for this machine.
    pub target: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    Warn,
    Critical,
}

#[derive(Debug, Default)]
pub struct Load {
    pub os: String,
    pub cpu: f64,
    pub mem_used: u64,
    pub mem_total: u64,
    pub pressure: Option<Pressure>,
    pub swap_used: u64,
    pub swap_total: u64,
    pub disk_used: u64,
    pub disk_free: u64,
    /// Bytes received and sent since boot on physical interfaces.
    pub net: Option<(u64, u64)>,
    pub load: f64,
    pub cores: u32,
}

#[derive(Default)]
pub struct Agents {
    pub working: usize,
    pub blocked: usize,
    pub done: usize,
    pub idle: usize,
}

pub struct Status {
    pub load: Result<Load>,
    pub agents: Option<Agents>,
}

/// One line per reading, with the C locale so numbers keep their dots.
const PROBE: &str = r#"
export LC_ALL=C
echo "os $(uname -s)"
if [ -r /proc/stat ]; then
  c() { awk '/^cpu /{t=0; for(i=2;i<=NF;i++) t+=$i; print t, $5+$6}' /proc/stat; }
  a=$(c); sleep 0.5; b=$(c)
  echo "$a $b" | awk '{dt=$3-$1; di=$4-$2; printf "cpu %.1f\n", (dt > 0 ? 100*(dt-di)/dt : 0)}'
  awk '/^MemTotal:/{t=$2} /^MemAvailable:/{a=$2} /^SwapTotal:/{st=$2} /^SwapFree:/{sf=$2}
       END{printf "mem %d %d\nswap %d %d\n", (t-a)*1024, t*1024, (st-sf)*1024, st*1024}' /proc/meminfo
  if [ -r /proc/pressure/memory ]; then
    awk '/^some/{split($2,v,"="); print "psi", v[2]}' /proc/pressure/memory
  fi
  { df -kP "$HOME" 2>/dev/null || df -kP /; } | awk 'NR==2{printf "disk %d %d\n", $3*1024, $4*1024}'
  awk -F'[: ]+' 'NR>2{
      i=$2; if (i ~ /^(lo|veth|docker|br-|virbr|tun|tap|tailscale|wg|zt)/) next
      rx+=$3; tx+=$11; n++
    } END{if (n) printf "net %.0f %.0f\n", rx, tx}' /proc/net/dev
  echo "load $(cut -d' ' -f1 /proc/loadavg) $(getconf _NPROCESSORS_ONLN)"
else
  top -l 2 -n 0 -s 1 | awk '/CPU usage/{u=$3+$5} END{printf "cpu %.1f\n", u}'
  vm_stat | awk -v total="$(sysctl -n hw.memsize)" '/page size of/{ps=$8} /Pages active/{a=$3} /Pages wired/{w=$4} /occupied by compressor/{c=$5} END{printf "mem %d %d\n", (a+w+c)*ps, total}'
  echo "pressure $(sysctl -n kern.memorystatus_vm_pressure_level 2>/dev/null)"
  sysctl -n vm.swapusage | awk '{t=$3; u=$6; gsub("M","",t); gsub("M","",u); printf "swap %.0f %.0f\n", u*1048576, t*1048576}'
  { df -k "$HOME" 2>/dev/null || df -k /; } | awk 'NR==2{printf "disk %d %d\n", $3*1024, $4*1024}'
  netstat -ibn | awk '$1 ~ /^en/ && $3 ~ /^<Link/ {rx+=$(NF-4); tx+=$(NF-1); n++} END{if (n) printf "net %.0f %.0f\n", rx, tx}'
  echo "load $(sysctl -n vm.loadavg | awk '{print $2}') $(sysctl -n hw.ncpu)"
fi
"#;

fn herdr() -> Command {
    Command::new(std::env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".into()))
}

/// This machine first, then every enabled saved Herdr machine.
pub fn list() -> Vec<Machine> {
    let host = Command::new("uname")
        .arg("-n")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "local".into());
    let host = host.split('.').next().unwrap_or(&host).to_owned();
    let mut machines = vec![Machine {
        label: host,
        target: None,
    }];
    let saved = herdr()
        .args(["machine", "list", "--json"])
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice::<Vec<Value>>(&o.stdout).ok())
        .unwrap_or_default();
    for m in saved.iter().filter(|m| m["enabled"] != false) {
        if let (Some(label), Some(target)) = (m["label"].as_str(), m["target"].as_str()) {
            machines.push(Machine {
                label: label.into(),
                target: Some(target.into()),
            });
        }
    }
    machines
}

fn parse_load(out: &str) -> Result<Load> {
    let mut load = Load {
        cores: 1,
        ..Load::default()
    };
    for line in out.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        match f.as_slice() {
            ["os", os] => load.os = os.to_lowercase(),
            ["cpu", p] => load.cpu = p.parse().context("cpu")?,
            ["mem", u, t] => {
                load.mem_used = u.parse().context("mem")?;
                load.mem_total = t.parse().context("mem")?;
            }
            ["swap", u, t] => {
                load.swap_used = u.parse().unwrap_or(0);
                load.swap_total = t.parse().unwrap_or(0);
            }
            ["disk", u, f] => {
                load.disk_used = u.parse().unwrap_or(0);
                load.disk_free = f.parse().unwrap_or(0);
            }
            ["net", rx, tx] => load.net = rx.parse().ok().zip(tx.parse().ok()),
            // Linux PSI: share of the last 10 s some task waited for memory.
            ["psi", avg] => {
                load.pressure = avg.parse::<f64>().ok().map(|p| match p {
                    p if p >= 40.0 => Pressure::Critical,
                    p if p >= 10.0 => Pressure::Warn,
                    _ => Pressure::Normal,
                })
            }
            // macOS kern.memorystatus_vm_pressure_level.
            ["pressure", level] => {
                load.pressure = match *level {
                    "1" => Some(Pressure::Normal),
                    "2" => Some(Pressure::Warn),
                    "4" => Some(Pressure::Critical),
                    _ => None,
                }
            }
            ["load", l, c] => {
                load.load = l.parse().context("load")?;
                load.cores = c.parse().context("cores")?;
            }
            _ => {}
        }
    }
    if load.mem_total == 0 {
        bail!("no readings");
    }
    Ok(load)
}

fn agents(m: &Machine) -> Option<Agents> {
    let mut cmd = herdr();
    if m.target.is_some() {
        cmd.args(["--machine", &m.label]);
    }
    let out = cmd.args(["agent", "list"]).output().ok()?;
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let mut a = Agents::default();
    for agent in v["result"]["agents"].as_array()? {
        match agent["agent_status"].as_str() {
            Some("working") => a.working += 1,
            Some("blocked") => a.blocked += 1,
            Some("done") => a.done += 1,
            _ => a.idle += 1,
        }
    }
    Some(a)
}

pub fn probe(m: &Machine) -> Status {
    let load = shell::run(m.target.as_deref(), PROBE, &[]).and_then(|out| parse_load(&out));
    let agents = load.is_ok().then(|| agents(m)).flatten();
    Status { load, agents }
}

/// The last samples of one machine, for the graphs and the network rate.
#[derive(Default)]
pub struct History {
    pub cpu: VecDeque<Option<f64>>,
    pub mem: VecDeque<Option<f64>>,
    /// Bytes per second received and sent.
    pub rx: VecDeque<Option<f64>>,
    pub tx: VecDeque<Option<f64>>,
    last_net: Option<(Instant, u64, u64)>,
}

fn push(q: &mut VecDeque<Option<f64>>, v: Option<f64>) {
    if q.len() == HISTORY {
        q.pop_front();
    }
    q.push_back(v);
}

impl History {
    /// Every sample adds one entry to every series, so the graphs stay in
    /// step; a failed sample also drops the counters a rate needs.
    pub fn record(&mut self, load: Option<&Load>, at: Instant) {
        let Some(l) = load else {
            self.last_net = None;
            for q in [&mut self.cpu, &mut self.mem, &mut self.rx, &mut self.tx] {
                push(q, None);
            }
            return;
        };
        push(&mut self.cpu, Some(l.cpu));
        push(
            &mut self.mem,
            Some(l.mem_used as f64 / l.mem_total as f64 * 100.0),
        );
        let rate = match (self.last_net, l.net) {
            (Some((t0, rx0, tx0)), Some((rx, tx))) if rx >= rx0 && tx >= tx0 => {
                let secs = at.duration_since(t0).as_secs_f64();
                (secs > 0.0).then(|| ((rx - rx0) as f64 / secs, (tx - tx0) as f64 / secs))
            }
            _ => None,
        };
        push(&mut self.rx, rate.map(|r| r.0));
        push(&mut self.tx, rate.map(|r| r.1));
        self.last_net = l.net.map(|(rx, tx)| (at, rx, tx));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn probe_runs_here() {
        let l = parse_load(&shell::run(None, PROBE, &[]).unwrap()).unwrap();
        assert!(l.mem_used > 0 && l.mem_used < l.mem_total);
        assert!((0.0..=100.0).contains(&l.cpu) && l.cores > 0);
        assert!(!l.os.is_empty());
    }

    #[test]
    fn parses_every_reading() {
        let l = parse_load(
            "os Darwin\ncpu 12.5\nmem 100 400\npressure 2\nswap 5 10\ndisk 30 70\nnet 1000 2000\nload 1.5 8\n",
        )
        .unwrap();
        assert_eq!(l.os, "darwin");
        assert_eq!(l.pressure, Some(Pressure::Warn));
        assert_eq!((l.swap_used, l.swap_total, l.disk_free), (5, 10, 70));
        assert_eq!(l.net, Some((1000, 2000)));
        assert_eq!(
            parse_load("psi 55.2\nmem 1 2\n").unwrap().pressure,
            Some(Pressure::Critical)
        );
    }

    #[test]
    fn network_rate_needs_two_good_samples() {
        let t = Instant::now();
        let l = |rx, tx| Load {
            mem_total: 1,
            net: Some((rx, tx)),
            ..Load::default()
        };
        let mut h = History::default();
        h.record(Some(&l(1000, 100)), t);
        h.record(Some(&l(3000, 300)), t + Duration::from_secs(2));
        h.record(None, t + Duration::from_secs(4));
        h.record(Some(&l(9000, 900)), t + Duration::from_secs(6));
        h.record(Some(&l(10, 10)), t + Duration::from_secs(8));
        assert_eq!(
            Vec::from(h.rx.clone()),
            [None, Some(1000.0), None, None, None]
        );
        assert_eq!(h.tx[1], Some(100.0));
        assert_eq!(h.cpu.len(), 5);
    }
}
