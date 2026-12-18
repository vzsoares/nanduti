//! The resource monitor: machine CPU, memory and swap, and the agents' share.
//! It samples only while it is on screen.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use nanduti_core::usage::{self, Busy, Cpu, Disk, Memory, Pressure};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::model::Snapshot;

/// The second sample comes soon, so CPU shows without a long wait.
const FIRST: Duration = Duration::from_millis(700);
const EVERY: Duration = Duration::from_secs(2);
const TOP: usize = 8;
const DISK_EVERY: Duration = Duration::from_secs(30);
/// Free disk below this is highlighted.
const DISK_LOW: u64 = 10 << 30;

/// One reading of the machine and of each agent process tree.
pub struct Sample {
    pub at: Instant,
    pub cpu: Cpu,
    pub mem: Memory,
    pub load: [f64; 3],
    /// Session id to (CPU nanoseconds, RSS bytes), from `tui.stats`.
    pub procs: HashMap<String, (u64, u64)>,
}

pub struct Agent {
    pub id: String,
    /// Percent of one core.
    pub cpu: Option<f64>,
    pub rss: u64,
}

#[derive(Default)]
pub struct Monitor {
    last: Option<Sample>,
    pub samples: u64,
    /// None until two samples exist.
    pub cpu: Option<Busy>,
    pub cores: Vec<Busy>,
    pub agents: Vec<Agent>,
    /// Free space of the volume holding the home directory.
    pub disk: Option<Disk>,
    disk_at: Option<Instant>,
}

impl Monitor {
    /// Whether a sample is due; never while the monitor is hidden.
    pub fn due(&self, visible: bool, now: Instant) -> bool {
        if !visible {
            return false;
        }
        let wait = if self.samples < 2 { FIRST } else { EVERY };
        self.last
            .as_ref()
            .is_none_or(|l| now.saturating_duration_since(l.at) >= wait)
    }

    /// Disk space changes slowly: read it on open, then every 30 s.
    pub fn disk_due(&self, now: Instant) -> bool {
        self.disk_at
            .is_none_or(|t| now.saturating_duration_since(t) >= DISK_EVERY)
    }

    pub fn record_disk(&mut self, d: Option<Disk>, now: Instant) {
        self.disk = d;
        self.disk_at = Some(now);
    }

    pub fn record(&mut self, s: Sample) {
        self.samples += 1;
        let prev = self.last.take();
        let wall = prev.as_ref().map_or(0, |p| {
            u64::try_from(s.at.saturating_duration_since(p.at).as_nanos()).unwrap_or(0)
        });
        if let Some(p) = &prev {
            self.cpu = Some(usage::busy(&p.cpu.total, &s.cpu.total));
            self.cores = if p.cpu.cores.len() == s.cpu.cores.len() {
                p.cpu
                    .cores
                    .iter()
                    .zip(&s.cpu.cores)
                    .map(|(a, b)| usage::busy(a, b))
                    .collect()
            } else {
                Vec::new()
            };
        }
        let mut agents: Vec<Agent> = s
            .procs
            .iter()
            .map(|(id, &(ns, rss))| {
                let before = prev.as_ref().and_then(|p| p.procs.get(id)).map(|v| v.0);
                Agent {
                    id: id.clone(),
                    cpu: before
                        .filter(|_| wall > 0)
                        .map(|b| ratio(ns.saturating_sub(b), wall) * 100.0),
                    rss,
                }
            })
            .collect();
        agents.sort_by(|a, b| {
            b.cpu
                .unwrap_or(0.0)
                .total_cmp(&a.cpu.unwrap_or(0.0))
                .then(b.rss.cmp(&a.rss))
                .then(a.id.cmp(&b.id))
        });
        self.agents = agents;
        self.last = Some(s);
    }

