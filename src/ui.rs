//! Full-screen TUI, htop/nvtop style. Draws into a cell buffer and only rewrites changed rows.

use std::collections::VecDeque;
use std::io::{self, BufWriter, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::{Attribute, Color, Print, SetAttribute, SetBackgroundColor, SetForegroundColor};
use crossterm::{cursor, execute, queue, terminal};

use crate::fmt;
use crate::monitor::Monitor;
use crate::sys::Disk;

const LEFT: usize = 62;
const PANEL_H: usize = 8;
const RESCAN: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq)]
struct St {
    fg: Option<Color>,
    bg: Option<Color>,
    bold: bool,
    dim: bool,
    rev: bool,
}

impl St {
    const fn fg(c: Color) -> St {
        St { fg: Some(c), ..PLAIN }
    }
    const fn bold(self) -> St {
        St { bold: true, ..self }
    }
}

const PLAIN: St = St { fg: None, bg: None, bold: false, dim: false, rev: false };
const HDR: St = St { fg: Some(Color::Black), bg: Some(Color::Cyan), ..PLAIN };
const GREEN: St = St::fg(Color::Green);
const YELLOW: St = St::fg(Color::Yellow);
const RED: St = St::fg(Color::Red);
const CYAN: St = St::fg(Color::Cyan);
const MAGENTA: St = St::fg(Color::Magenta);
const BORDER: St = St::fg(Color::Blue);
const BOLD: St = PLAIN.bold();
const DIM: St = St { dim: true, ..PLAIN };

type Parts = Vec<(String, St)>;

fn p(s: impl Into<String>, st: St) -> (String, St) {
    (s.into(), st)
}

struct Screen {
    w: usize,
    h: usize,
    cells: Vec<(char, St)>,
    prev: Vec<(char, St)>,
}

impl Screen {
    /// Clears the buffer; returns true when the size changed (full repaint needed).
    fn reset(&mut self, w: usize, h: usize) -> bool {
        let changed = (w, h) != (self.w, self.h);
        if changed {
            (self.w, self.h) = (w, h);
            self.prev.clear();
        }
        self.cells = vec![(' ', PLAIN); w * h];
        changed
    }

    /// Writes `s` at (y, x), clipped to the screen and to `maxw` cells; returns the end column.
    fn put(&mut self, y: usize, x: usize, s: &str, st: St, maxw: Option<i64>) -> usize {
        if y >= self.h || x >= self.w {
            return x;
        }
        let room = self.w - x;
        let lim = maxw.map_or(room, |m| (m.max(0) as usize).min(room));
        let mut n = 0;
        for ch in s.chars().take(lim) {
            self.cells[y * self.w + x + n] = (if ch.is_control() { '?' } else { ch }, st);
            n += 1;
        }
        x + n
    }

    fn segs(&mut self, y: usize, mut x: usize, parts: &Parts, maxw: usize) -> usize {
        let end = x + maxw;
        for (text, st) in parts {
            if x >= end {
                break;
            }
            x = self.put(y, x, text, *st, Some((end - x) as i64));
        }
        x
    }

    fn flush(&mut self, out: &mut impl Write) -> io::Result<()> {
        let w = self.w;
        queue!(out, terminal::BeginSynchronizedUpdate)?;
        for y in 0..self.h {
            let row = &self.cells[y * w..(y + 1) * w];
            if self.prev.len() == self.cells.len() && self.prev[y * w..(y + 1) * w] == *row {
                continue;
            }
            queue!(out, cursor::MoveTo(0, y as u16))?;
            // never write the bottom-right cell: some terminals scroll when it is filled
            let end = if y + 1 == self.h { w.saturating_sub(1) } else { w };
            let mut cur: Option<St> = None;
            let mut run = String::new();
            for &(ch, st) in &row[..end] {
                if cur != Some(st) {
                    if !run.is_empty() {
                        queue!(out, Print(&run))?;
                        run.clear();
                    }
                    apply(out, st)?;
                    cur = Some(st);
                }
                run.push(ch);
            }
            queue!(out, Print(&run))?;
        }
        queue!(out, SetAttribute(Attribute::Reset), terminal::EndSynchronizedUpdate)?;
        out.flush()?;
        self.prev = self.cells.clone();
        Ok(())
    }
}

