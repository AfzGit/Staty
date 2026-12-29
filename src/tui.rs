//! Staty bedside-monitor TUI: native ANSI/termios renderer (std + libc only).
//! Raw mode, alternate screen, poll(2) input; a cell grid painted with 24-bit SGR
//! colours (bold-only when NO_COLOR is set) and auto-ranged braille waveforms.
use std::collections::VecDeque;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use crate::model::{CoreStats, CpuStats, FilesystemStats, NetworkInterface, PowerStats, ProcessInfo, ProcessStats, Snapshot};
const TICK_MS: i32 = 250; const CAP: usize = 90; const MINSZ: (usize, usize) = (80, 24);
type Rgb = u32;
const fn rgb(r: u8, g: u8, b: u8) -> Rgb { ((r as Rgb) << 16) | ((g as Rgb) << 8) | b as Rgb }
const BG: Rgb = rgb(6, 10, 18); const P: Rgb = rgb(11, 18, 31); const BAR: Rgb = rgb(14, 30, 48); const BORDER: Rgb = rgb(48, 66, 90);
const TXT: Rgb = rgb(214, 225, 238); const BRIGHT: Rgb = rgb(246, 250, 255); const DIM: Rgb = rgb(118, 134, 156); const FAINT: Rgb = rgb(66, 82, 104);
const ECG: Rgb = rgb(64, 255, 150); const ECG_D: Rgb = rgb(32, 118, 78); const CYAN: Rgb = rgb(80, 214, 255); const CYAN_D: Rgb = rgb(28, 98, 130);
const AMBER: Rgb = rgb(255, 186, 72); const AMBER_D: Rgb = rgb(132, 92, 32); const RED: Rgb = rgb(255, 76, 88); const RED_D: Rgb = rgb(150, 52, 62);
const OK: Rgb = rgb(72, 226, 150); const WARN: Rgb = rgb(255, 200, 64); const CRIT: Rgb = rgb(255, 76, 88); const CRIT_BG: Rgb = rgb(146, 26, 38); const WARN_BG: Rgb = rgb(92, 66, 14);
const STOR: Rgb = rgb(126, 196, 255); const STOR_D: Rgb = rgb(42, 86, 124); const VIO: Rgb = rgb(190, 156, 255); const VIO_D: Rgb = rgb(84, 68, 128);
const TEAL: Rgb = rgb(110, 228, 208); const TEAL_D: Rgb = rgb(36, 100, 96); const PROC: Rgb = rgb(158, 200, 236); const PROC_D: Rgb = rgb(52, 82, 112); const NOTICE: Rgb = rgb(210, 196, 96);
const H_CPU: usize = 0; const H_MEM: usize = 1; const H_NET: usize = 2; const H_FS: usize = 3; const H_BAT: usize = 4;
#[derive(Clone, Copy, PartialEq, Eq)] struct St { fg: Rgb, bg: Rgb, b: bool }
const fn s(fg: Rgb) -> St { St { fg, bg: P, b: false } }
const fn sb(fg: Rgb) -> St { St { fg, bg: P, b: true } }
const fn g(fg: Rgb, bg: Rgb) -> St { St { fg, bg, b: false } }
const fn gb(fg: Rgb, bg: Rgb) -> St { St { fg, bg, b: true } }
#[derive(Clone, Copy)] struct Cell { ch: char, st: St }
struct Frame { w: usize, h: usize, c: Vec<Cell> }
impl Frame {
    fn new(w: usize, h: usize) -> Self { Frame { w, h, c: vec![Cell { ch: ' ', st: g(TXT, BG) }; w * h] } }
    fn set(&mut self, x: usize, y: usize, ch: char, st: St) { if x < self.w && y < self.h { self.c[y * self.w + x] = Cell { ch, st }; } }
    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, st: St) { for yy in y..(y + h).min(self.h) { for xx in x..(x + w).min(self.w) { let c = &mut self.c[yy * self.w + xx]; c.ch = ' '; c.st = st; } } }
    fn put(&mut self, x: usize, y: usize, maxw: usize, txt: &str, st: St) -> usize {
        let mut cx = x; for ch in txt.chars() { if cx >= x + maxw || cx >= self.w { break; } self.set(cx, y, if ch.is_control() { ' ' } else { ch }, st); cx += 1; }
        cx
    }
    #[cfg(test)] fn text(&self) -> String {
        (0..self.h).map(|y| { let mut t: String = (0..self.w).map(|x| self.c[y * self.w + x].ch).collect(); while t.ends_with(' ') { t.pop(); } t }).collect::<Vec<_>>().join("\n")
    }
}
fn sp(t: impl Into<String>, st: St) -> (String, St) { (t.into(), st) }
fn sw(spans: &[(String, St)]) -> usize { spans.iter().map(|(t, _)| t.chars().count()).sum() }
fn row(f: &mut Frame, x: usize, y: usize, maxw: usize, spans: &[(String, St)]) -> usize {
    let mut cx = x; let end = (x + maxw).min(f.w);
    for (t, st) in spans { for ch in t.chars() { if cx >= end { return cx; } f.set(cx, y, if ch.is_control() { ' ' } else { ch }, *st); cx += 1; } }
    cx
}
/// Cursor-addressed ANSI frame; `mono` emits bold only (no colour SGR at all).
fn emit(fr: &Frame, mono: bool) -> String {
    let mut out = String::with_capacity(fr.w * fr.h * 2); let mut cur: Option<(Rgb, Rgb, bool)> = None;
    for y in 0..fr.h { out.push_str(&format!("\x1b[{};1H", y + 1)); for x in 0..fr.w {
            let c = fr.c[y * fr.w + x]; let key = if mono { (0, 0, c.st.b) } else { (c.st.fg, c.st.bg, c.st.b) };
            if cur != Some(key) {
                out.push_str("\x1b[0"); if key.2 { out.push_str(";1"); }
                if !mono { out.push_str(&format!(";38;2;{};{};{};48;2;{};{};{}", (key.0 >> 16) & 255, (key.0 >> 8) & 255, key.0 & 255, (key.1 >> 16) & 255, (key.1 >> 8) & 255, key.1 & 255)); }
                out.push('m'); cur = Some(key);
            }
            out.push(c.ch);
        } }
    out.push_str("\x1b[0m"); out
}
fn write_out(t: &str) -> io::Result<()> { let mut o = io::stdout().lock(); o.write_all(t.as_bytes())?; o.flush() }

#[cfg(unix)]
static ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static ORIG: Mutex<Option<libc::termios>> = Mutex::new(None);
#[cfg(unix)]
fn restore_term() {
    if !ACTIVE.swap(false, Ordering::SeqCst) { return; }
    let _ = write_out("\x1b[0m\x1b[?25h\x1b[?1049l"); if let Ok(gd) = ORIG.lock() { if let Some(t) = *gd { unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &t) }; } }
}
#[cfg(unix)]
fn tty_size() -> (usize, usize) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0; let (mut w, mut h) = if ok { (ws.ws_col as usize, ws.ws_row as usize) } else { (0, 0) };
    if w == 0 { w = std::env::var("COLUMNS").ok().and_then(|v| v.parse().ok()).unwrap_or(80); }
    if h == 0 { h = std::env::var("LINES").ok().and_then(|v| v.parse().ok()).unwrap_or(24); }
    (w.max(1), h.max(1))
}
#[cfg(unix)]
struct Term;
#[cfg(unix)]
impl Term {
    fn enter() -> Result<Self, String> {
        if !io::stdout().is_terminal() || !io::stdin().is_terminal() { return Err("terminal monitor requires an interactive TTY (run `staty --tui` in a terminal)".into()); }
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut t) } != 0 { return Err(format!("failed to read terminal attributes: {}", io::Error::last_os_error())); }
        let orig = t;
        let mut raw = orig;
        unsafe {
            libc::cfmakeraw(&mut raw); raw.c_cc[libc::VMIN] = 0; raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(0, libc::TCSAFLUSH, &raw) != 0 { return Err(format!("failed to enable raw mode: {}", io::Error::last_os_error())); }
        }
        if let Ok(mut gd) = ORIG.lock() { *gd = Some(orig); }
        ACTIVE.store(true, Ordering::SeqCst);
        if let Err(e) = write_out("\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H") { restore_term(); return Err(format!("failed to enter alternate screen: {e}")); }
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| { restore_term(); prev(info); }));
        Ok(Term)
    }
    fn draw(&self, f: &Frame, mono: bool) -> Result<(), String> { write_out(&emit(f, mono)).map_err(|e| format!("terminal write failed: {e}")) }
    /// Poll up to `ms` for input; Ok(true) = quit (q/Q/Ctrl-C, lone Esc).
    fn key(&self, ms: i32) -> Result<bool, String> {
        let mut p = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        let rc = unsafe { libc::poll(&mut p, 1, ms) };
        if rc < 0 { let e = io::Error::last_os_error(); return if e.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(format!("terminal poll failed: {e}")) }; }
        if rc == 0 { return Ok(false); }
        if (p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 && (p.revents & libc::POLLIN) == 0 { return Ok(true); }
        let mut b = [0u8; 64]; let n = unsafe { libc::read(0, b.as_mut_ptr() as *mut libc::c_void, b.len()) };
        if n <= 0 { return Ok(false); }
        let b = &b[..n as usize]; if b.iter().any(|&c| c == b'q' || c == b'Q' || c == 0x03) { return Ok(true); }
        if b[0] == 0x1b && !(b.len() > 1 && (b[1] == b'[' || b[1] == b'O')) { return Ok(true); }
        Ok(false)
    }
}
#[cfg(unix)]
impl Drop for Term { fn drop(&mut self) { restore_term(); } }