    /// The agents' CPU as a percent of the whole machine.
    pub fn agents_cpu(&self, cpus: usize) -> Option<f64> {
        if self.cpu.is_none() || cpus == 0 {
            return None;
        }
        let sum: f64 = self.agents.iter().filter_map(|a| a.cpu).sum();
        Some(sum / f64::from(u32::try_from(cpus).unwrap_or(u32::MAX)))
    }

    pub fn lines(&self, snap: &Snapshot, width: u16) -> Vec<Line<'static>> {
        let dim = Style::default().fg(Color::DarkGray);
        let head = Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD);
        let Some(last) = &self.last else {
            return vec![Line::styled(" sampling…", dim)];
        };
        let cpus = last.cpu.cores.len().max(1);
        let mut out = Vec::new();
        let load = format!(
            "load {:.2} {:.2} {:.2} / {cpus}",
            last.load[0], last.load[1], last.load[2]
        );
        out.push(match self.cpu {
            Some(c) => Line::from(vec![
                Span::styled(" cpu     ", head),
                Span::styled(bar(c.total() / 100.0, 16), level(c.total() / 100.0)),
                Span::raw(format!(" {:>3.0}%", c.total())),
                Span::styled(format!("  user {:.0}% · sys {:.0}% · {load}", c.user, c.system), dim),
            ]),
            None => Line::from(vec![
                Span::styled(" cpu     ", head),
                Span::styled(format!("measuring… · {load}"), dim),
            ]),
        });
        out.extend(core_lines(&self.cores, width));
        let m = &last.mem;
        let frac = ratio(m.used, m.total);
        let mut mem = vec![
            Span::styled(" memory  ", head),
            Span::styled(bar(frac, 16), level(frac)),
            Span::raw(format!(" {} / {}", bytes(m.used), bytes(m.total))),
        ];
        if let Some(p) = m.pressure {
            let (text, color) = match p {
                Pressure::Normal => ("normal".to_string(), Color::Green),
                Pressure::Warning => ("warning".to_string(), Color::Yellow),
                Pressure::Critical => ("critical".to_string(), Color::Red),
                Pressure::Stall(v) => (format!("{v:.1}% stalled"), level(v / 25.0).fg.unwrap_or(Color::Gray)),
            };
            mem.push(Span::styled("  pressure ", dim));
            mem.push(Span::styled(text, Style::default().fg(color)));
        }
        out.push(Line::from(mem));
        let mut parts = vec![format!("app {}", bytes(m.app))];
        if m.wired > 0 {
            parts.push(format!("wired {}", bytes(m.wired)));
        }
        if m.compressed > 0 {
            parts.push(format!("compressed {}", bytes(m.compressed)));
        }
        parts.push(format!("cached {}", bytes(m.cached)));
        parts.push(format!("free {}", bytes(m.free)));
        out.push(Line::styled(format!("         {}", parts.join(" · ")), dim));
        let sfrac = ratio(m.swap_used, m.swap_total);
        out.push(Line::from(vec![
            Span::styled(" swap    ", head),
            Span::styled(bar(sfrac, 16), level(sfrac)),
            Span::raw(format!(" {} / {}", bytes(m.swap_used), bytes(m.swap_total))),
        ]));
        if let Some(d) = self.disk {
            out.push(disk_line(&d, head, dim));
        }
        let rss: u64 = self.agents.iter().map(|a| a.rss).sum();
        let cpu = self
            .agents_cpu(cpus)
            .map_or_else(|| "cpu …".to_string(), |v| format!("cpu {v:.1}% of the machine"));
        out.push(Line::raw(""));
        out.push(Line::from(vec![
            Span::styled(" agents  ", head),
            Span::raw(format!(
                "{cpu} · ram {} ({:.1}%) · {} running",
                bytes(rss),
                ratio(rss, m.total) * 100.0,
                self.agents.len()
            )),
        ]));
        for a in self.agents.iter().take(TOP) {
            let name = snap.session(&a.id).map_or(a.id.as_str(), |s| s.name.as_str());
            let name: String = name.chars().take(32).collect();
            let cpu = a.cpu.map_or_else(|| "   …".to_string(), |v| format!("{v:>3.0}%"));
            out.push(Line::styled(format!("   {name:<32} {cpu}  {:>7}", bytes(a.rss)), dim));
        }
        if self.agents.len() > TOP {
            out.push(Line::styled(format!("   … {} more", self.agents.len() - TOP), dim));
        }
        out
    }
}