fn apply(out: &mut impl Write, st: St) -> io::Result<()> {
    queue!(
        out,
        SetAttribute(Attribute::Reset),
        SetForegroundColor(st.fg.unwrap_or(Color::Reset)),
        SetBackgroundColor(st.bg.unwrap_or(Color::Reset))
    )?;
    for (on, a) in [(st.bold, Attribute::Bold), (st.dim, Attribute::Dim), (st.rev, Attribute::Reverse)] {
        if on {
            queue!(out, SetAttribute(a))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- graphs

const DOTS: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];

/// Last `n` values of `q`, left-padded with `pad`.
fn tail<T: Copy>(q: &VecDeque<T>, n: usize, pad: T) -> Vec<T> {
    let skip = q.len().saturating_sub(n);
    let mut v = vec![pad; n - (q.len() - skip)];
    v.extend(q.iter().skip(skip).copied());
    v
}

fn render(cells: Vec<Vec<u8>>) -> Vec<String> {
    cells
        .into_iter()
        .map(|row| row.into_iter().map(|c| if c == 0 { ' ' } else { char::from_u32(0x2800 + c as u32).unwrap() }).collect())
        .collect()
}

fn bar_h(v: f64, vmax: f64, hmax: usize) -> usize {
    let h = ((v / vmax * hmax as f64).round().max(0.0) as usize).min(hmax);
    if v > 0.0 && h == 0 { hmax.min(1) } else { h }
}

/// Read graph growing up from the middle, write graph growing down.
fn braille_mirror(top: &VecDeque<f64>, bot: &VecDeque<f64>, width: usize, rows_top: usize, rows_bot: usize, vmax: f64) -> Vec<String> {
    let n = width * 2;
    let (top, bot) = (tail(top, n, 0.0), tail(bot, n, 0.0));
    let mut cells = vec![vec![0u8; width]; rows_top + rows_bot];
    let (ht, hb) = (rows_top * 4, rows_bot * 4);
    for i in 0..n {
        let (cx, sub) = (i / 2, i % 2);
        for k in 0..bar_h(top[i], vmax, ht) {
            let y = ht - 1 - k;
            cells[y / 4][cx] |= DOTS[sub][y % 4];
        }
        for k in 0..bar_h(bot[i], vmax, hb) {
            cells[rows_top + k / 4][cx] |= DOTS[sub][k % 4];
        }
    }
    render(cells)
}

fn braille_area(vals: &VecDeque<Option<f64>>, width: usize, rows: usize, lo: f64, hi: f64) -> Vec<String> {
    let n = width * 2;
    let mut cells = vec![vec![0u8; width]; rows];
    let hmax = rows * 4;
    for (i, v) in tail(vals, n, None).into_iter().enumerate() {
        let Some(v) = v else { continue };
        let (cx, sub) = (i / 2, i % 2);
        let h = (((v - lo) / (hi - lo) * hmax as f64).round() as i64).clamp(1, hmax as i64) as usize;
        for k in 0..h {
            let y = hmax - 1 - k;
            cells[y / 4][cx] |= DOTS[sub][y % 4];
        }
    }
    render(cells)
}

// ---------------------------------------------------------------- panels

fn temp_attr(d: &Disk, t: Option<f64>) -> St {
    match t {
        None => DIM,
        Some(t) if t < d.warn => GREEN,
        Some(t) if t < d.crit => YELLOW,
        Some(_) => RED.bold(),
    }
}

fn util_attr(u: f64) -> St {
    if u < 60.0 {
        GREEN
    } else if u < 90.0 {
        YELLOW
    } else {
        RED
    }
}

fn bar(frac: f64, width: usize, st: St) -> Parts {
    let n = (frac.clamp(0.0, 1.0) * width as f64).round() as usize;
    vec![p("[", BOLD), p("█".repeat(n), st), p("·".repeat(width - n), DIM), p("]", BOLD)]
}

fn rows_for(d: &Disk) -> Vec<Parts> {
    let bw = 20;
    let temp = match d.temp {
        Some(t) => {
            let st = temp_attr(d, Some(t));
            let mut r = vec![p("TEMP  ", CYAN), p(format!("{t:>5.1}°C "), st.bold())];
            r.extend(bar((t - 20.0) / (d.crit - 20.0), bw, st));
            r.push(p(format!(" warn {:.0} crit {:.0}", d.warn, d.crit), DIM));
            if d.temp_src() == "smart" {
                r.push(p("  smart", DIM));
            }
            r
        }
        None => vec![p("TEMP  ", CYAN), p("   --   ", DIM), p(d.temp_note(), YELLOW)],
    };

    let l = &d.link;
    let mut link = vec![p("LINK  ", CYAN), p(l.label(), BOLD)];
    if !l.extra.is_empty() {
        link.push(p(format!(" · {}", l.extra), PLAIN));
    }
    if let Some(bw) = l.bw {
        link.push(p(format!(" · ~{}", fmt::rate(bw)), DIM));
    }
    if let Some(why) = &l.degraded {
        link.push(p(format!("  ▼ {why}"), YELLOW.bold()));
    }

    let io = |label: &str, bps: f64, iops: f64, peak: f64, st: St| {
        let mut r = vec![
            p(label, CYAN),
            p(format!("{:>11}", fmt::rate(bps)), st.bold()),
            p(format!(" {:>6} IOPS", fmt::count(iops)), PLAIN),
            p(format!("  peak {}", fmt::rate(peak)), DIM),
        ];
        if let Some(bw) = l.bw.filter(|_| bps > 0.0) {
            r.push(p(format!("  {:3.0}% of link", bps / bw * 100.0), DIM));
        }
        r
    };

    let mut util = vec![p("BUSY  ", CYAN), p(format!("{:5.1}% ", d.util), util_attr(d.util).bold())];
    util.extend(bar(d.util / 100.0, bw, util_attr(d.util)));
    util.push(p(format!(" lat {:6.2} ms  qd {:5.2}", d.lat, d.qd), PLAIN));

    let mut tot = vec![
        p("TOTAL ", CYAN),
        p(format!("R {}", fmt::bytes(d.tot_r)), GREEN),
        p("  ", PLAIN),
        p(format!("W {}", fmt::bytes(d.tot_w)), MAGENTA),
        p("  since boot", DIM),
    ];
    if !d.serial.is_empty() {
        tot.push(p(format!("  s/n {}", d.serial), DIM));
    }
    vec![
        temp,
        link,
        io("READ  ", d.r_bps, d.r_iops, d.peak_r, GREEN),
        io("WRITE ", d.w_bps, d.w_iops, d.peak_w, MAGENTA),
        util,
        tot,
    ]
}

fn clock() -> String {
    // SAFETY: plain libc calls on locals.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

/// Bottom-line notice when smartctl can't be used.
fn smart_banner(mon: &Monitor) -> Option<(String, St)> {
    let need = mon.needs_smart();
    let Some((reason, hint)) = mon.smart.unavailable() else {
        let (reason, hint) = mon.smart.degraded().filter(|_| !need.is_empty())?;
        return Some((format!(" ! {reason} — fix: {hint}"), YELLOW));
    };
    Some(if need.is_empty() {
        (format!(" {reason} (not needed now: every disk has a hwmon sensor)"), DIM)
    } else {
        (format!(" ! {reason}: no temperature for {} — {hint}", need.join(", ")), YELLOW.bold())
    })
}

struct Ui {
    scr: Screen,
    interval: f64,
    compact: bool,
    graph_io: bool,
    scroll: usize,
}

impl Ui {
    fn draw_panel(&mut self, y: usize, d: &Disk, w: usize) {
        let inner = w - 2;
        let gw = inner as i64 - LEFT as i64 - 3;
        let show_graph = gw >= 16;
        let gw = gw.max(1) as usize;
        let left_w = if show_graph { LEFT - 1 } else { inner.saturating_sub(2) };

        // graph data / scale
        let ncols = gw * 2;
        let (mut vmax, mut tlo, mut thi) = (1.0, 0.0, 1.0);
        let scale = if self.graph_io {
            let m = tail(&d.h_r, ncols, 0.0).into_iter().chain(tail(&d.h_w, ncols, 0.0)).fold(1e6, f64::max);
            vmax = fmt::nice_ceil(m);
            format!(" R▲ W▼ {} ", fmt::rate(vmax))
        } else {
            let ts: Vec<f64> = tail(&d.h_t, ncols, None).into_iter().flatten().collect();
            tlo = ts.iter().copied().fold(25.0, f64::min) - 5.0;
            thi = ts.iter().copied().fold(d.crit, f64::max) + 2.0;
            format!(" temp {tlo:.0}–{thi:.0}°C ")
        };

        // top border
        let (s, wi) = (&mut self.scr, w as i64);
        s.put(y, 0, "┌─", BORDER, None);
        let mut x = s.put(y, 2, &format!(" {} ", d.name), St { rev: true, ..BOLD }, None);
        x = s.put(y, x, " ", BORDER, None);
        x = s.put(y, x, &d.model, BOLD, Some(wi - x as i64 - 30));
        x = s.put(y, x, &format!("  {} · {} ", d.kind.label(), fmt::size(d.size)), CYAN, Some(wi - x as i64 - 2));
        let tail_s = if show_graph { scale.as_str() } else { "" };
        let fill = wi - 1 - x as i64 - tail_s.chars().count() as i64;
        x = s.put(y, x, &"─".repeat(fill.max(0) as usize), BORDER, None);
        s.put(y, x, tail_s, DIM, None);
        s.put(y, w - 1, "┐", BORDER, None);

        let rows = rows_for(d);
        let n = rows.len();
        let (g, gattr): (Vec<String>, Vec<St>) = if !show_graph {
            (vec![], vec![])
        } else if self.graph_io {
            let g = braille_mirror(&d.h_r, &d.h_w, gw, n / 2, n - n / 2, vmax);
            (g, [vec![GREEN; n / 2], vec![MAGENTA; n - n / 2]].concat())
        } else {
            let g = braille_area(&d.h_t, gw, n, tlo, thi);
            (g, (0..n).map(|i| temp_attr(d, Some(thi - (thi - tlo) * (i as f64 + 0.5) / n as f64))).collect())
        };
        for (i, parts) in rows.iter().enumerate() {
            let yy = y + 1 + i;
            s.put(yy, 0, "│", BORDER, None);
            s.segs(yy, 2, parts, left_w);
            if show_graph {
                let gx = 2 + LEFT;
                s.put(yy, gx, "│", BORDER, None);
                s.put(yy, gx + 1, &g[i], gattr[i], None);
            }
            s.put(yy, w - 1, "│", BORDER, None);
        }
        s.put(y + n + 1, 0, &format!("└{}┘", "─".repeat(inner)), BORDER, None);
    }

    fn draw_compact(&mut self, y0: usize, disks: &[Disk], w: usize, bottom: usize) {
        let hdr = format!(
            " {:<9}{:<5}{:<24}{:<30}{:>7}{:>12}{:>12}{:>7}",
            "DISK", "TYPE", "MODEL", "LINK", "TEMP", "READ", "WRITE", "BUSY"
        );
        let s = &mut self.scr;
        s.put(y0, 0, &format!("{hdr:<w$}"), HDR, None);
        for (y, d) in (y0 + 1..).zip(disks.iter().skip(self.scroll)) {
            if y >= bottom {
                break;
            }
            let l = &d.link;
            let mut lt = l.label();
            if let Some(first) = l.extra.split(" · ").next().filter(|e| !e.is_empty()) {
                lt = format!("{lt} {first}");
            }
            let lt: String = lt.chars().take(29).collect();
            let model: String = d.model.chars().take(23).collect();
            let t = d.temp.map_or("--".to_string(), |t| format!("{t:.0}°C"));
            let mut x = s.put(y, 0, &format!(" {:<9}", d.name), BOLD, None);
            x = s.put(y, x, &format!("{:<5}", d.kind.label()), CYAN, None);
            x = s.put(y, x, &format!("{model:<24}"), PLAIN, None);
            x = s.put(y, x, &format!("{lt:<30}"), if l.degraded.is_some() { YELLOW } else { PLAIN }, None);
            x = s.put(y, x, &format!("{t:>7}"), temp_attr(d, d.temp).bold(), None);
            x = s.put(y, x, &format!("{:>12}", fmt::rate(d.r_bps)), GREEN, None);
            x = s.put(y, x, &format!("{:>12}", fmt::rate(d.w_bps)), MAGENTA, None);
            s.put(y, x, &format!("{:6.1}%", d.util), util_attr(d.util), None);
        }
    }

    fn draw(&mut self, mon: &Monitor) {
        let (w, h) = (self.scr.w, self.scr.h);
        if w < 20 || h < 4 {
            self.scr.put(0, 0, "terminal too small", YELLOW, None);
            return;
        }
        let disks = &mon.disks;
        self.scroll = self.scroll.min(disks.len().saturating_sub(1));

        let temps: Vec<f64> = disks.iter().filter_map(|d| d.temp).collect();
        let mut title = format!(" disktop  {} disks  interval {}s", disks.len(), self.interval);
        if let Some(t) = temps.iter().copied().reduce(f64::max) {
            title += &format!("  hottest {t:.0}°C");
        }
        let tr: f64 = disks.iter().map(|d| d.r_bps).sum();
        let tw: f64 = disks.iter().map(|d| d.w_bps).sum();
        let right = format!("R {}  W {}  {} ", fmt::rate(tr), fmt::rate(tw), clock());
        let tlen = title.chars().count();
        self.scr.put(0, 0, &format!("{title:<w$}"), HDR.bold(), None);
        self.scr.put(0, (tlen + 1).max(w.saturating_sub(right.chars().count())), &right, HDR.bold(), None);

        let banner = smart_banner(mon);
        let bottom = h - 1 - banner.is_some() as usize;
        if disks.is_empty() {
            self.scr.put(2, 2, "no physical disks found", YELLOW, None);
        } else if self.compact || w < 50 {
            self.draw_compact(1, disks, w, bottom);
        } else {
            let mut y = 1;
            for d in disks.iter().skip(self.scroll) {
                if y + PANEL_H > bottom {
                    break;
                }
                self.draw_panel(y, d, w);
                y += PANEL_H;
            }
            let hidden = disks.len().saturating_sub(self.scroll + (y - 1) / PANEL_H);
            if (self.scroll > 0 || hidden > 0) && y < bottom {
                let msg = format!("↑↓ scroll  ({} above, {hidden} below)", self.scroll);
                self.scr.put(y, 2, &msg, DIM, None);
            }
        }
        if let Some((msg, st)) = banner {
            self.scr.put(bottom, 0, &msg, st, None);
        }

        let graph = if self.graph_io { "IO/Temp graph" } else { "Temp/IO graph" };
        let keys = [("q", "Quit"), ("+-", "Interval"), ("g", graph), ("c", "Compact"), ("↑↓", "Scroll"), ("s", "SMART now")];
        let mut x = 0;
        for (k, label) in keys {
            x = self.scr.put(h - 1, x, k, BOLD, None);
            x = self.scr.put(h - 1, x, &format!("{label} "), HDR, None);
            x = self.scr.put(h - 1, x, " ", PLAIN, None);
        }
    }

    /// Returns true to quit.
    fn key(&mut self, k: KeyEvent, mon: &Monitor) -> bool {
        match k.code {
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return true,
            KeyCode::Char('q' | 'Q') | KeyCode::Esc => return true,
            KeyCode::Char('+' | '=') => {
                let step = if self.interval >= 1.0 { 0.5 } else { 0.25 };
                self.interval = (self.interval + step).min(10.0);
            }
            KeyCode::Char('-' | '_') => {
                let step = if self.interval > 1.0 { 0.5 } else { 0.25 };
                self.interval = (self.interval - step).max(0.25);
            }
            KeyCode::Char('g') => self.graph_io = !self.graph_io,
            KeyCode::Char('c') => self.compact = !self.compact,
            KeyCode::Char('s') => mon.wake_smart(),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown => self.scroll += 1,
            KeyCode::Up | KeyCode::Char('k') | KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(1),
            _ => {}
        }
        false
    }

    fn main_loop(&mut self, mon: &mut Monitor, out: &mut impl Write) -> io::Result<()> {
        let mut next_sample = Instant::now();
        let mut next_scan = Instant::now() + RESCAN;
        let mut dirty = true;
        while !QUIT.load(Ordering::Relaxed) {
            let now = Instant::now();
            if now >= next_scan {
                mon.rescan();
                next_scan = now + RESCAN;
            }
            if now >= next_sample {
                mon.sample();
                next_sample = now + Duration::from_secs_f64(self.interval);
                dirty = true;
            }
            if dirty {
                let (w, h) = terminal::size()?;
                if self.scr.reset(w as usize, h as usize) {
                    queue!(out, SetAttribute(Attribute::Reset), terminal::Clear(terminal::ClearType::All))?;
                }
                self.draw(mon);
                self.scr.flush(out)?;
                dirty = false;
            }
            let wait = next_sample.saturating_duration_since(Instant::now()).min(Duration::from_millis(100));
            let ready = match event::poll(wait) {
                Ok(r) => r,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => false,
                Err(e) => return Err(e),
            };
            if !ready {
                continue;
            }
            match event::read()? {
                Event::Resize(..) => dirty = true,
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    dirty = true;
                    if self.key(k, mon) {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

static QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    QUIT.store(true, Ordering::Relaxed);
}

fn restore() {
    let _ = execute!(io::stdout(), SetAttribute(Attribute::Reset), cursor::Show, terminal::LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
}

pub fn run(mon: &mut Monitor, interval: f64, compact: bool) -> io::Result<()> {
    // leave the terminal usable on SIGTERM/SIGHUP and on any panic
    unsafe {
        for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            libc::signal(sig, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        default_hook(info);
        std::process::exit(101);
    }));

    let mut out = BufWriter::new(io::stdout());
    terminal::enable_raw_mode()?;
    execute!(out, terminal::EnterAlternateScreen, cursor::Hide)?;
    let mut ui = Ui {
        scr: Screen { w: 0, h: 0, cells: Vec::new(), prev: Vec::new() },
        interval,
        compact,
        graph_io: true,
        scroll: 0,
    };
    let res = ui.main_loop(mon, &mut out);
    drop(out);
    restore();
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphs_fit() {
        let q: VecDeque<f64> = (0..50).map(|i| i as f64 * 1e5).collect();
        let g = braille_mirror(&q, &q, 10, 3, 3, 5e6);
        assert_eq!(g.len(), 6);
        assert!(g.iter().all(|r| r.chars().count() == 10));
        let t: VecDeque<Option<f64>> = [None, Some(10.0), Some(99.0)].into();
        let g = braille_area(&t, 4, 6, 20.0, 60.0);
        assert!(g.iter().all(|r| r.chars().count() == 4));
    }

    #[test]
    fn put_clips() {
        let mut s = Screen { w: 0, h: 0, cells: vec![], prev: vec![] };
        s.reset(5, 1);
        assert_eq!(s.put(0, 3, "abcdef", PLAIN, None), 5);
        assert_eq!(s.put(0, 0, "abc", PLAIN, Some(-4)), 0);
        assert_eq!(s.put(3, 0, "x", PLAIN, None), 0);
    }
}