#[cfg(windows)]
mod win_term {
    use super::*;
    use std::ffi::c_void;
    use std::time::{Duration, Instant};
    type Handle = *mut c_void;
    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
    const ENABLE_LINE_INPUT: u32 = 0x0002;
    const ENABLE_ECHO_INPUT: u32 = 0x0004;
    const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    #[repr(C)] struct Coord { x: i16, y: i16 }
    #[repr(C)] struct SmallRect { left: i16, top: i16, right: i16, bottom: i16 }
    #[repr(C)] struct Csbi { size: Coord, cursor: Coord, attrs: u16, window: SmallRect, max_window: Coord }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> Handle;
        fn GetConsoleMode(h: Handle, mode: *mut u32) -> i32;
        fn SetConsoleMode(h: Handle, mode: u32) -> i32;
        fn GetConsoleScreenBufferInfo(h: Handle, info: *mut Csbi) -> i32;
    }
    extern "C" { fn _kbhit() -> i32; fn _getch() -> i32; }
    #[derive(Clone, Copy)] struct Saved { in_mode: u32, out_mode: u32 }
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static ORIG: Mutex<Option<Saved>> = Mutex::new(None);
    pub(super) fn restore() {
        if !ACTIVE.swap(false, Ordering::SeqCst) { return; }
        let _ = write_out("\x1b[0m\x1b[?25h\x1b[?1049l");
        if let Ok(gd) = ORIG.lock() { if let Some(sv) = *gd { unsafe {
            SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), sv.in_mode);
            SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), sv.out_mode);
        } } }
    }
    pub(super) fn size() -> (usize, usize) {
        unsafe {
            let mut info: Csbi = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) != 0 {
                let w = (info.window.right - info.window.left + 1).max(1) as usize;
                let h = (info.window.bottom - info.window.top + 1).max(1) as usize;
                if w > 0 && h > 0 { return (w, h); }
            }
        }
        let w = std::env::var("COLUMNS").ok().and_then(|v| v.parse().ok()).unwrap_or(80);
        let h = std::env::var("LINES").ok().and_then(|v| v.parse().ok()).unwrap_or(24);
        (w.max(1), h.max(1))
    }
    pub(super) struct Term;
    impl Term {
        pub(super) fn enter() -> Result<Self, String> {
            if !io::stdout().is_terminal() || !io::stdin().is_terminal() { return Err("terminal monitor requires an interactive TTY (run `staty --tui` in a terminal)".into()); }
            unsafe {
                let hi = GetStdHandle(STD_INPUT_HANDLE); let ho = GetStdHandle(STD_OUTPUT_HANDLE);
                let (mut im, mut om) = (0u32, 0u32);
                if GetConsoleMode(hi, &mut im) == 0 || GetConsoleMode(ho, &mut om) == 0 { return Err(format!("failed to read console mode: {}", io::Error::last_os_error())); }
                if let Ok(mut gd) = ORIG.lock() { *gd = Some(Saved { in_mode: im, out_mode: om }); }
                let raw_in = im & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT);
                let raw_out = om | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
                if SetConsoleMode(hi, raw_in) == 0 || SetConsoleMode(ho, raw_out) == 0 { return Err(format!("failed to enable raw mode: {}", io::Error::last_os_error())); }
            }
            ACTIVE.store(true, Ordering::SeqCst);
            if let Err(e) = write_out("\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H") { restore(); return Err(format!("failed to enter alternate screen: {e}")); }
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| { restore(); prev(info); }));
            Ok(Term)
        }
        pub(super) fn draw(&self, f: &Frame, mono: bool) -> Result<(), String> { write_out(&emit(f, mono)).map_err(|e| format!("terminal write failed: {e}")) }
        pub(super) fn key(&self, ms: i32) -> Result<bool, String> {
            let deadline = Instant::now() + Duration::from_millis(ms.max(0) as u64);
            loop {
                unsafe { while _kbhit() != 0 {
                    let c = _getch();
                    if c == b'q' as i32 || c == b'Q' as i32 || c == 3 || c == 27 { return Ok(true); }
                } }
                if Instant::now() >= deadline { return Ok(false); }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    impl Drop for Term { fn drop(&mut self) { restore(); } }
}
#[cfg(windows)]
use win_term::Term;
#[cfg(windows)]
fn tty_size() -> (usize, usize) { win_term::size() }

fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis().min(u64::MAX as u128) as u64).unwrap_or(0) }
fn peek(sh: &Arc<RwLock<Snapshot>>) -> u64 { match sh.read() { Ok(g) => g.timestamp, Err(p) => p.into_inner().timestamp } }
fn clone_snap(sh: &Arc<RwLock<Snapshot>>) -> Snapshot { match sh.read() { Ok(g) => g.clone(), Err(p) => p.into_inner().clone() } }
#[derive(Clone, Copy, PartialEq, Eq, Debug)] enum Feed { Acq, Live, Stale }
/// Stale when older than 3x interval; whole-second timestamps age from the end of their second.
fn is_stale(now: u64, ts: u64, iv: u64) -> bool { ts == 0 || now.saturating_sub(ts.saturating_mul(1000).saturating_add(999)) > iv.max(1).saturating_mul(3) }
fn feed(now: u64, ts: u64, iv: u64) -> Feed { if ts == 0 { Feed::Acq } else if is_stale(now, ts, iv) { Feed::Stale } else { Feed::Live } }
fn age_s(now: u64, ts: u64) -> u64 { if ts == 0 { 0 } else { now.saturating_sub(ts.saturating_mul(1000)) / 1000 } }
fn r0(v: f64) -> f64 { if v.is_finite() && v > 0.0 { v } else { 0.0 } }
fn pct(v: f64) -> f64 { if v.is_finite() { v.clamp(0.0, 100.0) } else { 0.0 } }
#[derive(Clone)] struct Hist { last: u64, q: [VecDeque<f64>; 5] }
impl Hist {
    fn new() -> Self { Hist { last: 0, q: std::array::from_fn(|_| VecDeque::with_capacity(CAP)) } }
    fn clear(&mut self) { for q in &mut self.q { q.clear(); } }
    fn push(&mut self, ts: u64, v: [f64; 5], iv: u64) -> bool {
        if ts == 0 { return false; }
        if self.last != 0 && (ts < self.last || is_stale(ts.saturating_mul(1000), self.last, iv)) { self.clear(); }
        else if self.last == 0 && !self.q[0].is_empty() { self.clear(); }
        self.last = ts; for (i, q) in self.q.iter_mut().enumerate() {
            let x = v[i]; let x = if i == H_CPU || i == H_MEM { pct(x) } else if i == H_BAT { if x.is_finite() { pct(x) } else { f64::NAN } } else { r0(x) };
            if q.len() >= CAP { q.pop_front(); } q.push_back(x);
        }
        true
    }
    fn snapshot(&mut self, sn: &Snapshot) -> bool {
        let fsio = sn.filesystems.iter().map(|f| r0(f.read_bytes_per_s) + r0(f.write_bytes_per_s)).sum();
        let bat = sn.power.battery_pct.filter(|x| x.is_finite()).unwrap_or(f64::NAN);
        self.push(sn.timestamp, [sn.cpu.usage_pct, sn.memory.used_pct, r0(sn.network.rx_bytes_per_s) + r0(sn.network.tx_bytes_per_s), fsio, bat], sn.interval_ms)
    }
    fn get(&self, slot: usize) -> Vec<f64> { self.q[slot].iter().copied().collect() }
}
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)] enum Lv { Ok, Warn, Crit }
fn temp_lv(c: f64) -> Lv { if !c.is_finite() { Lv::Ok } else if c >= 85.0 { Lv::Crit } else if c >= 75.0 { Lv::Warn } else { Lv::Ok } }
fn cpu_lv(p: f64) -> Lv { if p.is_finite() && p >= 90.0 { Lv::Crit } else { Lv::Ok } }
fn fs_lv(p: f64) -> Lv { if !p.is_finite() { Lv::Ok } else if p >= 95.0 { Lv::Crit } else if p >= 90.0 { Lv::Warn } else { Lv::Ok } }
fn bat_lv(p: f64) -> Lv { if p.is_finite() && p <= 15.0 { Lv::Crit } else { Lv::Ok } }
fn lv_col(l: Lv) -> Rgb { match l { Lv::Ok => OK, Lv::Warn => WARN, Lv::Crit => CRIT } }
fn lv_tag(l: Lv) -> &'static str { match l { Lv::Ok => "OK", Lv::Warn => "WARN", Lv::Crit => "CRIT" } }
fn probe_name(label: &str, src: &str) -> String { let (l, s_) = (label.trim(), src.trim()); if !l.is_empty() { l.into() } else if !s_.is_empty() { s_.into() } else { "probe".into() } }
#[derive(Clone)] struct Alarm { crit: bool, text: String }
fn collect_alarms(sn: &Snapshot) -> Vec<Alarm> {
    let mut a: Vec<Alarm> = Vec::new(); let mut add = |crit: bool, text: String| a.push(Alarm { crit, text });
    if sn.temperatures.is_empty() {
        if let Some(t) = sn.cpu.temperature_c.filter(|v| v.is_finite()) { let l = temp_lv(t); if l != Lv::Ok { add(l == Lv::Crit, format!("CPU TEMP {t:.1}°C")); } }
    } else { for p in &sn.temperatures { let l = temp_lv(p.current_c); if l != Lv::Ok { add(l == Lv::Crit, format!("{} {:.1}°C", probe_name(&p.label, &p.source), p.current_c)); } } }
    if cpu_lv(sn.cpu.usage_pct) != Lv::Ok { add(true, format!("CPU {:.1}%", sn.cpu.usage_pct)); }
    if cpu_lv(sn.memory.used_pct) != Lv::Ok { add(true, format!("MEM {:.1}%", sn.memory.used_pct)); }
    for f in &sn.filesystems { let l = fs_lv(f.used_pct); if l != Lv::Ok { add(l == Lv::Crit, format!("{} {:.1}% used", f.mount_point, f.used_pct)); } }
    if sn.power.battery_present { if let Some(p) = sn.power.battery_pct.filter(|v| v.is_finite()) { if bat_lv(p) != Lv::Ok { add(true, format!("BAT {p:.1}%")); } } }
    a.sort_by(|x, y| y.crit.cmp(&x.crit)); a
}
struct App { snap: Snapshot, hist: Hist, seen: Option<u64>, alarms: Vec<Alarm> }
impl App {
    fn new() -> Self { App { snap: Snapshot::default(), hist: Hist::new(), seen: None, alarms: Vec::new() } }
    fn refresh(&mut self, sh: &Arc<RwLock<Snapshot>>) -> bool {
        let ts = peek(sh); if self.seen == Some(ts) { return false; }
        let snap = clone_snap(sh); self.seen = Some(snap.timestamp); if snap.timestamp != 0 { self.hist.snapshot(&snap); }
        self.alarms = collect_alarms(&snap); self.snap = snap; true
    }
}
const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"]; const SU: [&str; 6] = ["B", "K", "M", "G", "T", "P"];
fn scale(v: f64) -> (f64, usize) { let mut v = if v.is_finite() && v > 0.0 { v } else { 0.0 }; let mut i = 0; while v >= 1024.0 && i < 5 { v /= 1024.0; i += 1; } (v, i) }
fn fnum(v: f64) -> String { if v <= 0.0 { "0".into() } else if v >= 100.0 { format!("{v:.0}") } else if v >= 10.0 { format!("{v:.1}") } else { format!("{v:.2}") } }
fn fbytes(b: f64, short: bool) -> String { let (v, i) = scale(b); if short { format!("{}{}", fnum(v), SU[i]) } else if v <= 0.0 { format!("0 {}", UNITS[i]) } else { format!("{} {}", fnum(v), UNITS[i]) } }
fn frate(b: f64, short: bool) -> String { let (v, i) = scale(b); if short { format!("{}{}", fnum(v), SU[i]) } else if v <= 0.0 { format!("0 {}/s", UNITS[i]) } else { format!("{} {}/s", fnum(v), UNITS[i]) } }
fn frate_t(b: f64) -> String { let (v, i) = scale(b); let n = if v <= 0.0 { "0".into() } else if v >= 10.0 { format!("{v:.0}") } else { format!("{v:.1}") }; format!("{n}{}", SU[i]) }
fn fuptime(t: u64) -> String {
    let (d, h, m, sec) = (t / 86400, (t % 86400) / 3600, (t % 3600) / 60, t % 60);
    if d > 0 { if h > 0 { format!("{d}d {h}h") } else { format!("{d}d") } } else if h > 0 { format!("{h}h {m:02}m") } else if m > 0 { format!("{m}m {sec:02}s") } else { format!("{sec}s") }
}
fn fms(ms: f64) -> String { if !ms.is_finite() || ms < 0.0 { "--".into() } else if ms >= 1000.0 { format!("{:.2}s", ms / 1000.0) } else if ms >= 100.0 { format!("{ms:.0}ms") } else { format!("{ms:.1}ms") } }
fn fclock(ts: u64) -> String { if ts == 0 { return "--:--:-- UTC".into(); } let t = ts % 86400; format!("{:02}:{:02}:{:02} UTC", t / 3600, (t % 3600) / 60, t % 60) }
fn ftemp(c: f64) -> String { format!("{c:.1}°C") }
fn ffreq(v: Option<f64>) -> String { match v { Some(x) if x.is_finite() && x > 0.0 => if x >= 1000.0 { format!("{:.2}GHz", x / 1000.0) } else { format!("{x:.0}MHz") }, _ => "--".into() } }
fn fwatts(w: f64) -> String { if !w.is_finite() || w < 0.0 { "--".into() } else if w >= 100.0 { format!("{w:.0} W") } else if w >= 10.0 { format!("{w:.1} W") } else { format!("{w:.2} W") } }
fn fvolt(v: f64) -> String { if v.is_finite() { format!("{v:.2} V") } else { "--".into() } }
/// Char-safe truncation with ellipsis (never slices UTF-8).
fn trunc(t: &str, w: usize) -> String {
    let n = t.chars().count(); if w == 0 { return String::new(); }
    if n <= w { return t.to_string(); }
    if w == 1 { return "…".into(); }
    let mut o: String = t.chars().take(w - 1).collect(); o.push('…'); o
}
fn pad(t: &str, w: usize, right: bool) -> String { let n = t.chars().count(); if n >= w { t.to_string() } else if right { format!("{t}{}", " ".repeat(w - n)) } else { format!("{}{t}", " ".repeat(w - n)) } }
fn norm(t: &str) -> String { t.split_whitespace().collect::<Vec<_>>().join(" ") }
fn short_os(t: &str) -> String {
    let v: Vec<&str> = t.split_whitespace().filter(|x| !matches!(x.to_ascii_uppercase().as_str(), "LTS" | "GNU/LINUX" | "GNU")).collect();
    trunc(&v.join(" "), 16)
}
fn short_kern(t: &str) -> String {
    let mut k = Vec::new(); for seg in t.split('-') { if !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit() || c == '.') { k.push(seg); } else { break; } }
    if k.is_empty() { trunc(t, 15) } else { trunc(&k.join("-"), 15) }
}
/// Window = min..90th percentile widened to floor/frac limits (+ optional cap).
/// The top 10% of samples clip at the top edge so one spike cannot flatten the trace.
fn wave_range(v: &[f64], floor: f64, min_frac: f64, cap: Option<f64>) -> (f64, f64) {
    let mut v: Vec<f64> = v.iter().copied().filter(|x| x.is_finite()).collect(); if v.is_empty() { return (0.0, 1.0); }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)); let n = v.len(); let (min, max) = (v[0], v[n - 1]);
    let hi_ref = if n >= 8 { v[(((n - 1) as f64) * 0.9).round() as usize] } else { max };
    let raw = (hi_ref - min).max(0.0); let lim = (hi_ref.abs() * min_frac).max(floor); let span = if raw >= lim && raw > 0.0 { raw } else { lim.max(1e-9) };
    let extra = (span - raw).max(0.0); let mut lo = min - extra * 0.5; let mut hi = hi_ref + extra * 0.5;
    if lo < 0.0 && min >= 0.0 { lo = 0.0; hi = hi.max(span); }
    if let Some(c) = cap.filter(|c| c.is_finite() && hi > *c) { let over = hi - c; hi = c; lo = (lo - over).max(if min >= 0.0 { 0.0 } else { lo - over }); }
    if !lo.is_finite() { lo = 0.0; }
    if !hi.is_finite() || hi <= lo { hi = lo + 1.0; }
    (lo, hi)
}
fn wcpu(s: &[f64]) -> (f64, f64) { wave_range(s, 3.0, 0.06, Some(100.0)) }
fn wmem(s: &[f64]) -> (f64, f64) { wave_range(s, 0.3, 0.005, Some(100.0)) }
fn wnet(s: &[f64]) -> (f64, f64) { wave_range(s, 64.0, 0.06, None) }
fn wio(s: &[f64]) -> (f64, f64) { wave_range(s, 64.0, 0.08, None) }
/// Peak-preserving downsample / linear upsample to `cols` dot columns.
fn sample_at(s: &[f64], col: usize, cols: usize) -> f64 {
    let n = s.len(); if n == 0 { return 0.0; }
    if cols <= 1 { return s[0]; }
    if n >= cols { let a = (col * n / cols).min(n - 1); let b = (((col + 1) * n).div_ceil(cols)).clamp(a + 1, n); s[a..b].iter().copied().fold(f64::NEG_INFINITY, f64::max) }
    else { let t = col as f64 * (n - 1) as f64 / (cols - 1) as f64; let i = (t.floor() as usize).min(n - 1); let j = (i + 1).min(n - 1); s[i] + (s[j] - s[i]) * (t - i as f64) }
}
fn wave_y(v: f64, lo: f64, hi: f64, rows: usize) -> usize {
    if rows == 0 || !v.is_finite() { return rows.saturating_sub(1); }
    let span = hi - lo; let frac = if span.is_finite() && span > 0.0 { ((v - lo) / span).clamp(0.0, 1.0) } else { 0.0 };
    (((rows - 1) as f64 * (1.0 - frac)).round().clamp(0.0, (rows - 1) as f64)) as usize
}
/// Draw a braille waveform into (x,y,w,h); fills the rect with `col` first.
fn wave(f: &mut Frame, x: usize, y: usize, w: usize, h: usize, smp: &[f64], rng: (f64, f64), flat: bool, col: Rgb) {
    if w == 0 || h == 0 || x >= f.w || y >= f.h { return; }
    let st = s(col); f.fill(x, y, w, h, st); let (dw, dh) = (w * 2, h * 4);
    const BITS: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]]; let mut mask = vec![0u8; w * h]; let empty = flat || smp.is_empty();
    let flat_y = (((dh - 1) as f64) * 0.72).round() as usize; let mut prev: Option<usize> = None; for dx in 0..dw {
        let dy = if empty { flat_y } else { wave_y(sample_at(smp, dx, dw), rng.0, rng.1, dh) };
        let (p0, p1) = prev.map_or((dy, dy), |p| (p.min(dy), p.max(dy))); for t in p0..=p1 { mask[(t / 4) * w + dx / 2] |= BITS[dx % 2][t % 4]; }
        prev = Some(dy);
    }
    for cy in 0..h { for cx in 0..w { let m = mask[cy * w + cx]; if m != 0 { f.set(x + cx, y + cy, char::from_u32(0x2800 + m as u32).unwrap_or(' '), st); } } }
}
fn trend(f: &mut Frame, x: usize, y: usize, w: usize, h: usize, smp: &[f64], rng: (f64, f64), live: bool, stale: bool, col: Rgb) {
    if h == 0 { return; }
    let c = if live { col } else if stale { RED_D } else { FAINT };
    wave(f, x, y, w, h, smp, rng, !live || smp.is_empty(), c);
}
fn glyph(c: char) -> [&'static str; 3] {
    match c {
        '0' => ["█▀█", "█ █", "▀▀▀"], '1' => ["▄█ ", " █ ", "▀▀▀"], '2' => ["▀▀█", "█▀▀", "▀▀▀"], '3' => ["▀▀█", "▀▀█", "▀▀▀"], '4' => ["█ █", "▀▀█", "  ▀"],
        '5' => ["█▀▀", "▀▀█", "▀▀▀"], '6' => ["█▀▀", "█▀█", "▀▀▀"], '7' => ["▀▀█", "  █", "  ▀"], '8' => ["█▀█", "█▀█", "▀▀▀"], '9' => ["█▀█", "▀▀█", "▀▀▀"],
        '.' => ["   ", "   ", " ▀ "], '%' => ["▀ █", "▄▀ ", "▀ ▀"], '-' => ["   ", "▀▀▀", "   "], _ => ["   ", "   ", "   "],
    }
}
fn big(t: &str) -> Vec<String> {
    let mut out = vec![String::new(); 3];
    for (i, ch) in t.chars().enumerate() { let gl = glyph(ch); for r in 0..3 { if i > 0 { out[r].push(' '); } out[r].push_str(gl[r]); } }
    out
}
const PART: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
fn bar_parts(p: f64, w: usize) -> (String, String) {
    if w == 0 { return (String::new(), String::new()); }
    let e = ((((pct(p) / 100.0) * w as f64) * 8.0).round() as usize).min(w * 8); let (full, rem) = (e / 8, e % 8);
    let mut a = "█".repeat(full); if rem > 0 { a.push(PART[rem]); }
    (a, "░".repeat(w.saturating_sub(full + usize::from(rem > 0))))
}
fn fs_bar_col(p: f64) -> Rgb { if !p.is_finite() { FAINT } else if p >= 95.0 { CRIT } else if p >= 90.0 { WARN } else if p >= 75.0 { NOTICE } else { OK } }
/// Readable per-core cells: "C0 ████▌ 68%". <=4 cores use 2 columns when possible,
/// more use 3 columns (>=10 cells) and summarise overflow as "+N cores".
fn core_lines(cores: &[CoreStats], width: usize, max_rows: usize, live: bool) -> Vec<Vec<(char, St)>> {
    if cores.is_empty() || width == 0 || max_rows == 0 { return Vec::new(); }
    let n = cores.len();
    let cols = if width < 44 { if n <= 4 && max_rows >= 2 && width >= 31 { 2 } else { ((width + 1) / 11).max(1).min(n) } } else { ((width + 1) / 23).max(1).min(n) }.max(1);
    let cw = (width.saturating_sub(cols - 1)) / cols; if cw == 0 { return Vec::new(); }
    let rows_need = n.div_ceil(cols); let rows = rows_need.min(max_rows); let tr = rows_need > rows; let vis = if tr { rows * cols - 1 } else { rows * cols };
    let put = |v: &mut Vec<(char, St)>, t: &str, st: St| v.extend(t.chars().map(|ch| (ch, st)));
    (0..rows).map(|r| {
        let mut line: Vec<(char, St)> = Vec::new(); for c in 0..cols {
            let idx = r * cols + c; if c > 0 { line.push((' ', s(TXT))); }
            if tr && idx >= vis { put(&mut line, &pad(&trunc(&format!("+{} cores", n - vis), cw), cw, true), s(AMBER)); continue; }
            if idx >= n { continue; }
            let p = pct(cores[idx].usage_pct); let label = format!("C{}", cores[idx].id); let ps = format!("{p:>3.0}%");
            let bw = cw.saturating_sub(label.chars().count() + 1 + ps.chars().count()).max(1);
            let fill = if live { lv_col(if p >= 90.0 { Lv::Crit } else if p >= 75.0 { Lv::Warn } else { Lv::Ok }) } else { DIM };
            let (fi, em) = bar_parts(p, bw);
            put(&mut line, &label, s(DIM)); put(&mut line, " ", s(TXT)); put(&mut line, &fi, s(fill)); put(&mut line, &em, s(FAINT));
            put(&mut line, &ps, s(if !live { DIM } else if p >= 75.0 { fill } else { TXT }));
        }
        line
    }).collect()
}
#[derive(Clone, Copy)] struct Rect { x: usize, y: usize, w: usize, h: usize }
fn rc(x: usize, y: usize, w: usize, h: usize) -> Rect { Rect { x, y, w, h } }
fn hs(r: Rect, lw: usize) -> (Rect, Rect) { let l = lw.min(r.w); (rc(r.x, r.y, l, r.h), rc(r.x + l, r.y, r.w - l, r.h)) }
fn vs(r: Rect, th: usize) -> (Rect, Rect) { let t = th.min(r.h); (rc(r.x, r.y, r.w, t), rc(r.x, r.y + t, r.w, r.h - t)) }
struct View<'a> { snap: &'a Snapshot, hist: &'a Hist, st: Feed, now: u64, alarms: &'a [Alarm] }
impl View<'_> {
    fn live(&self) -> bool { self.st == Feed::Live }
    fn acq(&self) -> bool { self.st == Feed::Acq }
    fn stale(&self) -> bool { self.st == Feed::Stale }
}
fn panel(f: &mut Frame, r: Rect, title: &str, right: &str, right_c: Rgb, border: Rgb, accent: Rgb) -> Option<Rect> {
    if r.w == 0 || r.h == 0 { return None; }
    if r.w < 4 || r.h < 3 { f.fill(r.x, r.y, r.w, r.h, s(TXT)); return None; }
    let bs = s(border); for x in r.x..r.x + r.w { f.set(x, r.y, '─', bs); f.set(x, r.y + r.h - 1, '─', bs); }
    for y in r.y..r.y + r.h { f.set(r.x, y, '│', bs); f.set(r.x + r.w - 1, y, '│', bs); }
    f.set(r.x, r.y, '┌', bs); f.set(r.x + r.w - 1, r.y, '┐', bs); f.set(r.x, r.y + r.h - 1, '└', bs); f.set(r.x + r.w - 1, r.y + r.h - 1, '┘', bs);
    f.fill(r.x + 1, r.y + 1, r.w - 2, r.h - 2, s(TXT)); let rt = if right.is_empty() { String::new() } else { format!(" {} ", trunc(right, r.w.saturating_sub(6))) };
    let rw = rt.chars().count(); let left_max = r.w.saturating_sub(2 + if rw > 0 { rw + 1 } else { 0 });
    f.put(r.x + 1, r.y, left_max, &format!(" {} ", trunc(title, left_max.saturating_sub(2))), sb(accent));
    if rw > 0 && rw + 1 <= r.w.saturating_sub(2) { f.put(r.x + r.w - 1 - rw, r.y, rw, &rt, s(right_c)); }
    Some(rc(r.x + 1, r.y + 1, r.w - 2, r.h - 2))
}
fn notes(f: &mut Frame, i: Rect, lines: &[Vec<(String, St)>]) {
    for (k, ln) in lines.iter().take(i.h).enumerate() { row(f, i.x, i.y + k, i.w, ln); }
}
fn pack_lines(items: &[String], sep: &str, width: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new(); let mut cur = String::new(); for it in items {
        let sepw = if cur.is_empty() { 0 } else { sep.chars().count() };
        if !cur.is_empty() && cur.chars().count() + sepw + it.chars().count() > width { out.push(std::mem::take(&mut cur)); }
        if !cur.is_empty() { cur.push_str(sep); } cur.push_str(it);
    }
    if !cur.is_empty() { out.push(cur); }
    out
}
fn status_bar(f: &mut Frame, y: usize, v: &View, blink: bool) {
    let w = f.w; f.fill(0, y, w, 1, g(TXT, BAR)); if w < 4 { return; }
    let live = v.live(); let rt = if w >= 110 { "q/Esc/Ctrl-C quit" } else { "q quit" };
    let rw = rt.chars().count(); let budget = w.saturating_sub(2 + rw + 1);
    let clock = fclock(v.snap.timestamp); let state = if live { "● MONITORING" } else { "▲ LEADS OFF" };
    let hraw = v.snap.host.hostname.trim(); let host = if hraw.is_empty() { "--" } else { hraw };
    let host_w = budget.saturating_sub(1 + 11 + 12 + 6 + clock.chars().count() + state.chars().count()); let sep = || sp(" │ ", g(FAINT, BAR));
    let mut spans = vec![sp("♥", gb(if live { RED } else { FAINT }, BAR)), sp(" STATY CICU", gb(if live { ECG } else { DIM }, BAR)), sep()];
    if host_w >= 4 { spans.push(sp(trunc(host, host_w.min(24)), gb(if live { TXT } else { DIM }, BAR))); spans.push(sep()); }
    spans.extend([sp("BED 01", gb(if live { AMBER } else { DIM }, BAR)), sep(), sp(clock, gb(if v.snap.timestamp == 0 { DIM } else { BRIGHT }, BAR)), sep(),
        if live { sp(state, gb(OK, BAR)) } else if blink { sp(state, gb(BRIGHT, CRIT_BG)) } else { sp(state, gb(RED, BAR)) }]);
    row(f, 1, y, budget, &spans); row(f, w - 1 - rw, y, rw, &[sp(rt, g(DIM, BAR))]);
}
fn alarm_strip(f: &mut Frame, y: usize, v: &View, blink: bool) {
    let w = f.w; f.fill(0, y, w, 1, s(TXT)); if w < 4 { return; }
    if v.st != Feed::Live {
        let badge = if blink { gb(BRIGHT, CRIT_BG) } else { gb(CRIT, P) };
        let msg = if v.acq() { " ACQUIRING VITALS — WAITING FOR FIRST SAMPLE".to_string() } else { format!(" NO SAMPLE FOR {}s — CHECK COLLECTOR · FLATLINE", age_s(v.now, v.snap.timestamp)) };
        row(f, 1, y, w - 2, &[sp(" ▲ LEADS OFF ", badge), sp(msg, sb(CRIT))]); return;
    }
    if v.alarms.is_empty() {
        let right = format!("ALARMS 0 · {} PROBES · {} FS", v.snap.temperatures.len(), v.snap.filesystems.len()); let rw = right.chars().count();
        row(f, 1, y, w.saturating_sub(2 + rw + 2), &[sp(" ♥ ", s(RED)), sp("SINUS RHYTHM", sb(OK)), sp(" · ALL VITALS STABLE", s(DIM))]);
        if rw + 2 < w { row(f, w - 1 - rw, y, rw, &[sp(right, s(FAINT))]); } return;
    }
    let crit = v.alarms.iter().any(|a| a.crit); let n = v.alarms.len();
    let badge = if crit { if blink { gb(BRIGHT, CRIT_BG) } else { gb(CRIT, P) } } else { gb(BRIGHT, WARN_BG) };
    let mut spans = vec![sp(format!(" ▲ {n} {} ", if n == 1 { "ALARM" } else { "ALARMS" }), badge), sp(" ", s(TXT))]; for (k, a) in v.alarms.iter().enumerate() {
        if k > 0 { spans.push(sp(" · ", s(FAINT))); }
        spans.push(sp(format!("{} {}", a.text, lv_tag(if a.crit { Lv::Crit } else { Lv::Warn })), sb(if a.crit { CRIT } else { WARN })));
    }
    row(f, 1, y, w - 2, &spans);
}
fn footer(f: &mut Frame, y: usize, v: &View) {
    let w = f.w; f.fill(0, y, w, 1, g(TXT, BG)); if w < 6 { return; }
    let h = &v.snap.host; let acq = v.acq(); let cl = |t: &str, d: &str| if t.trim().is_empty() { d.to_string() } else { norm(t) };
    let (os, kern, arch) = (cl(&h.os_name, "--"), cl(&h.kernel_version, "--"), cl(&h.architecture, "--"));
    let load = if acq { "load -- -- --".into() } else { format!("load {:.2} {:.2} {:.2}", h.load_avg[0], h.load_avg[1], h.load_avg[2]) };
    let up = if acq { "up --".into() } else { format!("up {}", fuptime(h.uptime_secs)) };
    let right = format!("scan {}", if acq { "--".into() } else { fms(v.snap.collection_ms) }); let rw = right.chars().count(); let avail = w.saturating_sub(2 + rw + 1);
    let (o2, k2) = (short_os(&os), short_kern(&kern));
    let cands: [&[&str]; 5] = [&[&os, &kern, &arch, &load, &up], &[&os, &kern, &load, &up], &[&o2, &k2, &arch, &load, &up], &[&o2, &k2, &load, &up], &[&o2, &load, &up]];
    let picked = cands.iter().find_map(|c| { let j = c.join(" · "); if j.chars().count() <= avail { Some(j) } else { None } }).unwrap_or_else(|| format!("{load} · {up}"));
    row(f, 1, y, avail, &[sp(trunc(&picked, avail), g(DIM, BG))]); if rw + 1 < w { row(f, w - 1 - rw, y, rw, &[sp(right, g(DIM, BG))]); }
}
fn breakdown(cpu: &CpuStats, w: usize, live: bool) -> Vec<(String, St)> {
    let full = [("USR", cpu.user_pct, TXT), ("SYS", cpu.system_pct, TXT), ("IRQ", cpu.irq_pct, TXT), ("SIRQ", cpu.softirq_pct, TXT), ("IO", cpu.iowait_pct, AMBER), ("STL", cpu.steal_pct, TXT), ("IDL", cpu.idle_pct, DIM)];
    let cmp = [("USR", cpu.user_pct, TXT), ("SYS", cpu.system_pct, TXT), ("IO", cpu.iowait_pct, AMBER), ("IDL", cpu.idle_pct, DIM)];
    let parts: &[(&str, f64, Rgb)] = if w >= 58 { &full } else { &cmp };
    let tight = parts.iter().enumerate().map(|(i, (l, v, _))| l.chars().count() + 1 + format!("{:.1}", pct(*v)).chars().count() + usize::from(i > 0)).sum::<usize>() > w;
    let (mut out, mut used) = (Vec::new(), 0); for (i, (l, v, c)) in parts.iter().enumerate() {
        let vs = format!("{:.1}", pct(*v)); let seg = l.chars().count() + usize::from(!tight) + vs.chars().count() + usize::from(i > 0);
        if i > 0 && used + seg > w { break; }
        if i > 0 { out.push(sp(" ", s(TXT))); }
        out.push(sp(if tight { l.to_string() } else { format!("{l} ") }, s(FAINT))); out.push(sp(vs, s(if live { *c } else { DIM }))); used += seg;
    }
    out
}
fn cpu_panel(f: &mut Frame, r: Rect, v: &View) {
    let cpu = &v.snap.cpu; let (live, acq) = (v.live(), v.acq()); let lv = if live { cpu_lv(cpu.usage_pct) } else { Lv::Ok };
    let (bd, ac) = if !live { (BORDER, DIM) } else if lv == Lv::Crit { (CRIT, RED) } else { (ECG_D, ECG) };
    let Some(i) = panel(f, r, "♥ CPU · LEAD II", "", DIM, bd, ac) else { return; };
    if i.w < 10 || i.h < 3 { return; }
    let p = pct(cpu.usage_pct); let mut ds = if acq { big("--") } else { big(&format!("{p:.1}%")) };
    if !acq && ds[0].chars().count() > i.w { ds = big(&format!("{p:.0}%")); }
    let dw = ds[0].chars().count(); let dh = 3.min(i.h); let dcol = if acq { FAINT } else if !live { DIM } else if lv == Lv::Crit { CRIT } else { ECG };
    for k in 0..dh { f.put(i.x, i.y + k, dw.min(i.w), &ds[k], sb(dcol)); }
    let ix = i.x + dw + 1; if dw + 1 < i.w && i.x + i.w > ix + 6 {
        let (iw, tc) = (i.x + i.w - ix, cpu.temperature_c.filter(|x| x.is_finite())); let tl = if live { tc.map(temp_lv).unwrap_or(Lv::Ok) } else { Lv::Ok };
        let nc = if v.snap.host.logical_cpus > 0 { v.snap.host.logical_cpus } else { cpu.per_core.len() };
        let info = [
            (if acq { "--".into() } else { ffreq(cpu.frequency_mhz) }, s(DIM)),
            (if acq { "--".into() } else { tc.map(ftemp).unwrap_or("--".into()) }, sb(if acq || !live || tl == Lv::Ok { DIM } else { lv_col(tl) })),
            (if acq || nc == 0 { "--".into() } else { format!("{nc} CORES") }, s(DIM)),
        ]; for (k, (t, st)) in info.iter().enumerate() { row(f, ix, i.y + k, iw, &[sp(t.clone(), *st)]); }
    }
    let after = i.h.saturating_sub(dh); let mut core: Vec<Vec<(char, St)>> = Vec::new(); let (wave_h, show_br) = if after >= 3 {
        if !cpu.per_core.is_empty() { core = core_lines(&cpu.per_core, i.w, after.saturating_sub(3).max(1), live); }
        (after.saturating_sub(1 + core.len()), true)
    } else { (after, false) };
    let smp = v.hist.get(H_CPU); trend(f, i.x, i.y + dh, i.w, wave_h, &smp, wcpu(&smp), live, v.stale(), ECG);
    let mut yy = i.y + dh + wave_h; if show_br && yy < i.y + i.h {
        if acq { row(f, i.x, yy, i.w, &[sp("AWAITING SAMPLE", s(FAINT))]); } else { row(f, i.x, yy, i.w, &breakdown(cpu, i.w, live)); }
        yy += 1;
    }
    for cl in &core { if yy >= i.y + i.h { break; } for (k, (ch, st)) in cl.iter().take(i.w).enumerate() { f.set(i.x + k, yy, *ch, *st); } yy += 1; }
}
fn mem_panel(f: &mut Frame, r: Rect, v: &View) {
    let m = &v.snap.memory; let (live, acq) = (v.live(), v.acq());
    let has = m.total_bytes > 0 && !acq; let lv = if live && m.total_bytes > 0 { cpu_lv(m.used_pct) } else { Lv::Ok };
    let (bd, ac) = if !live { (BORDER, DIM) } else if lv == Lv::Crit { (CRIT, RED) } else { (CYAN_D, CYAN) };
    let Some(i) = panel(f, r, "SpO2 · MEMORY", "", DIM, bd, ac) else { return; };
    if i.w < 6 || i.h < 3 { return; }
    let p = pct(m.used_pct); let mut ds = if !has { big("--") } else { big(&format!("{p:.1}%")) };
    if has && ds[0].chars().count() > i.w { ds = big(&format!("{p:.0}%")); }
    let dh = 3.min(i.h); for k in 0..dh { f.put(i.x, i.y + k, i.w, &ds[k], sb(if !has { FAINT } else if !live { DIM } else if lv == Lv::Crit { CRIT } else { CYAN })); }
    if i.h <= dh { return; }
    let wide = i.w >= 34; let sep = if wide { " · " } else { " " }; let fb = |b: u64| fbytes(b as f64, !wide); let mut text: Vec<Vec<(String, St)>> = Vec::new();
    if !has { text.push(vec![sp("NO MEMORY DATA", s(FAINT))]); } else {
        text.push(vec![sp("Used ", s(DIM)), sp(fb(m.used_bytes), sb(CYAN)), sp(if wide { " / " } else { "/" }, s(FAINT)), sp(fb(m.total_bytes), s(TXT))]);
        let lbl = if wide { ["Cache ", "Buf ", "Avail ", "Free "] } else { ["C", "B", "A", "F"] };
        let vals = [m.cached_bytes, m.buffers_bytes, m.available_bytes, m.free_bytes]; let mut ln: Vec<(String, St)> = Vec::new();
        for k in 0..4 {
            let (l, val) = (lbl[k], fb(vals[k]));
            if sw(&ln) + if ln.is_empty() { 0 } else { sep.chars().count() } + l.chars().count() + val.chars().count() > i.w { break; }
            if !ln.is_empty() { ln.push(sp(sep, s(FAINT))); }
            ln.extend([sp(l, s(DIM)), sp(val, s(TXT))]);
        }
        text.push(ln); if m.swap_total_bytes == 0 { text.push(vec![sp("Swap NONE", s(FAINT))]); } else {
            let (su, st) = (fb(m.swap_used_bytes), fb(m.swap_total_bytes)); let spct = pct(m.swap_pct);
            let ps = if wide { format!("{spct:.1}%") } else { format!("{spct:.0}%") };
            let col = if spct >= 90.0 { CRIT } else if spct >= 75.0 { WARN } else { TXT };
            text.push(if format!("Swap {su}/{st} {ps}").chars().count() <= i.w || i.w >= 19 { vec![sp(format!("Swap {su}/{st} "), s(DIM)), sp(ps, s(col))] } else { vec![sp(format!("Swap {su}/{st}"), s(DIM))] });
        }
    }
    let after = i.h - dh; let text_n = text.len().min(after.saturating_sub(2)); let wave_h = after - text_n; let smp = v.hist.get(H_MEM);
    trend(f, i.x, i.y + dh, i.w, wave_h, &smp, wmem(&smp), live, v.stale(), CYAN);
    for (k, ln) in text.iter().take(text_n).enumerate() { row(f, i.x, i.y + dh + wave_h + k, i.w, ln); }
}
fn iface_line(ifc: &NetworkInterface, width: usize, live: bool) -> Vec<(String, St)> {
    let sl = ifc.operstate.trim().to_ascii_lowercase();
    let (dot, dc) = match sl.as_str() { "up" => ("●", if live { OK } else { DIM }), "down" | "lowerlayerdown" | "notpresent" => ("○", DIM), _ => ("◌", if live { AMBER } else { DIM }) };
    let name = if ifc.name.trim().is_empty() { "?" } else { ifc.name.trim() };
    let (nrx, ntx) = (frate(ifc.rx_bytes_per_s, true), frate(ifc.tx_bytes_per_s, true));
    let (rx, tx) = if trunc(name, 10).chars().count() + 6 + nrx.chars().count() + ntx.chars().count() <= width { (nrx, ntx) } else { (frate_t(ifc.rx_bytes_per_s), frate_t(ifc.tx_bytes_per_s)) };
    let nw = width.saturating_sub(rx.chars().count() + tx.chars().count() + 6).clamp(1, 12); let (rc_, ac) = (if live { TXT } else { DIM }, if live { AMBER } else { DIM });
    vec![sp(trunc(name, nw), s(TXT)), sp(" ", s(TXT)), sp(dot, s(dc)), sp(" ", s(TXT)), sp("↓", s(ac)), sp(rx, s(rc_)), sp(" ", s(TXT)), sp("↑", s(ac)), sp(tx, s(rc_))]
}
fn net_panel(f: &mut Frame, r: Rect, v: &View) {
    let net = &v.snap.network; let (live, acq) = (v.live(), v.acq()); let (bd, ac) = if live { (AMBER_D, AMBER) } else { (BORDER, DIM) };
    let total = net.interfaces.len(); let shown = total.min(r.h.saturating_sub(8));
    let right = if total == 0 || acq { String::new() } else if shown < total { format!("{shown}/{total}") } else { format!("{total} IF") };
    let Some(i) = panel(f, r, "RESP · NETWORK", &right, if shown < total && !right.is_empty() { AMBER } else { DIM }, bd, ac) else { return; };
    if i.w < 10 || i.h < 3 { return; }
    let (rx, tx) = (r0(net.rx_bytes_per_s), r0(net.tx_bytes_per_s)); let (val, ui) = scale(rx);
    let (num, unit) = if acq { ("--".to_string(), String::new()) } else { (fnum(val), format!("{}/s", UNITS[ui])) };
    let ds = big(&num); let dw = ds[0].chars().count().min(i.w.saturating_sub(2));
    for k in 0..3.min(i.h) { f.put(i.x + 2.min(i.w), i.y + k, dw, &ds[k], sb(if acq { FAINT } else if !live { DIM } else { AMBER })); }
    f.put(i.x, i.y + 1, 1, "↓", sb(if live { AMBER } else { DIM })); if !acq && !unit.is_empty() {
        let uw = unit.chars().count(); let (sx, tx_) = (i.x + 2 + dw + 1, i.x + 2 + dw);
        if sx + uw <= i.x + i.w { f.put(sx, i.y + 1, uw, &unit, s(DIM)); } else if tx_ + uw <= i.x + i.w { f.put(tx_, i.y + 1, uw, &unit, s(DIM)); }
    }
    if i.h <= 3 { return; }
    let c = if live { AMBER } else { DIM };
    row(f, i.x, i.y + 3, i.w, &if acq { vec![sp("↑ --", s(DIM))] } else { vec![sp("↑ ", s(c)), sp(frate(tx, false), sb(c))] }); if i.h <= 4 { return; }
    let rem = i.h - 4; let mut ilines: Vec<Vec<(String, St)>> = Vec::new();
    if !net.interfaces.is_empty() && rem > 2 { for ifc in net.interfaces.iter().take(shown) { ilines.push(iface_line(ifc, i.w, live)); } }
    else if net.interfaces.is_empty() && rem > 2 { ilines.push(vec![sp(if acq { "AWAITING NETWORK SAMPLE" } else { "NO INTERFACES" }, s(FAINT))]); }
    let wave_h = rem.saturating_sub(ilines.len()); let smp = v.hist.get(H_NET); trend(f, i.x, i.y + 4, i.w, wave_h, &smp, wnet(&smp), live, v.stale(), AMBER);
    let mut yy = i.y + 4 + wave_h; for ln in &ilines { if yy >= i.y + i.h { break; } row(f, i.x, yy, i.w, ln); yy += 1; }
}
fn fs_label(fs: &FilesystemStats) -> String { let b = if fs.fs_type.trim().is_empty() { "?" } else { fs.fs_type.trim() }; if fs.read_only { format!("{b} ro") } else { b.into() } }
struct FsL { mw: usize, fw: usize, bw: usize, pw: usize, sw: usize, rw: usize, ww: usize, sz: bool }
fn fs_layout(list: &[FilesystemStats], w: usize, wide: bool) -> FsL {
    let fw = list.iter().map(|f| fs_label(f).chars().count()).max().unwrap_or(4).clamp(4, 7);
    let want = list.iter().map(|f| f.mount_point.chars().count()).max().unwrap_or(1).clamp(6, 22);
    let pw = list.iter().map(|f| format!("{:.1}%", pct(f.used_pct)).chars().count()).max().unwrap_or(5).max(4);
    let rw = 1 + list.iter().map(|f| frate(f.read_bytes_per_s, true).chars().count()).max().unwrap_or(1).max(2);
    let ww = 1 + list.iter().map(|f| frate(f.write_bytes_per_s, true).chars().count()).max().unwrap_or(1).max(2); let sz = wide && w >= 64;
    let ssz = |f: &FilesystemStats| format!("{}/{}", fbytes(f.used_bytes as f64, true), fbytes(f.total_bytes as f64, true));
    let sw = if sz { list.iter().map(|f| ssz(f).chars().count()).max().unwrap_or(7).max(7) } else { 0 };
    let rem = w.saturating_sub(5 + usize::from(sz) + fw + pw + rw + ww + sw); let bw = rem.saturating_sub(want).clamp(4, 24);
    FsL { mw: rem.saturating_sub(bw).max(3), fw, bw, pw, sw, rw, ww, sz }
}
fn storage_panel(f: &mut Frame, r: Rect, v: &View, wide: bool) {
    let list = &v.snap.filesystems; let live = v.live(); let maxp = list.iter().map(|f| f.used_pct).filter(|x| x.is_finite()).fold(0.0_f64, f64::max);
    let worst = list.iter().filter(|f| f.used_pct.is_finite()).max_by(|a, b| a.used_pct.partial_cmp(&b.used_pct).unwrap_or(std::cmp::Ordering::Equal));
    let mlv = if live && !list.is_empty() { fs_lv(maxp) } else { Lv::Ok };
    let (bd, ac) = if !live { (BORDER, DIM) } else { match mlv { Lv::Crit => (CRIT, RED), Lv::Warn => (WARN, AMBER), Lv::Ok => (STOR_D, STOR) } };
    let right = if list.is_empty() { String::new() } else { format!("MAX {:.1}%", pct(maxp)) };
    let Some(i) = panel(f, r, "◆ STORAGE · FILESYSTEMS", &right, if live && mlv != Lv::Ok { lv_col(mlv) } else { DIM }, bd, ac) else { return; };
    if i.w == 0 || i.h == 0 { return; }
    if list.is_empty() {
        let mut l = vec![vec![sp(if v.acq() { "AWAITING STORAGE SAMPLE" } else { "NO FILESYSTEMS" }, s(DIM))]];
        for nt in ["NO REAL MOUNTS REPORTED", "VIRTUAL / PSEUDO FILESYSTEMS EXCLUDED", "NO CAPACITY OR I/O TELEMETRY"] { if l.len() < i.h { l.push(vec![sp(nt, s(FAINT))]); } }
        notes(f, i, &l); return;
    }
    let l = fs_layout(list, i.w, wide); let tr = list.len() > i.h; let shown = if tr { i.h.saturating_sub(1) } else { list.len() };
    let mut yy = i.y; for fs in list.iter().take(shown) {
        let lv = if live { fs_lv(fs.used_pct) } else { Lv::Ok }; let (fi, em) = bar_parts(fs.used_pct, l.bw);
        let mut ln = vec![sp(pad(&trunc(fs.mount_point.trim(), l.mw), l.mw, true), s(if fs.read_only { DIM } else { TXT })), sp(" ", s(TXT)), sp(pad(&trunc(&fs_label(fs), l.fw), l.fw, true), s(DIM)), sp(" ", s(TXT)),
            sp(fi, s(if live { fs_bar_col(fs.used_pct) } else { DIM })), sp(em, s(FAINT)), sp(" ", s(TXT)), sp(pad(&format!("{:.1}%", pct(fs.used_pct)), l.pw, false), s(if live && lv != Lv::Ok { lv_col(lv) } else { TXT }))];
        if l.sz { ln.extend([sp(" ", s(TXT)), sp(pad(&format!("{}/{}", fbytes(fs.used_bytes as f64, true), fbytes(fs.total_bytes as f64, true)), l.sw, false), s(DIM))]); }
        ln.extend([sp(" ", s(TXT)), sp("↓", s(if live { AMBER } else { DIM })), sp(pad(&frate(fs.read_bytes_per_s, true), l.rw - 1, false), s(TXT)), sp(" ", s(TXT)), sp("↑", s(if live { AMBER } else { DIM })), sp(pad(&frate(fs.write_bytes_per_s, true), l.ww - 1, false), s(TXT))]);
        row(f, i.x, yy, i.w, &ln); yy += 1;
    }
    if tr {
        if yy < i.y + i.h {
            let mut ln = vec![sp(format!("+{} more", list.len() - shown), s(AMBER))];
            if let Some(wf) = worst { ln.extend([sp(" · fullest ", s(DIM)), sp(trunc(wf.mount_point.trim(), 16), s(TXT)), sp(format!(" {:.1}%", pct(wf.used_pct)), s(if live { lv_col(fs_lv(wf.used_pct)) } else { DIM }))]); }
            row(f, i.x, yy, i.w, &ln);
        }
        return;
    }
    let mut spare = i.h - shown; if spare == 0 { return; }
    let (cap, used) = list.iter().fold((0u64, 0u64), |(c, u), f| (c.saturating_add(f.total_bytes), u.saturating_add(f.used_bytes))); if cap > 0 {
        let agg = pct(used as f64 / cap as f64 * 100.0); let (ps, ss) = (format!("{agg:.1}%"), format!("{}/{}", fbytes(used as f64, true), fbytes(cap as f64, true)));
        let bw = i.w.saturating_sub(10 + ps.chars().count() + ss.chars().count()).clamp(4, 30); let (fi, em) = bar_parts(agg, bw);
        row(f, i.x, yy, i.w, &[sp("TOTAL ", s(DIM)), sp(fi, s(if live { STOR } else { DIM })), sp(em, s(FAINT)), sp(" ", s(TXT)), sp(ps, s(TXT)), sp(" ", s(TXT)), sp(ss, s(DIM))]);
    } else { row(f, i.x, yy, i.w, &[sp("TOTAL --", s(FAINT))]); }
    yy += 1; spare -= 1; if spare == 0 { return; }
    let (rs, ws): (f64, f64) = (list.iter().map(|f| r0(f.read_bytes_per_s)).sum(), list.iter().map(|f| r0(f.write_bytes_per_s)).sum());
    row(f, i.x, yy, i.w, &[sp("FS I/O ", s(DIM)), sp("↓ ", s(if live { AMBER } else { DIM })), sp(frate(rs, false), s(TXT)), sp(" ↑ ", s(if live { AMBER } else { DIM })), sp(frate(ws, false), s(TXT)), sp(format!(" · {} FS", list.len()), s(FAINT))]);
    yy += 1; spare -= 1; if spare > 0 { let smp = v.hist.get(H_FS); trend(f, i.x, yy, i.w, spare, &smp, wio(&smp), live, v.stale(), STOR); }
}
type Probe = (String, String, f64, Option<f64>, Option<f64>);
fn probes(sn: &Snapshot) -> Vec<Probe> {
    let mut v: Vec<Probe> = sn.temperatures.iter().map(|t| (probe_name(&t.label, &t.source), t.source.trim().to_string(), t.current_c, t.high_c, t.critical_c)).collect();
    if v.is_empty() { if let Some(t) = sn.cpu.temperature_c.filter(|x| x.is_finite()) { v.push(("CPU package".into(), "cpu".into(), t, None, None)); } }
    v
}
fn temp_panel(f: &mut Frame, r: Rect, v: &View, _wide: bool) {
    let ps = probes(v.snap); let (live, acq) = (v.live(), v.acq()); let hot = ps.iter().map(|p| p.2).filter(|x| x.is_finite()).fold(f64::NEG_INFINITY, f64::max);
    let mlv = if live && hot.is_finite() { temp_lv(hot) } else { Lv::Ok };
    let bd = if !live { BORDER } else { match mlv { Lv::Crit => CRIT, Lv::Warn => WARN, Lv::Ok => VIO_D } };
    let right = if ps.is_empty() || acq { String::new() } else if hot.is_finite() { format!("MAX {:.1}°C", hot) } else { "NO PROBE".into() };
    let Some(i) = panel(f, r, "▲ TEMPERATURES", &right, if !ps.is_empty() && live && mlv != Lv::Ok { lv_col(mlv) } else { DIM }, bd, if live { VIO } else { DIM }) else { return; };
    if i.w == 0 || i.h == 0 { return; }
    let (warn, crit) = (ps.iter().filter(|p| temp_lv(p.2) == Lv::Warn).count(), ps.iter().filter(|p| temp_lv(p.2) == Lv::Crit).count()); let nt = [
        vec![sp("LIMITS ", s(FAINT)), sp("HIGH ≥75°C", s(if live { WARN } else { DIM })), sp(" · ", s(FAINT)), sp("CRIT ≥85°C", s(if live { CRIT } else { DIM }))],
        vec![sp(format!("{} PROBES · {} HIGH · {} CRIT", ps.len(), warn, crit), s(FAINT))],
        vec![sp("HWMON + THERMAL_ZONE SOURCES", s(FAINT))],
    ]; let mut lines: Vec<Vec<(String, St)>> = Vec::new();
    if ps.is_empty() {
        lines.push(vec![sp("NO PROBE", s(DIM))]); if acq { lines.push(vec![sp("AWAITING THERMAL SAMPLE", s(FAINT))]); }
    } else {
        let mut order: Vec<usize> = (0..ps.len()).collect();
        order.sort_by(|&a, &b| { let (la, lb) = (if live { temp_lv(ps[a].2) } else { Lv::Ok }, if live { temp_lv(ps[b].2) } else { Lv::Ok }); lb.cmp(&la).then(ps[b].2.partial_cmp(&ps[a].2).unwrap_or(std::cmp::Ordering::Equal)) });
        let (mut cur, mut cw, mut placed) = (Vec::new(), 0usize, 0usize); for &idx in &order {
            let (lab, _, ct, _, _) = &ps[idx]; let col = if live { lv_col(temp_lv(*ct)) } else { DIM };
            let ts = if ct.is_finite() { format!("{:.1}°", ct) } else { "--".into() };
            let lab = trunc(lab, i.w.saturating_sub(5).max(1));
            let chip = 2 + lab.chars().count() + 1 + ts.chars().count(); let sep = if cur.is_empty() { 0 } else { 2 };
            if cw + sep + chip > i.w { if !cur.is_empty() { lines.push(std::mem::take(&mut cur)); cw = 0; if lines.len() >= i.h { break; } } if chip > i.w { break; } }
            if !cur.is_empty() { cur.push(sp("  ", s(TXT))); cw += 2; }
            cur.extend([sp("● ", s(col)), sp(lab, s(TXT)), sp(" ", s(TXT)), sp(ts, sb(col))]); cw += chip; placed += 1;
        }
        if !cur.is_empty() && lines.len() < i.h { lines.push(cur); }
        let left = ps.len().saturating_sub(placed); if left > 0 {
            let mark = format!(" +{left} more"); let n = lines.len(); if let Some(last) = lines.last_mut() {
                if sw(last) + mark.chars().count() <= i.w { last.push(sp(mark, s(AMBER))); }
                else if n < i.h { lines.push(vec![sp(format!("+{left} more probes"), s(AMBER))]); }
                else { *last = vec![sp(format!("+{left} more probes ({placed} shown)"), s(AMBER))]; }
            }
        }
    }
    for n in &nt { if lines.len() < i.h && sw(n) <= i.w { lines.push(n.clone()); } }
    notes(f, i, &lines);
}
fn batt_badge(cap: Option<f64>, live: bool) -> (String, St) {
    match cap {
        Some(c) => { let l = if live { bat_lv(c) } else { Lv::Ok }; (format!("{c:.1}%"), sb(if !live { DIM } else if l == Lv::Ok { CYAN } else { lv_col(l) })) }
        None => ("--".into(), s(DIM)),
    }
}
fn power_panel(f: &mut Frame, r: Rect, v: &View, wide: bool) {
    let p: &PowerStats = &v.snap.power; let (live, acq) = (v.live(), v.acq()); let bp = p.battery_pct.filter(|x| x.is_finite());
    let bl = if live && p.battery_present { bp.map(bat_lv).unwrap_or(Lv::Ok) } else { Lv::Ok };
    let bd = if !live { BORDER } else if bl == Lv::Crit { CRIT } else { TEAL_D };
    let (ac_r, ac_c) = match p.ac_online { Some(true) => ("AC ON", if live { OK } else { DIM }), Some(false) => ("AC OFF", if live { AMBER } else { DIM }), None => ("", DIM) };
    let Some(i) = panel(f, r, "◆ POWER · BATTERY & DRAW", ac_r, ac_c, bd, if live { TEAL } else { DIM }) else { return; };
    if i.w == 0 || i.h == 0 { return; }
    let w = i.w; let mut lines: Vec<Vec<(String, St)>> = Vec::new(); let mut extra: Vec<Vec<(String, St)>> = Vec::new(); if p.battery_present {
        let (bs, bst) = batt_badge(bp, live);
        lines.push(vec![sp("BAT ", s(DIM)), sp(bs, bst), sp(" · ", s(FAINT)), sp(p.battery_status.as_deref().map(str::trim).filter(|x| !x.is_empty()).unwrap_or("--"), s(TXT))]);
    } else {
        let (at, acl) = match p.ac_online { Some(true) => ("AC ONLINE", if live { OK } else { DIM }), Some(false) => ("AC OFFLINE", if live { AMBER } else { DIM }), None => ("AC --", FAINT) };
        lines.push(vec![sp("NO BATTERY", s(DIM)), sp(" · ", s(FAINT)), sp(at, s(acl))]);
    }
    let (dw_s, dw_c) = match p.power_draw_w.filter(|x| x.is_finite() && *x >= 0.0) {
        Some(wt) => (format!("{} · {}", fwatts(wt), p.power_source.as_deref().map(str::trim).filter(|x| !x.is_empty()).unwrap_or("probe")), TXT),
        None => ("-- · NO PROBE".into(), DIM),
    };
    lines.push(vec![sp("Draw ", s(DIM)), sp(dw_s, sb(dw_c))]); for b in &p.batteries {
        let name = if b.name.trim().is_empty() { "BAT" } else { b.name.trim() };
        let (cap, health) = (b.capacity_pct.filter(|x| x.is_finite()), b.health_pct.filter(|x| x.is_finite())); let (cs, cst) = batt_badge(cap, live);
        let mut ln = vec![sp(name, s(TXT)), sp(" ", s(TXT)), sp(cs, cst)];
        if wide && !b.status.trim().is_empty() { ln.extend([sp(" · ", s(FAINT)), sp(b.status.trim(), s(TXT))]); }
        if let Some(h) = health { ln.extend([sp(" h", s(FAINT)), sp(format!("{h:.1}%"), s(if live && h < 70.0 { AMBER } else { TXT }))]); }
        if let (Some(a), Some(f)) = (b.energy_now_wh.filter(|x| x.is_finite()), b.energy_full_wh.filter(|x| x.is_finite())) { ln.push(sp(format!(" {a:.2}/{f:.2}Wh"), s(DIM))); }
        lines.push(ln);
    }
    let emit_pack = |pre: &str, col: Rgb, items: &[String], out: &mut Vec<Vec<(String, St)>>| {
        for (k, t) in pack_lines(items, " · ", w.saturating_sub(4).max(8)).into_iter().enumerate() { out.push(vec![sp(if k == 0 { pre.to_string() } else { "    ".into() }, s(FAINT)), sp(t, s(col))]); }
    };
    if !p.sensors.is_empty() {
        let items: Vec<String> = p.sensors.iter().map(|x| format!("{} {}", trunc(&probe_name(&x.label, &x.source), 16), fwatts(x.watts))).collect();
        emit_pack("PWR ", TXT, &items, &mut lines);
    }
    let fans: Vec<String> = v.snap.fans.iter().map(|x| format!("{} {} rpm", trunc(&probe_name(&x.label, &x.source), 14), x.rpm)).collect();
    let rails: Vec<String> = v.snap.voltages.iter().map(|x| format!("{} {}", trunc(&probe_name(&x.label, &x.source), 14), fvolt(x.volts))).collect();
    if wide { emit_pack("FAN ", TEAL, &fans, &mut lines); emit_pack("VLT ", VIO, &rails, &mut lines); }
    else if !fans.is_empty() || !rails.is_empty() { let had = !fans.is_empty(); let mut it = fans; it.extend(rails); emit_pack(if had { "FAN " } else { "VLT " }, if had { TEAL } else { VIO }, &it, &mut lines); }
    if acq { extra.push(vec![sp("AWAITING POWER SAMPLE", s(FAINT))]); }
    if p.sensors.is_empty() { extra.push(vec![sp("POWER SENSORS --", s(FAINT))]); }
    if v.snap.fans.is_empty() && v.snap.voltages.is_empty() { extra.push(vec![sp("FANS -- · RAILS --", s(FAINT))]); }
    extra.push(vec![sp(format!("{} BAT · {} FAN · {} RAIL · {} PWR", p.batteries.len(), v.snap.fans.len(), v.snap.voltages.len(), p.sensors.len()), s(FAINT))]);
    if lines.len() > i.h { let hid = lines.len() - i.h.saturating_sub(1); lines.truncate(i.h.saturating_sub(1)); lines.push(vec![sp(format!("+{hid} more power details"), s(DIM))]); notes(f, i, &lines); return; }
    let top = lines.len(); for (k, ln) in lines.iter().enumerate() { row(f, i.x, i.y + k, i.w, ln); }
    let room = i.h - top; let en = extra.len().min(room); let th = room - en;
    if th > 0 {
        let smp = v.hist.get(H_BAT);
        if p.battery_present { trend(f, i.x, i.y + top, i.w, th, &smp, wave_range(&smp, 2.0, 0.03, Some(100.0)), live, v.stale(), TEAL); }
        else { wave(f, i.x, i.y + top, i.w, th, &[], (0.0, 1.0), true, FAINT); }
    }
    for (k, n) in extra.iter().take(en).enumerate() { row(f, i.x, i.y + top + th + k, i.w, n); }
}
fn has_proc(p: &ProcessStats) -> bool { !(p.total == 0 && p.running == 0 && p.sleeping == 0 && p.threads == 0 && p.top_cpu.is_empty() && p.top_mem.is_empty()) }
fn proc_name(p: &ProcessInfo, max: usize) -> String { let n = p.name.trim(); if n.is_empty() { format!("[{}]", p.pid) } else { trunc(n, max) } }
fn proc_summary(ps: &ProcessStats, w: usize) -> Vec<(String, St)> {
    let parts = [("proc", ps.total.to_string()), ("run", ps.running.to_string()), ("sleep", ps.sleeping.to_string()), ("thr", ps.threads.to_string())];
    let (mut out, mut used) = (Vec::new(), 0); for (k, (lab, val)) in parts.iter().enumerate() {
        let seg = val.chars().count() + 1 + lab.chars().count() + usize::from(k > 0) * 3; if k > 0 && used + seg > w { break; }
        if k > 0 { out.push(sp(" · ", s(FAINT))); }
        out.push(sp(val.clone(), s(TXT))); out.push(sp(" ", s(TXT))); out.push(sp(*lab, s(DIM))); used += seg;
    }
    out
}
fn proc_need(p: &ProcessStats) -> usize {
    if !has_proc(p) { return 5; }
    let cnt = |v: &Vec<ProcessInfo>| if v.is_empty() { 1 } else { v.len().min(6) };
    (3 + cnt(&p.top_cpu) + cnt(&p.top_mem) + 2).max(5)
}
fn proc_panel(f: &mut Frame, r: Rect, v: &View, _wide: bool) {
    let p = &v.snap.processes; let (live, acq) = (v.live(), v.acq()); let has = has_proc(p);
    let right = if has && !acq { format!("{} PROC · {} RUN", p.total, p.running) } else { String::new() };
    let Some(i) = panel(f, r, "◆ PROCESSES", &right, DIM, if live { PROC_D } else { BORDER }, if live { PROC } else { DIM }) else { return; };
    if i.w < 8 || i.h == 0 { return; }
    if !has || acq {
        let mut l = vec![vec![sp(if acq { "AWAITING PROCESS SAMPLE" } else { "NO PROCESS DATA" }, s(DIM))]];
        for n in if acq { ["PROC SCAN PENDING", "TOP LISTS PENDING"] } else { ["0 PROCESSES · 0 RUNNABLE · 0 THREADS", "TOP LISTS UNAVAILABLE"] } { if l.len() < i.h { l.push(vec![sp(n, s(FAINT))]); } }
        notes(f, i, &l); return;
    }
    row(f, i.x, i.y, i.w, &proc_summary(p, i.w)); if i.h == 1 { return; }
    let rows = i.h - 1; let (cc, mc) = (if live { ECG } else { DIM }, if live { CYAN } else { DIM }); let mut lines: Vec<Vec<(String, St)>> = Vec::new();
    if rows >= 5 {
        let budget = ((rows - 2) / 2).max(1); let cn = p.top_cpu.len().min(budget);
        let mn = p.top_mem.len().min(rows.saturating_sub(1 + if p.top_cpu.is_empty() { 1 } else { cn } + 1)); let nw = i.w.saturating_sub(17).max(4);
        let entry = |rank: usize, pr: &ProcessInfo, bymem: bool| -> Vec<(String, St)> {
            let c_ = if bymem { mc } else { cc };
            vec![sp(format!("{:>2}. ", rank + 1), s(FAINT)), sp(pad(&proc_name(pr, nw), nw, true), s(TXT)), sp(format!(" {:>5.1}%", pct(if bymem { pr.mem_pct } else { pr.cpu_pct })), sb(c_)), sp(format!(" {:>5}", fbytes(pr.mem_bytes as f64, true)), s(DIM))]
        };
        for (hdr, col, items, n, bymem) in [("TOP CPU", cc, &p.top_cpu, cn, false), ("TOP MEM", mc, &p.top_mem, mn, true)] {
            if lines.len() >= rows { break; }
            lines.push(vec![sp(hdr, sb(col)), sp(format!("  {n}/{} · {} · RSS", items.len(), if bymem { "%MEM" } else { "%CPU" }), s(FAINT))]);
            if items.is_empty() { lines.push(vec![sp("  NO DATA", s(FAINT))]); } else { for (k, pr) in items.iter().take(n).enumerate() { lines.push(entry(k, pr, bymem)); } }
        }
        if lines.len() < rows { lines.push(vec![sp(format!("TOP {cn}/{} CPU · TOP {mn}/{} MEM · {} THREADS", p.top_cpu.len(), p.top_mem.len(), p.threads), s(FAINT))]); }
    } else {
        let lim = i.w.saturating_sub(8).clamp(6, 22);
        let mk = |v: &Vec<ProcessInfo>, col: Rgb, f: fn(&ProcessInfo) -> f64| -> Vec<(String, String, Rgb)> { v.iter().map(|x| (proc_name(x, lim), format!("{:.1}%", pct(f(x))), col)).collect() };
        let (cpu, mem) = (mk(&p.top_cpu, cc, |x| x.cpu_pct), mk(&p.top_mem, mc, |x| x.mem_pct));
        let cmax = rows.div_ceil(2).max(1); let mmax = rows.saturating_sub(cmax).max(1); lines = pack_proc("CPU", cc, &cpu, i.w, cmax.min(rows));
        let room = rows.saturating_sub(lines.len()); if room > 0 { lines.extend(pack_proc("MEM", mc, &mem, i.w, mmax.min(room))); }
        if lines.len() < rows { lines.push(vec![sp(format!("{} PROCESSES · {} RUNNABLE · {} THREADS", p.total, p.running, p.threads), s(FAINT))]); }
    }
    for (k, ln) in lines.iter().take(rows).enumerate() { row(f, i.x, i.y + 1 + k, i.w, ln); }
}
fn pack_proc(label: &str, lc: Rgb, entries: &[(String, String, Rgb)], width: usize, max_lines: usize) -> Vec<Vec<(String, St)>> {
    let mut out = Vec::new(); let mut idx = 0; if max_lines == 0 { return out; }
    if entries.is_empty() { return vec![vec![sp(format!("{label} --"), s(FAINT))]]; }
    while idx < entries.len() && out.len() < max_lines {
        let first = out.is_empty(); let mut line = vec![sp(if first { format!("{label} ") } else { "    ".into() }, s(if first { lc } else { TXT }))];
        let mut used = if first { label.chars().count() + 1 } else { 4 }; let mut added = 0; while idx < entries.len() {
            let (name, val, vc) = &entries[idx]; let sepw = if added > 0 { 3 } else { 0 };
            let fixed = used + sepw + 1 + val.chars().count(); let room = width.saturating_sub(fixed);
            if room == 0 || (added > 0 && name.chars().count() > room && fixed + 1 > width) { break; }
            let nt = trunc(name, room.min(name.chars().count()).max(1)); if added > 0 { line.push(sp(" · ", s(FAINT))); }
            line.push(sp(nt.clone(), s(TXT))); line.push(sp(" ", s(TXT))); line.push(sp(val.clone(), sb(*vc)));
            used = fixed + nt.chars().count(); added += 1; idx += 1; if used + 4 > width { break; }
        }
        out.push(line);
    }
    out
}
fn guard(f: &mut Frame, w: usize, h: usize) {
    f.fill(0, 0, w, h, g(TXT, BG)); let size = format!("current size: {w}×{h}");
    let lines: [(&str, St); 3] = [("TERMINAL TOO SMALL — MIN 80×24", gb(RED, BG)), ("resize the window, or press q to quit", g(DIM, BG)), (&size, g(DIM, BG))];
    let y0 = h.saturating_sub(3) / 2; for (k, (t, st)) in lines.iter().enumerate() {
        if y0 + k >= h { break; }
        let tw = t.chars().count(); if tw <= w { row(f, w.saturating_sub(tw) / 2, y0 + k, tw, &[sp(*t, *st)]); } else { row(f, 0, y0 + k, w, &[sp(trunc(t, w), *st)]); }
    }
}
fn build_frame(app: &App, w: usize, h: usize, now: u64) -> Frame {
    let mut f = Frame::new(w, h); if w < MINSZ.0 || h < MINSZ.1 { guard(&mut f, w, h); return f; }
    let sn = &app.snap; let st = feed(now, sn.timestamp, sn.interval_ms); let alarms: &[Alarm] = if st == Feed::Live { &app.alarms } else { &[] };
    let v = View { snap: sn, hist: &app.hist, st, now, alarms };
    let blink = (now / 500) % 2 == 0;
    status_bar(&mut f, 0, &v, blink); alarm_strip(&mut f, 1, &v, blink); footer(&mut f, h - 1, &v); let wide = w >= 118 && h >= 32;
    let hh = if wide { ((h as f64 * 0.31) as usize).clamp(12, 16).min(h.saturating_sub(14)) } else { ((h as f64 * 0.42) as usize).clamp(9, 15).min(h.saturating_sub(11)) };
    let (a, rest) = hs(rc(0, 2, w, hh), w * 43 / 100); let (b, c) = hs(rest, w * 28 / 100);
    cpu_panel(&mut f, a, &v); mem_panel(&mut f, b, &v); net_panel(&mut f, c, &v);
    let lower = rc(0, 2 + hh, w, h - 3 - hh); let lh = lower.h; let (left, right) = hs(lower, w * 55 / 100); if wide {
        let (t_r, st_r) = vs(left, 6); temp_panel(&mut f, t_r, &v, true); storage_panel(&mut f, st_r, &v, true);
        let (pr_r, p_r) = vs(right, proc_need(&sn.processes).min(lh.saturating_sub(8).max(5)));
        proc_panel(&mut f, pr_r, &v, true); power_panel(&mut f, p_r, &v, true);
    } else {
        let (st_r, t_r) = vs(left, ((lh * 55 + 50) / 100).clamp(5, lh.saturating_sub(4).max(5)));
        storage_panel(&mut f, st_r, &v, false); temp_panel(&mut f, t_r, &v, false);
        let (p_r, pr_r) = vs(right, ((lh * 52 + 50) / 100).clamp(5, lh.saturating_sub(4).max(5)));
        power_panel(&mut f, p_r, &v, false); proc_panel(&mut f, pr_r, &v, false);
    }
    f
}
/// Run the terminal bedside monitor until `q`, `Esc` or `Ctrl-C`. Restores the terminal on exit.
pub fn run(shared: Arc<RwLock<Snapshot>>) -> Result<(), String> {
    let term = Term::enter()?; let mono = std::env::var_os("NO_COLOR").map(|v| !v.is_empty()).unwrap_or(false);
    let mut app = App::new(); let mut drawn: Option<((usize, usize), u8, Feed)> = None;
    loop {
        let new = app.refresh(&shared); let sz = tty_size(); let now = unix_ms(); let st = feed(now, app.snap.timestamp, app.snap.interval_ms);
        let blink_need = st != Feed::Live || app.alarms.iter().any(|a| a.crit); let phase = if blink_need { ((now / 500) % 2) as u8 } else { 0 };
        let sig = (sz, phase, st); if new || drawn != Some(sig) { let frame = build_frame(&app, sz.0, sz.1, now); term.draw(&frame, mono)?; drawn = Some(sig); }
        if term.key(TICK_MS)? { break; }
    }
    drop(term); Ok(())
}#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NetworkStats;
    const NOW: u64 = 1_798_416_000_000 + 500; // sample snapshot timestamp + 0.5 s
    fn snap() -> Snapshot {
        let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/docs/sample_snapshot.json")).expect("sample snapshot"); serde_json::from_str(&raw).expect("parse sample snapshot")
    }
    fn app_for(sn: &Snapshot) -> App {
        let mut a = App::new(); a.hist.snapshot(sn); a.alarms = collect_alarms(sn); a.snap = sn.clone(); a.seen = Some(sn.timestamp); a
    }
    fn with_hist(sn: &Snapshot, f: impl Fn(f64) -> [f64; 5]) -> App {
        let mut a = app_for(sn); let mut h = Hist::new(); for i in 0..60u64 { let t = i as f64; h.push(sn.timestamp - 59 + i, f(t), 1000); } a.hist = h; a
    }
    fn active(sn: &Snapshot) -> App {
        with_hist(sn, |t| [23.0 + (t * 0.5).sin() * 15.0, 70.5 + (t * 0.3).sin() * 0.5, 60_000.0 + (t * 0.6).sin() * 30_000.0, 500_000.0 + (t * 0.4).sin() * 300_000.0, 96.0 + (t * 0.25).sin() * 2.0])
    }
    fn text(app: &App, w: usize, h: usize, now: u64) -> String { build_frame(app, w, h, now).text() }
    fn blanks(t: &str) -> Vec<String> {
        t.lines().filter(|ln| { ln.starts_with('│') && ln.ends_with('│') && ln.chars().count() >= 4 && { let p: Vec<&str> = ln.split('│').collect(); p[1..p.len() - 1].iter().step_by(2).any(|s| s.trim().is_empty()) } }).map(str::to_string).collect()
    }
    #[test]
    fn formatters_bytes_rates_time_and_truncation() {
        assert_eq!((fbytes(0.0, false), fbytes(3_777_667_072.0, false), fbytes(3_777_667_072.0, true)), ("0 B".into(), "3.52 GiB".into(), "3.52G".into()));
        assert_eq!((frate(56_110.4, false), frate(18_432_000.0, true), frate_t(54_820.4)), ("54.8 KiB/s".into(), "17.6M".into(), "54K".into()));
        assert_eq!((fuptime(0), fuptime(86_400 * 3 + 7_200), fuptime(3_600)), ("0s".into(), "3d 2h".into(), "1h 00m".into()));
        assert_eq!((fms(3.7), fms(1500.0), fclock(0), fclock(1_700_000_000)), ("3.7ms".into(), "1.50s".into(), "--:--:-- UTC".into(), "22:13:20 UTC".into()));
        assert_eq!((ftemp(53.04), ffreq(Some(1896.0)), ffreq(None), fwatts(12.4), fvolt(12.035)), ("53.0°C".into(), "1.90GHz".into(), "--".into(), "12.4 W".into(), "12.04 V".into()));
        assert_eq!((trunc("hello world", 8), trunc("żółć-ąę", 4), trunc("abc", 0), trunc("abc", 1)), ("hello w…".into(), "żół…".into(), "".into(), "…".into()));
        assert_eq!((pad("ab", 4, true), pad("ab", 4, false), short_os("Ubuntu 22.04.5 LTS"), short_kern("5.15.0-208-generic")), ("ab  ".into(), "  ab".into(), "Ubuntu 22.04.5".into(), "5.15.0-208".into()));
    }
    #[test]
    fn thresholds_match_clinical_rules() {
        assert_eq!((temp_lv(74.9), temp_lv(75.0), temp_lv(84.9), temp_lv(85.0), temp_lv(f64::NAN)), (Lv::Ok, Lv::Warn, Lv::Warn, Lv::Crit, Lv::Ok));
        assert_eq!((cpu_lv(89.9), cpu_lv(90.0), bat_lv(15.0), bat_lv(15.1), bat_lv(f64::NAN)), (Lv::Ok, Lv::Crit, Lv::Crit, Lv::Ok, Lv::Ok));
        assert_eq!((fs_lv(89.9), fs_lv(90.0), fs_lv(94.9), fs_lv(95.0), fs_lv(f64::NAN)), (Lv::Ok, Lv::Warn, Lv::Warn, Lv::Crit, Lv::Ok));
    }
    #[test]
    fn alarms_sort_crit_first_and_fallback_temp() {
        let q = snap(); let a = collect_alarms(&q); assert_eq!(a.len(), 1); assert!(!a[0].crit); assert_eq!(a[0].text, "/media/ssd 91.5% used");
        let mut h = q.clone(); h.cpu.usage_pct = 95.0; h.memory.used_pct = 92.0; h.temperatures[0].current_c = 88.0; h.temperatures[2].current_c = 76.0; h.filesystems[2].used_pct = 96.0; h.power.battery_pct = Some(10.0);
        let a = collect_alarms(&h); assert_eq!(a.iter().filter(|x| x.crit).count(), 5); assert!(a.first().unwrap().crit && !a.last().unwrap().crit);
        for n in ["Package id 0 88.0°C", "Core 1 76.0°C", "CPU 95.0%", "MEM 92.0%", "/media/ssd 96.0% used", "BAT 10.0%"] { assert!(a.iter().any(|x| x.text == n), "missing {n}"); }
        let mut d = Snapshot::default(); d.cpu.temperature_c = Some(90.0); let a = collect_alarms(&d); assert_eq!((a.len(), a[0].crit, a[0].text.as_str()), (1, true, "CPU TEMP 90.0°C"));
    }
    #[test]
    fn stale_detection_ages_whole_second_timestamps() {
        assert!(is_stale(0, 0, 1000)); assert_eq!(feed(0, 0, 1000), Feed::Acq);
        assert!(!is_stale(103_999, 100, 1000) && is_stale(104_000, 100, 1000) && feed(104_000, 100, 1000) == Feed::Stale && feed(100_000, 100, 1000) == Feed::Live);
        assert!(!is_stale(102_499, 100, 500) && is_stale(102_500, 100, 500) && !is_stale(100_900, 100, 250) && is_stale(101_751, 100, 250));
        assert_eq!((age_s(100_000, 100), age_s(110_000, 100), age_s(500, 0)), (0, 10, 0));
    }
    #[test]
    fn history_ring_caps_resets_and_sanitises() {
        let mut h = Hist::new(); assert!(!h.push(0, [1.0; 5], 1000));
        for i in 0..115u64 { assert!(h.push(1000 + i, [(i % 80) as f64, 50.0, i as f64 * 10.0, f64::NAN, (50 + i % 50) as f64], 1000)); }
        assert_eq!(h.get(H_CPU).len(), 90); assert_eq!((h.get(H_CPU)[0], *h.get(H_CPU).last().unwrap()), (25.0, 34.0)); assert_eq!((*h.get(H_NET).last().unwrap(), *h.get(H_FS).last().unwrap(), *h.get(H_BAT).last().unwrap()), (1140.0, 0.0, 64.0));
        h.push(2000, [150.0, -3.0, 5.0, 7.0, 95.0], 1000); assert_eq!((h.get(H_CPU).len(), h.get(H_CPU)[0], h.get(H_MEM)[0], h.get(H_BAT)[0]), (1, 100.0, 0.0, 95.0));
        for i in 0..3u64 { h.push(2001 + i, [1.0; 5], 1000); } h.push(1990, [1.0; 5], 1000); assert_eq!(h.get(H_CPU).len(), 1);
        let s = snap(); let mut h2 = Hist::new(); assert!(h2.snapshot(&s)); assert!(h2.get(H_FS)[0] > 0.0 && h2.get(H_NET)[0] > 50_000.0);
    }
    #[test]
    fn wave_range_keeps_idle_history_dynamic() {
        assert_eq!(wave_range(&[], 3.0, 0.06, Some(100.0)), (0.0, 1.0));
        let cpu: Vec<f64> = (0..60).map(|i| 4.0 + 5.0 * ((i as f64) * 0.3).sin().abs()).collect();
        let (lo, hi) = wcpu(&cpu); assert!(lo <= 4.0 && hi <= 100.0 && 5.0 / (hi - lo) > 0.7, "{lo} {hi}");
        let (lo, hi) = wcpu(&[5.0; 30]); assert!(((5.0 - lo) / (hi - lo) - 0.5).abs() < 0.01);
        let (lo, hi) = wcpu(&[0.0; 20]); assert_eq!((lo, wave_y(0.0, lo, hi, 8)), (0.0, 7));
        let mem: Vec<f64> = (0..90).map(|i| 70.2 + 0.6 * (i as f64 / 89.0)).collect();
        let (lo, hi) = wmem(&mem); assert!(lo <= 70.2 && hi > 70.6 && (70.8f64.min(hi) - 70.2) / (hi - lo) > 0.8);
        let net: Vec<f64> = (0..60).map(|i| 500.0 + 100.0 * ((i as f64) * 0.4).sin()).collect(); let (lo, hi) = wnet(&net); assert!(200.0 / (hi - lo) > 0.7);
        let mut noisy = vec![1000.0; 80]; noisy.push(50_000.0); for (i, v) in noisy.iter_mut().take(80).enumerate() { *v += (i % 7) as f64 * 20.0; }
        let (lo, hi) = wnet(&noisy); assert!(hi < 10_000.0 && wave_y(50_000.0, lo, hi, 8) == 0);
        let (lo, hi) = wmem(&[100.0; 30]); assert!(hi <= 100.0 && lo < 100.0 && wave_y(100.0, lo, hi, 8) == 0);
    }
    #[test]
    fn wave_math_and_braille_rendering() {
        assert_eq!((wave_y(0.0, 0.0, 100.0, 12), wave_y(100.0, 0.0, 100.0, 12), wave_y(50.0, 0.0, 100.0, 11), wave_y(250.0, 0.0, 100.0, 12), wave_y(f64::NAN, 0.0, 100.0, 12)), (11, 0, 5, 0, 11));
        let up = [0.0, 100.0]; for (c, e) in [0.0, 25.0, 50.0, 75.0, 100.0].iter().enumerate() { assert!((sample_at(&up, c, 5) - e).abs() < 1e-9); }
        let down = [1.0, 90.0, 2.0, 3.0, 99.0]; assert_eq!((sample_at(&down, 0, 2), sample_at(&down, 1, 2), sample_at(&[], 0, 5)), (90.0, 99.0, 0.0));
        let mut fr = Frame::new(12, 3); wave(&mut fr, 0, 0, 12, 3, &[0.0, 100.0, 0.0, 100.0], (0.0, 100.0), false, ECG);
        let br = |fr: &Frame, y: usize| fr.c[y * fr.w..(y + 1) * fr.w].iter().filter(|c| ('\u{2800}'..='\u{28FF}').contains(&c.ch)).count();
        assert!(br(&fr, 0) > 0 && br(&fr, 1) > 0 && fr.c[0].st.fg == ECG, "series must hit top and bottom braille rows");
        let mut fl = Frame::new(8, 2); wave(&mut fl, 0, 0, 8, 2, &[50.0], (0.0, 100.0), true, RED_D); assert!(br(&fl, 0) + br(&fl, 1) > 0);
        wave(&mut fr, 0, 0, 0, 0, &[1.0], (0.0, 1.0), false, ECG);
    }
    #[test]
    fn core_grid_is_labelled_and_summarises_overflow() {
        let cs = |n: usize| (0..n).map(|i| CoreStats { id: i, usage_pct: 10.0 * (i as f64 + 1.0), frequency_mhz: None }).collect::<Vec<_>>();
        let txt = |ls: &[Vec<(char, St)>]| ls.iter().map(|l| l.iter().map(|(c, _)| *c).collect::<String>()).collect::<Vec<_>>();
        let r4 = txt(&core_lines(&cs(4), 32, 2, true)); assert_eq!(r4.len(), 2); assert!(r4[0].contains("C0 ") && r4[0].contains("10%") && r4[0].contains("C1 ") && r4[1].contains("C2 ") && r4[1].contains("40%"), "{r4:?}");
        let r6 = txt(&core_lines(&cs(6), 32, 2, true)); assert!(r6.concat().contains("C5") && !r6.concat().contains("cores"), "{r6:?}");
        let r8 = txt(&core_lines(&cs(8), 32, 2, true)); assert!(r8.len() == 2 && r8[1].contains("+3 cores") && !r8.concat().contains("C5"), "{r8:?}");
        let rw = txt(&core_lines(&cs(3), 65, 3, true)); assert!(rw.len() == 2 && rw[0].chars().count() >= 60, "{rw:?}");
        assert!(core_lines(&[], 32, 2, true).is_empty());
    }
    #[test]
    fn guard_and_tiny_frames() {
        let q = snap(); let app = app_for(&q);
        let t = text(&app, 40, 12, NOW); assert!(t.contains("TERMINAL TOO SMALL — MIN 80×24") && t.contains("current size: 40×12"), "{t}");
        assert!(text(&app, 79, 24, NOW).contains("TERMINAL TOO SMALL") && text(&app, 80, 23, NOW).contains("TERMINAL TOO SMALL"));
        for (w, h) in [(0, 0), (1, 1), (10, 3), (29, 5)] { let _ = build_frame(&app, w, h, NOW); }
        let mut fr = Frame::new(3, 1); assert_eq!(fr.put(0, 0, 3, "żółć-test", s(TXT)), 3); assert_eq!(fr.text(), "żół");
    }
    #[test]
    fn render_80x24_sample_has_all_sections_and_no_blank_rows() {
        let s = snap(); let app = active(&s); let t = text(&app, 80, 24, NOW);
        for n in ["STATY CICU", "ubuntu", "BED 01", "00:00:00 UTC", "MONITORING", "q quit", "CPU · LEAD II", "SpO2 · MEMORY", "RESP · NETWORK", "2/3", "enp0s25", "tailsca…", "STORAGE", "91.5%", "TEMPERATURES", "POWER · BATTERY", "PROCESSES", "Used 2.49G/3.52G", "C0 ", "31%", "1.90GHz", "53.0°C", "fan1", "firefox", "scan 3.7ms", "load 2.42 1.82 1.11", "21d 11h", "ALARM", "WARN"] {
            assert!(t.contains(n), "missing {n:?}:\n{t}");
        }
        assert!(!t.contains("wlp3s0"), "{t}"); assert!(blanks(&t).is_empty(), "{:?}\n{t}", blanks(&t));
    }
    #[test]
    fn render_wide_layouts_fill_borders() {
        let s = snap(); let app = active(&s);
        for (w, h) in [(118, 32), (120, 36), (140, 40), (160, 48), (200, 60)] {
            let t = text(&app, w, h, NOW);
            for n in ["CPU · LEAD II", "SpO2 · MEMORY", "RESP · NETWORK", "3 IF", "STORAGE", "TEMPERATURES", "POWER · BATTERY", "PROCESSES", "TOP CPU", "TOP MEM", "x86_64"] { assert!(t.contains(n), "{w}x{h} missing {n:?}:\n{t}"); }
            assert!(blanks(&t).is_empty(), "{w}x{h} blank rows:\n{:?}\n{t}", blanks(&t));
        }
    }
    #[test]
    fn idle_history_waveforms_span_wave_rows_at_80x24() {
        let s = snap(); let app = with_hist(&s, |t| [7.0 + (t * 0.5).sin() * 1.2, 71.85 + (t * 0.35).sin() * 0.28, 650.0 + (t * 0.6).sin() * 240.0, 40_000.0, 96.0]);
        let fr = build_frame(&app, 80, 24, NOW);
        let br = |y: usize, x0: usize, x1: usize| (x0..=x1).filter(|&x| ('\u{2800}'..='\u{28FF}').contains(&fr.c[y * 80 + x].ch)).count();
        assert!(br(6, 1, 32) > 0 && br(7, 1, 32) > 0, "CPU idle strip must use both wave rows");
        assert!(br(6, 35, 54) > 0 && br(7, 35, 54) > 0, "memory strip must use both wave rows");
        assert!(br(7, 57, 78) > 0 && br(8, 57, 78) > 0, "network strip must use both wave rows");
        assert!(blanks(&fr.text()).is_empty(), "{:?}", blanks(&fr.text()));
    }
    #[test]
    fn acquiring_and_stale_states_show_leads_off() {
        let empty = Snapshot::default(); let app = app_for(&empty); let t = text(&app, 80, 24, 5_000);
        assert!(t.contains("LEADS OFF") && t.contains("ACQUIRING") && t.contains("--:--:-- UTC") && !t.contains("0.0%") && !t.contains("MONITORING"), "{t}");
        let s = snap(); let app = app_for(&s); let stale_now = s.timestamp * 1000 + 10_000; let t = text(&app, 80, 24, stale_now);
        assert!(t.contains("LEADS OFF") && t.contains("NO SAMPLE FOR 10s") && !t.contains("ALARM") && !t.contains("MONITORING"), "{t}");
        assert!(build_frame(&app, 80, 24, stale_now).c.iter().any(|c| ('\u{2800}'..='\u{28FF}').contains(&c.ch)), "flatline braille missing");
    }
    #[test]
    fn emit_truecolor_and_nocolor_mono() {
        let s = snap(); let fr = build_frame(&active(&s), 80, 24, NOW);
        let col = emit(&fr, false); assert!(col.contains("38;2;64;255;150") && col.contains("48;2;11;18;31") && col.starts_with("\x1b[1;1H") && col.contains("\x1b[24;1H"), "palette/cursor addressing missing");
        let mono = emit(&fr, true); assert!(!mono.contains("38;2") && !mono.contains("48;2") && !mono.contains("38;5") && !mono.contains("48;5"), "NO_COLOR must drop colour SGR");
        assert!(!emit(&Frame::new(2, 1), true).contains("38;"));
    }
    #[test]
    fn sparse_host_shows_placeholders_without_blank_panels() {
        let mut s = snap(); s.temperatures.clear(); s.cpu.temperature_c = None; s.cpu.per_core.clear(); s.fans.clear(); s.voltages.clear(); s.power = PowerStats::default(); s.filesystems.clear(); s.network = NetworkStats::default(); s.processes = ProcessStats::default();
        let app = with_hist(&s, |t| [6.0 + (t * 0.4).sin() * 2.0, 60.0 + (t * 0.3).sin(), 500.0 + (t * 0.5).sin() * 200.0, 40_000.0, 96.0]);
        let t = text(&app, 80, 24, NOW);
        for n in ["NO FILESYSTEMS", "NO PROBE", "NO BATTERY", "NO PROCESS DATA", "NO INTERFACES", "POWER SENSORS --", "FANS -- · RAILS --"] { assert!(t.contains(n), "missing {n:?}:\n{t}"); }
        assert!(blanks(&t).is_empty(), "{:?}\n{t}", blanks(&t));
    }
}