fn disk_line(d: &Disk, head: Style, dim: Style) -> Line<'static> {
    let used = ratio(d.total.saturating_sub(d.free), d.total);
    let free = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
    let low = d.free < DISK_LOW;
    Line::from(vec![
        Span::styled(" disk    ", head),
        Span::styled(bar(used, 16), if low { free } else { level(used) }),
        Span::styled(
            format!(" {} free", bytes(d.free)),
            if low { free } else { Style::default() },
        ),
        Span::styled(format!(" of {}", bytes(d.total)), dim),
        Span::styled(if low { "  low" } else { "" }, free),
    ])
}

/// Per-core bars, four to a row; one glyph per core when the bars do not fit.
fn core_lines(cores: &[Busy], width: u16) -> Vec<Line<'static>> {
    const CELL: usize = 16;
    if cores.is_empty() {
        return Vec::new();
    }
    let per_row = ((usize::from(width).saturating_sub(9)) / CELL).clamp(1, 4);
    let dim = Style::default().fg(Color::DarkGray);
    if cores.len().div_ceil(per_row) > 4 {
        let spans: Vec<Span> = std::iter::once(Span::styled(" cores   ", dim))
            .chain(
                cores
                    .iter()
                    .map(|c| Span::styled(glyph(c.total() / 100.0), level(c.total() / 100.0))),
            )
            .collect();
        return vec![Line::from(spans)];
    }
    cores
        .chunks(per_row)
        .enumerate()
        .map(|(row, chunk)| {
            let mut spans = vec![Span::styled(if row == 0 { " cores   " } else { "         " }, dim)];
            for (i, c) in chunk.iter().enumerate() {
                let n = row * per_row + i;
                let f = c.total() / 100.0;
                spans.push(Span::styled(format!("{n:>2} "), dim));
                spans.push(Span::styled(bar(f, 6), level(f)));
                spans.push(Span::styled(format!(" {:>3.0}%  ", c.total()), dim));
            }
            Line::from(spans)
        })
        .collect()
}

fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    to_f64(part) / to_f64(whole)
}

fn to_f64(v: u64) -> f64 {
    let hi = u32::try_from(v >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(v & 0xffff_ffff).unwrap_or(0);
    f64::from(hi) * 4_294_967_296.0 + f64::from(lo)
}

/// `frac * n` rounded, with `frac` clamped to 0..=1 and NaN read as 0.
fn round_to(frac: f64, n: usize) -> usize {
    let frac = if frac.is_finite() { frac.clamp(0.0, 1.0) } else { 0.0 };
    let f = |v: usize| to_f64(u64::try_from(v).unwrap_or(u64::MAX));
    (0..=n).rev().find(|s| f(*s) <= frac * f(n) + 0.5).unwrap_or(0)
}

fn level(frac: f64) -> Style {
    Style::default().fg(if frac >= 0.85 {
        Color::Red
    } else if frac >= 0.6 {
        Color::Yellow
    } else {
        Color::Green
    })
}

/// Eighths of a cell, so `width` cells show `width * 8` steps.
pub fn bar(frac: f64, width: usize) -> String {
    const PARTS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let steps = round_to(frac, width * 8);
    let full = steps / 8;
    let mut s = "█".repeat(full);
    if full < width {
        s.push_str(PARTS[steps % 8]);
        let used = full + usize::from(steps % 8 > 0);
        s.push_str(&"·".repeat(width - used));
    }
    s
}

fn glyph(frac: f64) -> &'static str {
    const G: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
    let i = round_to(frac, 7);
    G[i]
}

/// Bytes in binary units: `512K`, `410M`, `11.2G`.
pub fn bytes(v: u64) -> String {
    const K: u64 = 1 << 10;
    const M: u64 = 1 << 20;
    const G: u64 = 1 << 30;
    if v >= G {
        format!("{:.1}G", ratio(v, G))
    } else if v >= M {
        format!("{:.0}M", ratio(v, M))
    } else {
        format!("{:.0}K", ratio(v, K))
    }
}

/// Session id to (CPU ns, RSS) from a `tui.stats` reply.
pub fn procs(stats: &Value) -> HashMap<String, (u64, u64)> {
    stats["procs"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(id, p)| {
                    (
                        id.clone(),
                        (p["cpu_ns"].as_u64().unwrap_or(0), p["rss"].as_u64().unwrap_or(0)),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanduti_core::usage::Ticks;
    use serde_json::json;

    fn ticks(busy_user: u64, busy_sys: u64, idle: u64) -> Ticks {
        Ticks {
            user: busy_user,
            nice: 0,
            system: busy_sys,
            idle,
        }
    }

    fn sample(at: Instant, t: Ticks, procs: &[(&str, u64, u64)]) -> Sample {
        Sample {
            at,
            cpu: Cpu {
                total: t,
                cores: vec![t],
            },
            mem: Memory {
                total: 16 << 30,
                used: 8 << 30,
                ..Memory::default()
            },
            load: [1.0, 2.0, 3.0],
            procs: procs
                .iter()
                .map(|(id, ns, rss)| ((*id).to_string(), (*ns, *rss)))
                .collect(),
        }
    }

    #[test]
    fn hidden_monitor_is_never_due() {
        let now = Instant::now();
        let mut m = Monitor::default();
        assert!(!m.due(false, now));
        assert!(m.due(true, now));
        m.record(sample(now, ticks(0, 0, 0), &[]));
        let later = now + Duration::from_secs(60);
        assert!(!m.due(false, later));
        assert!(m.due(true, later));
    }

    #[test]
    fn second_sample_comes_early_then_every_two_seconds() {
        let t0 = Instant::now();
        let mut m = Monitor::default();
        m.record(sample(t0, ticks(0, 0, 0), &[]));
        assert!(!m.due(true, t0 + Duration::from_millis(500)));
        assert!(m.due(true, t0 + FIRST));
        let t1 = t0 + FIRST;
        m.record(sample(t1, ticks(0, 0, 10), &[]));
        assert!(!m.due(true, t1 + Duration::from_secs(1)));
        assert!(m.due(true, t1 + EVERY));
    }

    #[test]
    fn deltas_give_machine_and_agent_shares() {
        let t0 = Instant::now();
        let mut m = Monitor::default();
        m.record(sample(
            t0,
            ticks(100, 50, 850),
            &[("a", 0, 100 << 20), ("b", 0, 50 << 20)],
        ));
        assert!(m.cpu.is_none());
        assert!(m.agents.iter().all(|a| a.cpu.is_none()));
        let t1 = t0 + Duration::from_secs(2);
        // a used 1 s of CPU in 2 s (50% of a core), b used 0.2 s (10%).
        m.record(sample(
            t1,
            ticks(130, 60, 910),
            &[
                ("a", 1_000_000_000, 100 << 20),
                ("b", 200_000_000, 50 << 20),
                ("c", 9, 1),
            ],
        ));
        let c = m.cpu.expect("cpu after two samples");
        assert!((c.user - 30.0).abs() < 1e-9 && (c.system - 10.0).abs() < 1e-9);
        assert_eq!(m.cores.len(), 1);
        assert_eq!(m.agents[0].id, "a");
        assert!((m.agents[0].cpu.unwrap_or(0.0) - 50.0).abs() < 1e-6);
        assert!((m.agents[1].cpu.unwrap_or(0.0) - 10.0).abs() < 1e-6);
        // c is new: no CPU yet, so it sorts last.
        assert_eq!(m.agents[2].id, "c");
        assert!(m.agents[2].cpu.is_none());
        let share = m.agents_cpu(4).unwrap_or(0.0);
        assert!((share - 15.0).abs() < 1e-6);
    }

    #[test]
    fn disk_is_read_on_open_then_every_thirty_seconds() {
        let t0 = Instant::now();
        let mut m = Monitor::default();
        assert!(m.disk_due(t0));
        m.record_disk(None, t0);
        assert!(!m.disk_due(t0 + Duration::from_secs(29)));
        assert!(m.disk_due(t0 + DISK_EVERY));
    }

    fn text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn low_disk_is_highlighted() {
        let ok = disk_line(
            &Disk {
                total: 500 << 30,
                free: 120 << 30,
            },
            Style::default(),
            Style::default(),
        );
        assert_eq!(text(&ok).trim_end(), " disk    ████████████▏··· 120.0G free of 500.0G");
        assert_ne!(ok.spans[2].style.fg, Some(Color::Red));
        let low = disk_line(
            &Disk {
                total: 500 << 30,
                free: 9 << 30,
            },
            Style::default(),
            Style::default(),
        );
        assert!(text(&low).ends_with("9.0G free of 500.0G  low"));
        assert_eq!(low.spans[2].style.fg, Some(Color::Red));
    }

    #[test]
    fn bars_and_bytes_format() {
        assert_eq!(bar(0.0, 4), "····");
        assert_eq!(bar(1.0, 4), "████");
        assert_eq!(bar(0.5, 4), "██··");
        assert_eq!(bar(0.5 + 1.0 / 32.0, 4), "██▏·");
        assert_eq!(bar(2.0, 2), "██");
        assert_eq!(bar(f64::NAN, 2), "··");
        assert_eq!(bar(-1.0, 2), "··");
        assert_eq!(bytes(512 << 10), "512K");
        assert_eq!(bytes(410 << 20), "410M");
        assert_eq!(bytes((11 << 30) + (1 << 29)), "11.5G");
        assert_eq!(bytes(0), "0K");
        assert_eq!(glyph(0.0), "▁");
        assert_eq!(glyph(1.0), "█");
    }

    #[test]
    fn procs_read_from_stats_reply() {
        let v = json!({ "procs": { "s1": { "cpu_ns": 5, "rss": 7 } } });
        assert_eq!(procs(&v).get("s1"), Some(&(5, 7)));
        assert!(procs(&Value::Null).is_empty());
    }

    #[test]
    fn lines_show_every_section() {
        let t0 = Instant::now();
        let mut m = Monitor::default();
        assert_eq!(m.lines(&Snapshot::default(), 80).len(), 1);
        m.record(sample(t0, ticks(0, 0, 0), &[("a", 0, 1 << 20)]));
        m.record(sample(t0 + EVERY, ticks(10, 10, 80), &[("a", 1, 1 << 20)]));
        m.record_disk(
            Some(Disk {
                total: 1 << 40,
                free: 1 << 39,
            }),
            t0,
        );
        let text: String = m
            .lines(&Snapshot::default(), 80)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>() + "\n")
            .collect();
        for want in [
            "cpu",
            "user 10% · sys 10%",
            "load 1.00 2.00 3.00",
            "cores",
            "memory",
            "swap",
            "agents",
            "8.0G / 16.0G",
            "512.0G free of 1024.0G",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
    }

    #[test]
    fn many_cores_fold_into_one_glyph_line() {
        let cores = vec![Busy::default(); 64];
        assert_eq!(core_lines(&cores, 80).len(), 1);
        assert_eq!(core_lines(&cores[..8], 80).len(), 2);
        assert!(core_lines(&[], 80).is_empty());
    }
}
