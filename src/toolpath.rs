//! Toolpath and G-code generation. This is a direct port of the browser app's `build()`
//! so the two produce the same output for the same project.
use crate::i18n::{tr, tr_f, tr_n, tr_nf};
use crate::clip::{self, Path};
use crate::model::*;

const S: f64 = 1000.0;

#[derive(Debug, Clone)]
pub struct Move {
    pub from: [f64; 3],
    pub to: [f64; 3],
    pub cut: bool,
    /// Minutes, including the machine's time correction.
    pub dt: f64,
    /// The speed it is programmed at, mm/min (the machine's rapid rate for a rapid).
    pub feed: f64,
    /// The machine stands still before this move (the spindle starting, a dwell, a tool change): it starts from rest.
    pub stop: bool,
    /// 1-based pass number inside the operation (0 = approach).
    pub pass: usize,
    pub op: usize,
    /// Made with the operation's second tool (inlay operations use a V-bit and a flat end mill).
    pub alt: bool,
    /// Cut with the operation's third tool (the detail ball of a relief).
    pub det: bool,
    /// The flat lap that levels the floor after the ramped passes: part of the last pass, not a pass of its own.
    pub lap: bool,
}

impl Move {
    /// Which of the operation's tools cuts this move: 0 its tool, 1 its second tool, 2 its detail tool.
    pub fn which(&self) -> usize { if self.det { 2 } else { self.alt as usize } }
    /// The move's tool slot in the simulation (three per operation).
    pub fn slot(&self) -> usize { self.op * 3 + self.which() }
}

/// Where the generated toolpath leaves a holding tab uncut: the middle of the tab on the toolpath
/// and the direction of the path there. Lets the drawing show the tabs where they really are.
#[derive(Debug, Clone)]
pub struct TabMark {
    /// Index of the operation.
    pub op: usize,
    pub mid: [f64; 2],
    pub dir: [f64; 2],
}

/// The note for an operation without shapes, and whether a note is one (in the language in use: `pieces` and `split` drop them).
pub fn no_shapes_note(k: usize) -> String { tr_f("Op {n} has no shapes.", &[("n", &(k + 1))]) }
pub fn is_no_shapes_note(note: &str) -> bool {
    let t = tr("Op {n} has no shapes.");
    let (a, b) = t.split_once("{n}").unwrap_or((t, ""));
    note.len() > a.len() + b.len() && note.starts_with(a) && note.ends_with(b) && note[a.len()..note.len() - b.len()].chars().all(|c| c.is_ascii_digit())
}

#[derive(Debug, Clone)]
pub struct Output {
    pub lines: Vec<String>,
    pub moves: Vec<Move>,
    pub time_min: f64,
    pub cut_time_min: f64,
    pub cut_len_mm: f64,
    pub notes: Vec<String>,
    pub tab_marks: Vec<TabMark>,
}

impl Output {
    pub fn gcode(&self) -> String { self.lines.join("\n") }

    /// Where the estimated time goes, per operation (the index in the project's list): cutting moves, and moves between cuts.
    /// The time the moves do not account for is the wait for the spindle. Pauses for the operator and tool changes by hand
    /// take no time here, as in `time_min`. `n_ops` makes the list at least that long.
    pub fn timing(&self, n_ops: usize) -> Timing {
        let n = self.moves.iter().map(|m| m.op + 1).max().unwrap_or(0).max(n_ops);
        let mut ops = vec![OpTime::default(); n];
        for m in &self.moves {
            if m.cut { ops[m.op].cut += m.dt; } else { ops[m.op].travel += m.dt; }
        }
        let moved: f64 = ops.iter().map(|o| o.cut + o.travel).sum();
        Timing { ops, waits: (self.time_min - moved).max(0.0) }
    }
}

/// Minutes one operation takes: cutting, and moving between cuts (rapids, plunges, retracts).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OpTime { pub cut: f64, pub travel: f64 }
impl OpTime { pub fn total(&self) -> f64 { self.cut + self.travel } }

/// The estimated time, split up. `ops` plus `waits` add up to the output's `time_min`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Timing {
    pub ops: Vec<OpTime>,
    /// Minutes waiting for the spindle to come up to speed.
    pub waits: f64,
}

// ---------- number formatting identical to JavaScript's +n.toFixed(d) and String(n) ----------
pub fn to_fixed(v: f64, dec: usize) -> f64 {
    if !v.is_finite() { return v; }
    // Rust's own rounding is exact, and differs from JavaScript's only on an exact tie (half up there, half to even here). A tie needs
    // v * 2^(dec+1) to be a whole number, a test that is exact in floating point; everything else takes the short way, which is much
    // faster than writing 40 decimals (it matters for the hundreds of thousands of numbers of a 3D relief).
    if dec <= 15 && v.abs() < 1e15 && (v * 2f64.powi(dec as i32 + 1)).fract() != 0.0 {
        let s = format!("{:.*}", dec, v.abs());
        if let Ok(n) = s.replace('.', "").parse::<u128>() {
            let r = n as f64 / 10f64.powi(dec as i32);
            return if v < 0.0 { -r } else { r };
        }
    }
    to_fixed_exact(v, dec)
}

/// `to_fixed` the long way: the exact decimal expansion, rounded half up.
fn to_fixed_exact(v: f64, dec: usize) -> f64 {
    // a number this large has no fraction to round (and would overflow the integer below)
    if v.abs() >= 1e22 { return v; }
    let neg = v < 0.0;
    let s = format!("{:.40}", v.abs());
    let (ip, fp) = s.split_once('.').unwrap();
    let mut digits = String::from(ip);
    digits.push_str(&fp[..dec]);
    let next = fp.as_bytes()[dec];
    let mut n: u128 = digits.parse().unwrap();
    if next >= b'5' { n += 1; }
    let r = n as f64 / 10f64.powi(dec as i32);
    if neg { -r } else { r }
}
pub fn num(v: f64) -> String { if v == 0.0 { "0".into() } else { format!("{}", v) } }

// ---------- tool geometry ----------
#[derive(Debug, Clone, Copy)]
pub struct ToolGeo {
    pub r: f64, pub shape: ShapeKind, pub cone: bool, pub tn: f64,
    /// Depth at which the cutting edge reaches the full diameter (V-bits, tapers, ball noses).
    pub z_full: f64,
    /// Tip radius of a cone-shaped tool (0 = sharp).
    pub rt: f64,
    /// Arc profile bit: radius of the arc that forms the cutting edge, and whether it is concave.
    pub arc: f64,
    pub concave: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShapeKind { Flat, Ball, Bull, VBit, Engrave, Taper, Arc }

impl ShapeKind {
    pub fn parse(s: &str) -> Self {
        match s { "ball" => Self::Ball, "bull" => Self::Bull, "vbit" => Self::VBit, "engrave" => Self::Engrave, "taper" => Self::Taper, "arc" => Self::Arc, _ => Self::Flat }
    }
    pub fn label(self) -> &'static str {
        match self { Self::Flat => "Flat end mill", Self::Ball => "Ball nose", Self::Bull => "Bull nose", Self::VBit => "V-bit", Self::Engrave => "Engraving bit", Self::Taper => "Tapered ball nose", Self::Arc => "Arc profile bit" }
    }
}

impl ToolGeo {
    pub fn new(t: &Tool) -> Self {
        let r = t.dia / 2.0;
        let shape = ShapeKind::parse(&t.shape);
        let cone = matches!(shape, ShapeKind::VBit | ShapeKind::Engrave | ShapeKind::Taper);
        let ang = if t.angle != 0.0 { t.angle } else { 60.0 };
        let half = ang.clamp(10.0, 150.0) * std::f64::consts::PI / 360.0;
        let tn = half.tan();
        // the tip sphere has to fit inside the diameter
        let rt = if cone && t.tip.is_finite() { t.tip.clamp(0.0, r / half.cos()) } else { 0.0 };
        // the arc cannot be tighter than the bit is wide
        // a concave arc cannot be tighter than the bit is wide; a convex one smaller than the bit radius leaves a flat bottom
        let arc = if shape == ShapeKind::Arc {
            let a = if t.arc.is_finite() { t.arc } else { r };
            if t.concave { a.max(r) } else { a.max(0.05) }
        } else { 0.0 };
        let mut g = ToolGeo { r, shape, cone, tn, z_full: 0.0, rt, arc, concave: shape == ShapeKind::Arc && t.concave };
        g.z_full = if cone || matches!(shape, ShapeKind::Ball | ShapeKind::Arc) { g.rise(r) } else { 0.0 };
        g
    }
    /// Height of the cutting edge above the tip at distance `rho` from the axis (infinity beyond the tool).
    /// A cone with a tip radius is a cone ending in a sphere that touches it.
    pub fn rise(&self, rho: f64) -> f64 {
        if rho > self.r + 1e-12 { return f64::INFINITY; }
        let rho = rho.max(0.0);
        if self.cone {
            if self.rt <= 0.0 { return rho / self.tn; }
            let (sin_a, cos_a) = { let a = self.tn.atan(); (a.sin(), a.cos()) };
            let (rho_t, z_t) = (self.rt * cos_a, self.rt * (1.0 - sin_a));
            if rho <= rho_t { return self.rt - (self.rt * self.rt - rho * rho).max(0.0).sqrt(); }
            return z_t + (rho - rho_t) / self.tn;
        }
        if self.shape == ShapeKind::Ball { return self.r - (self.r * self.r - rho * rho).max(0.0).sqrt(); }
        if self.shape == ShapeKind::Arc {
            let rs = self.arc;
            let sag = |u: f64| rs - (rs * rs - u * u).max(0.0).sqrt();
            // convex: part of a sphere; concave: the same arc turned over, flaring out towards the rim
            if self.concave { return sag(self.r) - sag(self.r - rho); }
            // flat bottom of radius r - rs when the arc is tighter than the bit
            let flat = (self.r - rs).max(0.0);
            return sag((rho - flat).max(0.0));
        }
        0.0
    }
    /// Radius of the cutting edge at the surface when the tip is `d` below it.
    pub fn r_at(&self, d: f64) -> f64 {
        let d = d.max(0.0);
        if self.cone {
            if self.rt <= 0.0 { return self.r.min(d * self.tn); }
            let (sin_a, cos_a) = { let a = self.tn.atan(); (a.sin(), a.cos()) };
            let (rho_t, z_t) = (self.rt * cos_a, self.rt * (1.0 - sin_a));
            let r = if d <= z_t { (2.0 * self.rt * d - d * d).max(0.0).sqrt() } else { rho_t + (d - z_t) * self.tn };
            return r.min(self.r);
        }
        if self.shape == ShapeKind::Ball { return if d >= self.r { self.r } else { (2.0 * self.r * d - d * d).max(0.0).sqrt() }; }
        if self.shape == ShapeKind::Arc {
            // the profile only rises, so find where it reaches height d
            if d >= self.rise(self.r) { return self.r; }
            let (mut lo, mut hi) = (0.0, self.r);
            for _ in 0..50 { let mid = (lo + hi) / 2.0; if self.rise(mid) < d { lo = mid; } else { hi = mid; } }
            return (lo + hi) / 2.0;
        }
        self.r
    }
}

// ---------- emitter ----------
struct Em {
    g: Vec<String>, cur: [f64; 3], lf: Option<f64>, time: f64, tc: f64, pn: usize, oi: usize, lap: bool, pw: Option<(usize, usize, bool)>,
    moves: Vec<Move>, last_ring: Option<(f64, Vec<[f64; 2]>)>, link_ok: bool, troch_lines: Vec<(usize, usize)>, lastg: usize, alt: bool, det: bool, marks: Vec<TabMark>, lead_skipped: usize, helix_skipped: usize, ox: f64, oy: f64, zt: f64, ku: f64, imp: bool, rap: f64, tsc: f64, spin: f64, rates: crate::motion::Rates, capped: usize, marlin: bool,
}

impl Em {
    fn dec(&self) -> usize { if self.imp { 4 } else { 3 } }
    fn go(&mut self, c: &str, x: Option<f64>, y: Option<f64>, z: Option<f64>, fd: f64) {
        let x = x.unwrap_or(self.cur[0]);
        let y = y.unwrap_or(self.cur[1]);
        let z = z.unwrap_or(self.cur[2]);
        let mut s = c.to_string();
        if x != self.cur[0] { s += &format!(" X{}", num(to_fixed((x - self.ox) / self.ku, self.dec()))); }
        if y != self.cur[1] { s += &format!(" Y{}", num(to_fixed((y - self.oy) / self.ku, self.dec()))); }
        if z != self.cur[2] { s += &format!(" Z{}", num(to_fixed((z + self.zt) / self.ku, self.dec()))); }
        let is_cut = c == "G1";
        if is_cut && Some(fd) != self.lf {
            s += &format!(" F{}", num(to_fixed(fd / self.ku, if self.imp { 2 } else { 1 })));
            self.lf = Some(fd);
        }
        if s == c { return; }
        // the text says which pass a move belongs to, so what reads the text (the 3D replay) can label it
        // (a rapid ends the pass for the reader, so the next cut says its pass again)
        if !is_cut { self.pw = None; }
        if is_cut && self.pn > 0 && self.pw != Some((self.oi, self.pn, self.lap)) {
            self.g.push(format!("(Pass {}{})", self.pn, if self.lap { ", levelling lap" } else { "" }));
            self.pw = Some((self.oi, self.pn, self.lap));
        }
        // the machine stops where the text since the last move starts the spindle, waits, pauses or changes the tool
        let stop = self.g[self.lastg.min(self.g.len())..].iter().any(|l| l.starts_with('M') || l.starts_with("G4") || l.starts_with('T'));
        self.g.push(s);
        self.lastg = self.g.len();
        let dist = ((x - self.cur[0]).powi(2) + (y - self.cur[1]).powi(2) + (z - self.cur[2]).powi(2)).sqrt();
        let asked = if is_cut { fd } else { self.rap };
        let feed = crate::motion::cap_speed(&self.rates, asked, self.cur, [x, y, z]);
        if is_cut && feed < asked - 1e-6 { self.capped += 1; }
        let dt = dist / feed * self.tsc;
        self.moves.push(Move { from: self.cur, to: [x, y, z], cut: is_cut, dt, feed, stop, pass: self.pn, op: self.oi, alt: self.alt, det: self.det, lap: self.lap });
        self.time += dt;
        if is_cut { self.tc += dt; }
        self.cur = [x, y, z];
    }
    /// A stop for the operator. Marlin shows the text after M0 on its screen (it drops everything after a `;`), so it gets `M0 text`.
    fn stop(&mut self, mach: bool, msg: &str) {
        if self.marlin { self.g.push(marlin_stop(msg)); } else { self.g.push(stop_line(mach, msg)); }
    }
    /// The spindle starts at `rpm`: `M3 S`, or on a machine whose board has no spindle control, a stop that asks the operator to.
    fn spindle_on(&mut self, rpm: f64) {
        if self.marlin { self.g.push(marlin_stop(&format!("Start the spindle at {} rpm, then resume", num(rpm)))); } else { self.g.push(format!("M3 S{}", num(rpm))); }
    }
    /// The spindle stops: `M5`, or nothing here on a Marlin machine (the stop that follows says it, or `spindle_off_by_hand` does).
    fn spindle_off(&mut self) { if !self.marlin { self.g.push("M5".into()); } }
    /// Wait for the spindle to come up to speed (nothing when the machine's wait is 0). Counted in the time estimate.
    fn spin_wait(&mut self) {
        if self.spin > 0.0 {
            self.g.push(format!("G4 P{}", num(self.spin)));
            self.time += self.spin / 60.0;
        }
    }
}

// ---------- geometry helpers ----------
/// The parts of `cur` (a V-carve ring region at offset `d`) that are gone from `next` (the region `step` further in): thin parts of the shape that
/// died out between the two rings. Their middle is carved with finer steps, as rings at the depth that goes with their distance from the edge
/// (never deeper than the true distance, so it cannot cut too far). Parts too small for a 0.04 mm step are left to the V-bit's own width.
fn lost_parts(cur: &[Path], next: &[Path], step: f64, d: f64, geo: &ToolGeo, zmax: f64, dmax: f64) -> Vec<(Path, f64)> {
    let grown = if next.is_empty() { Vec::new() } else { off_raw(next, step * S) };
    let mut c = clip::boolean(clip::BoolKind::Difference, &clip::simplify_even_odd(cur), &grown);
    let mut out = Vec::new();
    let (mut s, mut st) = (0.0, step / 2.0);
    for _ in 0..40 {
        if st < 0.04 || d + s + st > dmax { break; }
        let n = off_raw(&c, -st * S);
        let q = clean_paths(&n);
        if q.is_empty() { st /= 2.0; continue; }
        c = n;
        s += st;
        let z = -geo.rise(d + s).min(zmax);
        for p in q { out.push((p, z)); }
    }
    out
}

/// The part of a flat floor that the flat end mill cannot reach: the corners it is too round for and the parts narrower than it is.
/// (The floor minus the floor opened by the cutter's radius.) Slivers a few hundredths of a millimetre wide are rounding noise, not floor.
fn floor_left(area: &[Path], r: f64) -> Vec<Path> {
    let reach = off_raw(&off_raw(area, -r * S), r * S);
    clip::boolean(clip::BoolKind::Difference, &clip::simplify_even_odd(area), &reach).into_iter().filter(|p| clip::area(p).abs() > 0.02 * S * S).collect()
}

/// V-bit rings that clear a flat piece of floor with the tip at the floor's depth `z`: the outline, then outlines stepping inwards, with
/// finer steps for the last bit so a narrow piece is carved right along its middle. The cone only cuts above its tip, so it never
/// goes below the floor.
fn floor_rings(piece: &[Path], step: f64, z: f64) -> Vec<(Path, f64)> {
    let mut out: Vec<(Path, f64)> = clean_paths(piece).into_iter().map(|p| (p, z)).collect();
    let (mut cur, mut st) = (piece.to_vec(), step);
    for _ in 0..4000 {
        let next = off_raw(&cur, -st * S);
        let q = clean_paths(&next);
        if q.is_empty() { st /= 2.0; if st < 0.02 { break; } continue; }
        cur = next;
        out.extend(q.into_iter().map(|p| (p, z)));
    }
    out
}

/// Offset without cleaning. Repeated offsets feed this uncleaned result into the next step, which keeps
/// cleaning error from adding up and avoids Clipper's very slow case of one huge inward offset that collapses a shape.
fn off_raw(region: &[Path], d: f64) -> Vec<Path> { clip::offset(region, d, S * 0.01) }
// Thinned to 0.02 mm of the true offset (Clipper's own `clean` let the error add up: chords 0.23 mm inside a large ellipse, so the tool cut into the part).
fn clean_paths(o: &[Path]) -> Vec<Path> { clip::thin(o, S * 0.02) }
fn off(region: &[Path], d: f64) -> Vec<Path> { clean_paths(&off_raw(region, d)) }

/// `gen` is the generation of a pocket ring: 0 for the rings next to the walls, 1 for the rings inside those, and so on.
struct Job {
    p: Path, closed: bool, pocket: bool, gen: usize, iv: Option<Option<Vec<[f64; 2]>>>,
    /// Trochoidal clearing: this ring is cut as a string of loops. `skin`: the last, plain ring along the walls. `entry`: a ring with no cleared
    /// ring beside it, so it is entered like the first ring of a pocket.
    troch: bool, skin: bool, entry: bool,
}

struct OpCtx<'a> {
    kind: &'a str, dia: f64, so: f64, plunge: f64, feed: f64, ramp: bool, rev: bool,
    /// Helical entry: the circle's diameter (% of the tool) and the steepest angle (degrees).
    helix: Option<(f64, f64)>,
    /// Adaptive clearing: the inner rings of a pocket have their corners rounded.
    adapt: bool,
    z0: f64, sz: f64, zs: Vec<f64>,
    tabs_on: bool, ztab: f64, tab_w: f64, tab_n: f64,
    /// Lead-in / lead-out arc radius in mm (0 = none).
    lead: f64,
    /// Feed in tight corners, as a fraction of the normal feed (0 = no slowing).
    slow: f64,
    /// Trochoidal clearing: loop radius and how far each loop moves on, mm.
    troch: Option<(f64, f64)>,
}

fn mk_jobs(c: &OpCtx, region: &[Path], closed: &[Path], open: &[Path], rm: f64) -> Vec<Job> {
    let mut jb = Vec::new();
    let r = rm * S;
    match c.kind {
        "online" => {
            for p in closed { jb.push(Job { p: p.clone(), closed: true, pocket: false, gen: 0, iv: None, troch: false, skin: false, entry: false }); }
            for p in open { jb.push(Job { p: p.clone(), closed: false, pocket: false, gen: 0, iv: None, troch: false, skin: false, entry: false }); }
        }
        "pocket" => {
            let st2 = c.dia * c.so / 100.0 * S;
            let mut cur = off_raw(region, -r);
            // trochoidal: the ring along the wall is where the tool is buried in the full width of the slot, so that ring is cut as loops (moved in
            // by the loop radius so the loops just reach the wall); the rings inside it are plain, as they only take a light stepover. A plain ring
            // along the wall goes last, for the scallops the loops leave and the corners. A pocket too narrow for the loops is cut with plain rings.
            if let Some((rl, _)) = c.troch {
                let first = off_raw(&cur, -rl * S);
                if !first.is_empty() {
                    for p in clean_paths(&cur) { jb.push(Job { p, closed: true, pocket: true, gen: 0, iv: None, troch: false, skin: true, entry: false }); }
                    for p in clean_paths(&first) { jb.push(Job { p, closed: true, pocket: true, gen: 1, iv: None, troch: true, skin: false, entry: true }); }
                    let mut ring = off_raw(&first, -st2);
                    let mut gen = 2usize;
                    while !ring.is_empty() && gen < 500 {
                        let q = clean_paths(&ring);
                        if q.is_empty() { break; }
                        for p in q { jb.push(Job { p, closed: true, pocket: true, gen, iv: None, troch: false, skin: false, entry: false }); }
                        gen += 1;
                        ring = off_raw(&ring, -st2);
                    }
                    return jb;
                }
            }
            for gen in 0..500 {
                if cur.is_empty() { break; }
                // adaptive: the rings inside the first round their corners (out, then back in, with round joins on the way in), so the tool
                // does not meet a sudden wedge of material where a ring turns sharply; the ring is never moved by more than a little
                let shown = if c.adapt && gen > 0 {
                    let k = (c.dia * S * 0.25).min(st2 * 4.0);
                    let opened = off_raw(&off_raw(&cur, -k), k);
                    // a part too thin to survive the rounding (a narrow finger of the pocket) keeps its own ring, so nothing is left uncut:
                    // the corners' slivers are within 0.42 k of the rounded outline, anything farther out is such a part
                    let grown = off_raw(&opened, 0.5 * k);
                    let mut all = opened;
                    all.extend(clip::boolean(clip::BoolKind::Difference, &clip::simplify_even_odd(&cur), &grown));
                    all
                } else { cur.clone() };
                let q = clean_paths(if shown.is_empty() { &cur } else { &shown });
                if q.is_empty() { break; }
                for p in q { jb.push(Job { p, closed: true, pocket: true, gen, iv: None, troch: false, skin: false, entry: false }); }
                cur = off_raw(&cur, -st2);
            }
        }
        _ => {
            let mut q = off(region, if c.kind == "outside" { r } else { -r });
            // Holes first, then ascending size, so a part is never freed before its holes are cut.
            q.sort_by(|a, b| {
                let (aa, ab) = (clip::area(a), clip::area(b));
                let (ka, kb) = (if aa < 0.0 { 0 } else { 1 }, if ab < 0.0 { 0 } else { 1 });
                ka.cmp(&kb).then(aa.abs().partial_cmp(&ab.abs()).unwrap_or(std::cmp::Ordering::Equal))
            });
            if c.kind == "inside" {
                q.sort_by(|a, b| clip::area(a).abs().partial_cmp(&clip::area(b).abs()).unwrap_or(std::cmp::Ordering::Equal));
            }
            for p in q { jb.push(Job { p, closed: true, pocket: false, gen: 0, iv: None, troch: false, skin: false, entry: false }); }
        }
    }
    jb
}

/// Where a job's cutting starts (mm): the first point of its path, or the last when the path is cut the other way round.
fn entry(j: &Job, rev: bool) -> [f64; 2] {
    let q = if rev && j.closed { j.p.last() } else { j.p.first() };
    q.map(|q| [q[0] as f64 / S, q[1] as f64 / S]).unwrap_or([0.0, 0.0])
}

fn dist2(a: [f64; 2], b: [f64; 2]) -> f64 { (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) }

/// The order in which to visit places so that each next one is the nearest to where the tool is (nearest neighbour). Returns indices.
fn nearest_order(starts: &[[f64; 2]], from: [f64; 2]) -> Vec<usize> {
    let mut left: Vec<usize> = (0..starts.len()).collect();
    let (mut out, mut at) = (Vec::with_capacity(starts.len()), from);
    while !left.is_empty() {
        let k = (0..left.len()).min_by(|&a, &b| dist2(starts[left[a]], at).partial_cmp(&dist2(starts[left[b]], at)).unwrap_or(std::cmp::Ordering::Equal)).unwrap();
        let i = left.remove(k);
        at = starts[i];
        out.push(i);
    }
    out
}

/// Which separate piece of the region each point lies in: the smallest region path that contains it (so rings of an island inside a hole
/// belong to the island, rings around a hole belong to the outline).
fn component_of(region: &[Path], pts: &[[f64; 2]]) -> Vec<usize> {
    let mut by_size: Vec<usize> = (0..region.len()).collect();
    by_size.sort_by(|&a, &b| clip::area(&region[a]).abs().partial_cmp(&clip::area(&region[b]).abs()).unwrap_or(std::cmp::Ordering::Equal));
    pts.iter().map(|p| by_size.iter().copied().find(|&i| inside_eo(std::slice::from_ref(&region[i]), p[0], p[1])).unwrap_or(usize::MAX)).collect()
}

/// Groups of consecutive indices that share a component, each group in its original order, groups in order of first appearance.
fn group_by_component(comp: &[usize]) -> Vec<Vec<usize>> {
    let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
    for (i, &c) in comp.iter().enumerate() {
        match groups.iter_mut().find(|g| g.0 == c) { Some(g) => g.1.push(i), None => groups.push((c, vec![i])) }
    }
    groups.into_iter().map(|g| g.1).collect()
}

/// Cuts the jobs of one operation. The order keeps the tool's travel short: a pocket goes region by region (each depth pass
/// starts at the region nearest to where the tool is), and profiles go nearest first, but never before something inside them (holes and
/// parts inside another part are cut before the part around them).
/// A pocket cuts each depth pass over all its rings; the other kinds cut all depths of one job, then the next.
/// The finishing pass of walls the depth passes left stock on: one pass at full depth when the tool's flutes are long enough for it,
/// otherwise at every depth again (each only takes the thin stock off).
#[allow(clippy::too_many_arguments)]
fn finish_pass(e: &mut Em, c: &OpCtx, fin: &mut [Job], region: &[Path], zs: &[f64], tool: &Tool, depth: f64, k: usize) {
    if fin.is_empty() { return; }
    let one = tool.flute > 0.0 && depth <= tool.flute + 1e-9;
    let fz: Vec<f64> = if one { zs.last().map(|z| vec![*z]).unwrap_or_default() } else { zs.to_vec() };
    e.g.push(format!("(Operation {}: finishing pass to size{})", k + 1, if one { ", full depth" } else { "" }));
    let guard: Vec<Path> = fin.iter().filter(|j| !j.pocket || j.gen == 0).map(|j| j.p.clone()).collect();
    run_jobs(e, c, fin, region, &fz, &guard);
}

/// The order in which one piece of a pocket's rings are cut: each ring right after the one next to it on the outside (its parent, the ring it
/// starts beside), so the tool can step on to it at depth. A ring always comes after its parent, which is all the plunging into the
/// parent's slot needs.
fn ring_order(jobs: &[Job], all: &[usize], rev: bool) -> Vec<usize> {
    // the plain ring along the walls (trochoidal clearing) comes last
    let skin: Vec<usize> = all.iter().copied().filter(|&i| jobs[i].skin).collect();
    let group: Vec<usize> = all.iter().copied().filter(|&i| !jobs[i].skin).collect();
    let group = &group[..];
    let n = group.len();
    let starts: Vec<[f64; 2]> = group.iter().map(|&i| entry(&jobs[i], rev)).collect();
    let paths: Vec<Vec<[f64; 2]>> = group.iter().map(|&i| path_f(&jobs[i].p, false, true)).collect();
    let near = |k: usize, from: [f64; 2]| if paths[k].len() > 1 { nearest_on_ring(&paths[k], from).2 } else { f64::INFINITY };
    let mut parent: Vec<Option<usize>> = vec![None; n];
    for j in 0..n {
        let g = jobs[group[j]].gen;
        let best = |cands: &mut dyn Iterator<Item = usize>| cands.map(|k| (k, near(k, starts[j]))).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(k, _)| k);
        parent[j] = best(&mut (0..j).filter(|&k| jobs[group[k]].gen + 1 == g)).or_else(|| best(&mut (0..j).filter(|&k| jobs[group[k]].gen < g)));
    }
    let mut kids: Vec<Vec<usize>> = vec![vec![]; n];
    let mut order = Vec::with_capacity(n);
    for j in 0..n { if let Some(k) = parent[j] { kids[k].push(j); } }
    let mut stack: Vec<usize> = (0..n).rev().filter(|&j| parent[j].is_none()).collect();
    while let Some(j) = stack.pop() {
        order.push(group[j]);
        for &k in kids[j].iter().rev() { stack.push(k); }
    }
    order.extend(skin);
    order
}

fn run_jobs(e: &mut Em, c: &OpCtx, jobs: &mut [Job], region: &[Path], zs: &[f64], guard: &[Path]) {
    if c.kind == "pocket" {
        let groups = if jobs.len() > 1 {
            let starts: Vec<[f64; 2]> = jobs.iter().map(|j| entry(j, c.rev)).collect();
            group_by_component(&component_of(region, &starts))
        } else { vec![(0..jobs.len()).collect()] };
        // the first ring cut in a piece has no cleared ring beside it, whatever its generation
        if !jobs.iter().any(|j| j.skin) { for g in &groups { if let Some(&f) = g.first() { jobs[f].gen = 0; } } }
        // the helical entry's room: inside the outermost rings, outside the rings around islands
        let g0: Vec<Path> = jobs.iter().filter(|j| j.gen == 0).map(|j| j.p.clone()).collect();
        let guard = &g0[..];
        let orders: Vec<Vec<usize>> = groups.iter().map(|g| if g.len() > 1 && g.len() <= 2000 { ring_order(jobs, g, c.rev) } else { g.clone() }).collect();
        for &z in zs {
            let order: Vec<usize> = if groups.len() > 1 {
                let gs: Vec<[f64; 2]> = groups.iter().map(|g| entry(&jobs[g[0]], c.rev)).collect();
                nearest_order(&gs, [e.cur[0], e.cur[1]])
            } else { (0..groups.len()).collect() };
            e.link_ok = true;
            for gi in order { for &ji in &orders[gi] { cut(e, c, &mut jobs[ji], &[z], guard); } }
            e.link_ok = false;
            if e.last_ring.take().is_some() { e.go("G0", None, None, Some(c.sz), 0.0); }
        }
        return;
    }
    // inside-before-outside: job i must wait for every other job whose start lies within it (only for profiles; a line has no inside)
    let n = jobs.len();
    if !(2..=600).contains(&n) || c.kind == "online" || c.kind == "drill" {
        for j in jobs.iter_mut() { cut(e, c, j, zs, guard); }
        return;
    }
    let starts: Vec<[f64; 2]> = jobs.iter().map(|j| entry(j, c.rev)).collect();
    let mut waits_for: Vec<Vec<usize>> = vec![vec![]; n];
    for i in 0..n {
        if !jobs[i].closed { continue; }
        for k in 0..n {
            if k != i && inside_eo(std::slice::from_ref(&jobs[i].p), starts[k][0], starts[k][1]) { waits_for[i].push(k); }
        }
    }
    let mut done = vec![false; n];
    for _ in 0..n {
        let at = [e.cur[0], e.cur[1]];
        let pick = (0..n).filter(|&i| !done[i] && waits_for[i].iter().all(|&k| done[k]))
            .min_by(|&a, &b| dist2(starts[a], at).partial_cmp(&dist2(starts[b], at)).unwrap_or(std::cmp::Ordering::Equal))
            // two paths that contain each other's start (overlapping shapes): the plain order breaks the tie
            .or_else(|| (0..n).find(|&i| !done[i]));
        let Some(i) = pick else { break };
        done[i] = true;
        cut(e, c, &mut jobs[i], zs, guard);
    }
}

fn path_f(p: &Path, rev: bool, closed: bool) -> Vec<[f64; 2]> {
    let mut v: Vec<[f64; 2]> = p.iter().map(|q| [q[0] as f64 / S, q[1] as f64 / S]).collect();
    if rev && closed { v.reverse(); }
    if closed { let a = v[0]; v.push(a); }
    v
}

fn tab_iv(e: &mut Em, c: &OpCtx, job: &mut Job, pts: &[[f64; 2]]) -> Option<Vec<[f64; 2]>> {
    if let Some(iv) = &job.iv { return iv.clone(); }
    let mut lp = 0.0;
    for i in 1..pts.len() { lp += (pts[i][0] - pts[i - 1][0]).hypot(pts[i][1] - pts[i - 1][1]); }
    let len = c.tab_w + c.dia;
    let n = (c.tab_n.round().max(1.0)).min((lp / (2.2 * len)).floor());
    if n < 1.0 { job.iv = Some(None); return None; }
    let mut iv = Vec::new();
    for q in 0..(n as usize) { let c0 = (q as f64 + 0.5) * lp / n; iv.push([c0 - len / 2.0, c0 + len / 2.0]); }
    for [a, b] in &iv { if let Some((mid, dir)) = point_at(pts, (a + b) / 2.0) { e.marks.push(TabMark { op: e.oi, mid, dir }); } }
    job.iv = Some(Some(iv.clone()));
    Some(iv)
}

/// Point and direction at distance `s` along a polyline.
fn point_at(pts: &[[f64; 2]], s: f64) -> Option<([f64; 2], [f64; 2])> {
    let mut cum = 0.0;
    for i in 1..pts.len() {
        let (a, b) = (pts[i - 1], pts[i]);
        let l = (b[0] - a[0]).hypot(b[1] - a[1]);
        if l > 0.0 && cum + l >= s - 1e-9 {
            let u = ((s - cum) / l).clamp(0.0, 1.0);
            return Some(([a[0] + (b[0] - a[0]) * u, a[1] + (b[1] - a[1]) * u], [(b[0] - a[0]) / l, (b[1] - a[1]) / l]));
        }
        cum += l;
    }
    None
}

fn tab_pass(e: &mut Em, c: &OpCtx, pts: &[[f64; 2]], z: f64, iv: &[[f64; 2]]) {
    let mut cum = vec![0.0];
    for i in 1..pts.len() { let l = cum[i - 1] + (pts[i][0] - pts[i - 1][0]).hypot(pts[i][1] - pts[i - 1][1]); cum.push(l); }
    let mut bps: Vec<(f64, bool)> = Vec::new();
    for [a, b] in iv { bps.push((*a, true)); bps.push((*b, false)); }
    let (mut bi, mut cur) = (0usize, false);
    e.go("G1", None, None, Some(c.z0 + z), c.plunge);
    for i in 1..pts.len() {
        while bi < bps.len() && bps[bi].0 <= cum[i] + 1e-9 {
            let (s, t) = bps[bi]; bi += 1;
            let d = cum[i] - cum[i - 1];
            let u = if d != 0.0 { (s - cum[i - 1]) / d } else { 0.0 };
            let x = pts[i - 1][0] + (pts[i][0] - pts[i - 1][0]) * u;
            let y = pts[i - 1][1] + (pts[i][1] - pts[i - 1][1]) * u;
            e.go("G1", Some(x), Some(y), Some(c.z0 + if cur { c.ztab } else { z }), c.feed);
            cur = t;
            e.go("G1", None, None, Some(c.z0 + if cur { c.ztab } else { z }), c.plunge);
        }
        e.go("G1", Some(pts[i][0]), Some(pts[i][1]), Some(c.z0 + if cur { c.ztab } else { z }), c.feed);
    }
}

/// Manual tabs: put each tab on the closest closed toolpath and turn it into a length interval along that path.
fn assign_manual_tabs(c: &OpCtx, jobs: &mut [Job], tabs: &[[f64; 2]], notes: &mut Vec<String>, pre: &str) {
    let polys: Vec<Vec<[f64; 2]>> = jobs.iter().map(|j| path_f(&j.p, c.rev, j.closed)).collect();
    let mut per_job: Vec<Vec<f64>> = vec![vec![]; jobs.len()];
    let mut skipped = 0;
    for t in tabs {
        let mut best: Option<(usize, f64, f64)> = None; // job, distance, position along the path
        for (ji, pts) in polys.iter().enumerate() {
            if !jobs[ji].closed { continue; }
            let mut cum = 0.0;
            for i in 1..pts.len() {
                let (a, b) = (pts[i - 1], pts[i]);
                let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
                let l = dx.hypot(dy);
                if l > 0.0 {
                    let u = (((t[0] - a[0]) * dx + (t[1] - a[1]) * dy) / (l * l)).clamp(0.0, 1.0);
                    let d = (t[0] - a[0] - u * dx).hypot(t[1] - a[1] - u * dy);
                    if best.is_none_or(|bb| d < bb.1) { best = Some((ji, d, cum + u * l)); }
                }
                cum += l;
            }
        }
        match best { Some((ji, d, s)) if d <= c.dia + 1.0 => per_job[ji].push(s), _ => skipped += 1 }
    }
    for (ji, ss) in per_job.into_iter().enumerate() {
        if ss.is_empty() { jobs[ji].iv = Some(None); continue; }
        let pts = &polys[ji];
        let lp: f64 = (1..pts.len()).map(|i| (pts[i][0] - pts[i - 1][0]).hypot(pts[i][1] - pts[i - 1][1])).sum();
        let len = (c.tab_w + c.dia).min(lp * 0.9);
        let mut iv: Vec<[f64; 2]> = Vec::new();
        for s in ss {
            let (a, b) = (s - len / 2.0, s + len / 2.0);
            if a < 0.0 { iv.push([0.0, b]); iv.push([lp + a, lp]); }
            else if b > lp { iv.push([a, lp]); iv.push([0.0, b - lp]); }
            else { iv.push([a, b]); }
        }
        iv.sort_by(|p, q| p[0].partial_cmp(&q[0]).unwrap());
        let mut merged: Vec<[f64; 2]> = Vec::new();
        for v in iv { match merged.last_mut() { Some(m) if v[0] <= m[1] => m[1] = m[1].max(v[1]), _ => merged.push(v) } }
        jobs[ji].iv = Some(Some(merged));
    }
    if skipped > 0 { notes.push(tr_nf(skipped as u64, "{pre}{n} manual tab is not on the outline, skipped.", "{pre}{n} manual tabs are not on the outline, skipped.", &[("pre", &pre)])); }
}

/// Even-odd test of a point (mm) against a set of closed paths.
pub(crate) fn inside_eo(paths: &[Path], x: f64, y: f64) -> bool {
    let (xi, yi) = (x * S, y * S);
    let mut c = false;
    for p in paths {
        let n = p.len();
        if n < 3 { continue; }
        let mut j = n - 1;
        for i in 0..n {
            let (a, b) = ([p[i][0] as f64, p[i][1] as f64], [p[j][0] as f64, p[j][1] as f64]);
            if (a[1] > yi) != (b[1] > yi) && xi < a[0] + (yi - a[1]) * (b[0] - a[0]) / (b[1] - a[1]) { c = !c; }
            j = i;
        }
    }
    c
}

/// A helix to enter a closed toolpath: a circle the tool centre follows, on the waste side and touching the path at its start, so the
/// spiral ends where the cut goes on. `guard` and `waste_inside` say where the tool centre may be, as for `make_lead`. The radius shrinks
/// until the circle fits; None if even `r_min` does not.
struct Helix { c: [f64; 2], r: f64, th0: f64, sign: f64 }

fn make_helix(pts: &[[f64; 2]], guard: &[Path], waste_inside: bool, r_max: f64, r_min: f64) -> Option<Helix> {
    let p0 = pts[0];
    let t = pts.iter().skip(1).find_map(|q| { let (dx, dy) = (q[0] - p0[0], q[1] - p0[1]); let l = dx.hypot(dy); (l > 1e-6).then_some([dx / l, dy / l]) })?;
    let ok = |q: [f64; 2]| inside_eo(guard, q[0], q[1]) == waste_inside;
    let l = [-t[1], t[0]];
    let n = if ok([p0[0] + l[0] * 0.2, p0[1] + l[1] * 0.2]) { l } else if ok([p0[0] - l[0] * 0.2, p0[1] - l[1] * 0.2]) { [-l[0], -l[1]] } else { return None };
    let mut r = r_max;
    while r >= r_min {
        // straight in from the path, or tilted away from it, for a start at a corner of the shape
        for deg in [0.0f64, 30.0, -30.0, 50.0, -50.0, 70.0, -70.0] {
            let (sn, cs) = deg.to_radians().sin_cos();
            let d = [n[0] * cs - n[1] * sn, n[0] * sn + n[1] * cs];
            let c = [p0[0] + d[0] * r, p0[1] + d[1] * r];
            // the circle passes through the start of the path, where the join is not judged, as in make_lead
            let fits = ok(c) && (0..32).all(|i| {
                let a = std::f64::consts::TAU * i as f64 / 32.0;
                let q = [c[0] + r * a.cos(), c[1] + r * a.sin()];
                (q[0] - p0[0]).hypot(q[1] - p0[1]) <= 0.3 || ok(q)
            });
            if fits {
                let rv = [p0[0] - c[0], p0[1] - c[1]];
                // turn the way the path goes on from the start
                let sign = if rv[0] * t[1] - rv[1] * t[0] > 0.0 { 1.0 } else { -1.0 };
                return Some(Helix { c, r, th0: rv[1].atan2(rv[0]), sign });
            }
        }
        r /= 2.0;
    }
    None
}

/// Points per turn of a circle of radius `r` mm, so the chords stay within 0.01 mm of it.
fn helix_steps(r: f64) -> usize { ((std::f64::consts::TAU / (2.0 * (1.0 - 0.01 / r.max(0.02)).clamp(-1.0, 1.0).acos()).clamp(0.1, 0.5)).ceil() as usize).max(12) }

/// A tangent arc to enter the cut and one to leave it, on the waste side of the toolpath.
struct Lead { s: [f64; 2], arc_in: Vec<[f64; 2]>, arc_out: Vec<[f64; 2]> }

/// `guard` is the set of toolpath outlines of the operation: the tool centre is on the waste side of them
/// where the even-odd test gives `waste_inside`. The radius shrinks until the arcs fit; None if even a small one does not.
fn make_lead(pts: &[[f64; 2]], guard: &[Path], waste_inside: bool, r_max: f64) -> Option<Lead> {
    let n = pts.len();
    if n < 4 { return None; }
    let p0 = pts[0];
    let dir = |a: [f64; 2], b: [f64; 2]| -> Option<[f64; 2]> {
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let l = dx.hypot(dy);
        if l < 1e-6 { None } else { Some([dx / l, dy / l]) }
    };
    let mut t_out = (1..n).find_map(|i| dir(p0, pts[i]))?;
    let mut t_in = (0..n - 1).rev().find_map(|i| dir(pts[i], p0))?;
    // on a smooth curve (a polygon with short edges) both arcs follow the true tangent; at a real corner each follows its own edge
    if t_in[0] * t_out[0] + t_in[1] * t_out[1] > 0.9 {
        let m = [t_in[0] + t_out[0], t_in[1] + t_out[1]];
        let l = m[0].hypot(m[1]);
        t_out = [m[0] / l, m[1] / l];
        t_in = t_out;
    }
    let ok = |q: [f64; 2]| inside_eo(guard, q[0], q[1]) == waste_inside;
    // the normal that points into the waste
    let side = |t: [f64; 2]| -> [f64; 2] {
        let l = [-t[1], t[0]];
        if ok([p0[0] + l[0] * 0.2, p0[1] + l[1] * 0.2]) { l } else { [-l[0], -l[1]] }
    };
    let (n_in, n_out) = (side(t_out), side(t_in));
    let mut r = r_max;
    while r >= 0.3 {
        let c_in = [p0[0] + n_in[0] * r, p0[1] + n_in[1] * r];
        let c_out = [p0[0] + n_out[0] * r, p0[1] + n_out[1] * r];
        let steps = 12;
        let mut arc_in = Vec::new();
        let mut arc_out = Vec::new();
        for i in 0..=steps {
            let a = std::f64::consts::FRAC_PI_2 * i as f64 / steps as f64;
            let (ca, sa) = (a.cos(), a.sin());
            arc_in.push([c_in[0] - t_out[0] * r * ca - n_in[0] * r * sa, c_in[1] - t_out[1] * r * ca - n_in[1] * r * sa]);
            arc_out.push([c_out[0] - n_out[0] * r * ca + t_in[0] * r * sa, c_out[1] - n_out[1] * r * ca + t_in[1] * r * sa]);
        }
        let (s, e) = (arc_in[0], arc_out[steps]);
        // right at the join the arcs hug the outline, within the polygon's own error, so those points are not judged
        let far = |q: &[f64; 2]| (q[0] - p0[0]).hypot(q[1] - p0[1]) > 0.3;
        let fits = arc_in[..steps].iter().chain(arc_out[1..].iter()).filter(|q| far(q)).all(|&q| ok(q))
            && (1..4).all(|i| { let u = i as f64 / 4.0; ok([e[0] + (s[0] - e[0]) * u, e[1] + (s[1] - e[1]) * u]) });
        if fits {
            arc_out.remove(0);
            arc_in.remove(0);
            return Some(Lead { s, arc_in, arc_out });
        }
        r /= 2.0;
    }
    None
}

/// A closed path (last point = first) started at the middle of its longest edge instead.
fn start_mid_edge(pts: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let n = pts.len() - 1;
    let long = (0..n).max_by(|&i, &j| { let l = |k: usize| (pts[k + 1][0] - pts[k][0]).hypot(pts[k + 1][1] - pts[k][1]); l(i).total_cmp(&l(j)) }).unwrap_or(0);
    let m = [(pts[long][0] + pts[long + 1][0]) / 2.0, (pts[long][1] + pts[long + 1][1]) / 2.0];
    let mut v = vec![m];
    v.extend((1..=n).map(|k| pts[(long + k) % n]));
    v.push(m);
    v
}

/// The point of a closed path (last point = first) nearest to `p`, with the number of the edge it lies on.
fn nearest_on_ring(pts: &[[f64; 2]], p: [f64; 2]) -> ([f64; 2], usize, f64) {
    let mut best = (pts[0], 0, f64::INFINITY);
    for (i, w) in pts.windows(2).enumerate() {
        let (dx, dy) = (w[1][0] - w[0][0], w[1][1] - w[0][1]);
        let l2 = dx * dx + dy * dy;
        let t = if l2 > 0.0 { (((p[0] - w[0][0]) * dx + (p[1] - w[0][1]) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
        let q = [w[0][0] + dx * t, w[0][1] + dy * t];
        let d = dist2(p, q).sqrt();
        if d < best.2 { best = (q, i, d); }
    }
    best
}

/// A closed path started at `q`, a point on its edge number `seg`.
fn ring_from(pts: &[[f64; 2]], seg: usize, q: [f64; 2]) -> Vec<[f64; 2]> {
    let n = pts.len() - 1;
    let mut v = vec![q];
    for k in 1..=n { v.push(pts[(seg + k) % n]); }
    v.push(q);
    v
}

/// A run of cutting moves along `pts` at depth `z`. With the corner slowdown on, the moves just before and after a sharp turn go at a lower
/// feed: the tool is buried deeper in the material there than along a straight edge.
fn flat_run(e: &mut Em, c: &OpCtx, pts: &[[f64; 2]], closed: bool, z: f64, loops: bool) {
    if let (true, Some((rl, adv))) = (loops, c.troch) {
        let t = trochoid(pts, rl, adv);
        // the loops are circles, which the arc fitting below writes as G2/G3; a few lines before them tell it where the tool is
        let from = e.g.len().saturating_sub(8).max(e.troch_lines.last().map_or(0, |r| r.1));
        for q in &t { e.go("G1", Some(q[0]), Some(q[1]), Some(c.z0 + z), c.feed); }
        e.troch_lines.push((from, e.g.len()));
        return;
    }
    let Some(&first) = pts.first() else { return };
    e.go("G1", Some(first[0]), Some(first[1]), Some(c.z0 + z), c.feed);
    if c.slow <= 0.0 || pts.len() < 3 {
        for q in &pts[1..] { e.go("G1", Some(q[0]), Some(q[1]), Some(c.z0 + z), c.feed); }
        return;
    }
    for (q, slow) in slow_moves(pts, closed, c.dia * 0.75) { e.go("G1", Some(q[0]), Some(q[1]), Some(c.z0 + z), if slow { (c.feed * c.slow).max(1.0) } else { c.feed }); }
}

/// A closed path (last point = first) walked as a string of circles: the tool goes once round a circle of radius `rl` centred on the path, steps
/// on along the path by `adv`, and goes round again, so it stays within `rl` of the path and meets only a thin sliver of material at a time.
/// The circles are written with plenty of points, so that the arc fitting turns each into G2/G3 arcs.
fn trochoid(pts: &[[f64; 2]], rl: f64, adv: f64) -> Vec<[f64; 2]> {
    let mut cum = vec![0.0];
    for w in pts.windows(2) { cum.push(cum.last().unwrap() + (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1])); }
    let total = *cum.last().unwrap();
    if pts.len() < 3 || total < 1e-6 || adv < 1e-6 { return pts.to_vec(); }
    // the point at an arc length along the path, and the direction of travel there
    let at = |s: f64| -> ([f64; 2], [f64; 2]) {
        let s = s.rem_euclid(total);
        let i = cum.partition_point(|&c| c <= s).saturating_sub(1).min(pts.len() - 2);
        let (a, b) = (pts[i], pts[i + 1]);
        let l = (b[0] - a[0]).hypot(b[1] - a[1]).max(1e-12);
        let t = (s - cum[i]) / l;
        ([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t], [(b[0] - a[0]) / l, (b[1] - a[1]) / l])
    };
    let n = (total / adv).ceil().max(1.0) as usize;
    let a = total / n as f64;
    const M: usize = 24;
    let mut out = vec![pts[0]];
    for k in 0..n {
        let (c, t) = at(k as f64 * a);
        // start on the right of the path, go round counter-clockwise (forward first)
        let e1 = [t[1], -t[0]];
        for j in 0..=M {
            let th = std::f64::consts::TAU * j as f64 / M as f64;
            out.push([c[0] + rl * (th.cos() * e1[0] + th.sin() * t[0]), c[1] + rl * (th.cos() * e1[1] + th.sin() * t[1])]);
        }
    }
    // back to where the first circle began, so that the ring ends where it started
    let (c, t) = at(0.0);
    out.push([c[0] + rl * t[1], c[1] - rl * t[0]]);
    out
}

/// The moves along a path after its first point, each flagged when it should be slow: those within `reach` of a turn sharper than 35 degrees.
fn slow_moves(pts: &[[f64; 2]], closed: bool, reach: f64) -> Vec<([f64; 2], bool)> {
    let n = pts.len();
    let dir = |a: [f64; 2], b: [f64; 2]| { let (dx, dy) = (b[0] - a[0], b[1] - a[1]); let l = dx.hypot(dy); (dx, dy, l) };
    let sharp = |i: usize| -> bool {
        // the turn at vertex i, between the move into it and the move out of it
        let (prev, next) = if closed && (i == 0 || i == n - 1) { (n - 2, 1) } else if i > 0 && i < n - 1 { (i - 1, i + 1) } else { return false };
        let (ax, ay, al) = dir(pts[prev], pts[if closed && i == 0 { n - 1 } else { i }]);
        let (bx, by, bl) = dir(pts[if closed && i == n - 1 { 0 } else { i }], pts[next]);
        al > 1e-6 && bl > 1e-6 && (ax * bx + ay * by) / (al * bl) < 0.819
    };
    let mut out = Vec::new();
    for s in 0..n - 1 {
        let (a, b) = (pts[s], pts[s + 1]);
        let (dx, dy, l) = dir(a, b);
        if l < 1e-9 { continue; }
        let at = |d: f64| [a[0] + dx * d / l, a[1] + dy * d / l];
        let head = sharp(s) && s > 0 || (closed && s == 0 && sharp(0));
        let tail = sharp(s + 1);
        let (h, t) = (if head { reach.min(l / 2.0) } else { 0.0 }, if tail { reach.min(l / 2.0) } else { 0.0 });
        if h > 0.0 { out.push((at(h), true)); }
        if t > 0.0 { if l - t > h + 1e-9 { out.push((at(l - t), false)); } out.push((b, true)); } else { out.push((b, h > 0.0 && l <= h + 1e-9)); }
    }
    out
}

fn cut(e: &mut Em, c: &OpCtx, job: &mut Job, zl: &[f64], guard: &[Path]) {
    let mut pts = path_f(&job.p, c.rev, job.closed);
    let lead = if c.lead > 0.0 && job.closed && !job.pocket {
        let l = make_lead(&pts, guard, c.kind == "inside", c.lead);
        if l.is_none() { e.lead_skipped += 1; }
        l
    } else { None };
    // helical entry: a spiral down beside the start of the path (the first ring of a pocket, or a profile). A circle cannot touch a corner of
    // the shape from inside it, so when the start of the path is a corner the path is cut from the middle of its longest edge instead
    let helix = match c.helix {
        Some((pct, _)) if lead.is_none() && job.closed && pts.len() > 3 && if job.pocket { (job.gen == 0 || job.entry) && c.kind == "pocket" } else { matches!(c.kind, "outside" | "inside") } => {
            // (for a pocket the guard is its outermost rings, outside and around islands: the tool centre is inside them)
            let (g, waste_inside) = (guard.to_vec(), job.pocket || c.kind == "inside");
            let (r_max, r_min) = (c.dia * pct / 200.0, (0.1 * c.dia).max(0.3));
            let mut h = make_helix(&pts, &g, waste_inside, r_max, r_min);
            if h.is_none() {
                let moved = start_mid_edge(&pts);
                if let Some(h2) = make_helix(&moved, &g, waste_inside, r_max, r_min) { pts = moved; h = Some(h2); }
            }
            if h.is_none() { e.helix_skipped += 1; }
            h
        }
        _ => None,
    };
    // a pocket ring that starts beside the ring just cut at this depth is reached by a feed move through the slot that ring left, at
    // depth: no climb to the safe height, no new plunge. The ring then starts where the tool arrives, the nearest point of its path.
    let mut linked = false;
    if e.link_ok && job.pocket && job.gen > 0 && !job.entry && lead.is_none() && helix.is_none() && !c.tabs_on && zl.len() == 1 && pts.len() > 3 && (!c.ramp || c.so <= 45.0) {
        if let Some((lz, lp)) = &e.last_ring {
            let here = [e.cur[0], e.cur[1]];
            let (q, seg, d) = nearest_on_ring(&pts, here);
            let chip = c.dia * c.so / 100.0 * 1.25 + 0.05;
            let n = ((d / 0.4).ceil() as usize).max(1);
            let ok = *lz == zl[0] && (e.cur[2] - (c.z0 + zl[0])).abs() < 1e-9 && d <= 2.0 * chip
                && (0..=n).all(|k| {
                    let u = k as f64 / n as f64;
                    let t = [here[0] + (q[0] - here[0]) * u, here[1] + (q[1] - here[1]) * u];
                    (k == 0 || k == n || inside_eo(guard, t[0], t[1])) && nearest_on_ring(lp, t).2 <= chip
                });
            if ok {
                pts = ring_from(&pts, seg, q);
                e.pn = c.zs.iter().position(|&x| x == zl[0]).map(|i| i + 1).unwrap_or(0);
                e.go("G1", Some(q[0]), Some(q[1]), None, c.feed);
                linked = true;
            }
        }
    }
    let a = lead.as_ref().map(|l| l.s).unwrap_or(pts[0]);
    if !linked {
        e.go("G0", None, None, Some(c.sz), 0.0);
        e.go("G0", Some(a[0]), Some(a[1]), None, 0.0);
    }
    e.pn = 0;
    // a pocket ring is cut one depth at a time: it ramps down from the depth before, through the air of the pass above it
    // With a stepover of 45 % of the tool or less (a margin under half), the start of an inner ring is inside the slot the ring outside it just cut (and
    // levelled), so only the rings next to the walls ramp; the others plunge there, through air, and cut flat.
    let inner_plunge = job.pocket && c.ramp && c.so <= 45.0;
    let mut pz = if job.pocket && c.ramp { zl.first().and_then(|z| c.zs.iter().position(|q| q == z)).and_then(|i| i.checked_sub(1)).map(|i| c.zs[i]).unwrap_or(0.0) } else { 0.0 };
    if !linked {
        e.go("G0", None, None, Some(c.z0 + 0.5), 0.0);
        e.go("G1", None, None, Some(c.z0), c.plunge);
        if pz < 0.0 { e.go("G1", None, None, Some(c.z0 + pz), c.plunge); }
    }
    // whether the tool is at the end of an open line (so the next depth runs back along it)
    let mut at_end = false;
    for &z in zl {
        e.pn = c.zs.iter().position(|&q| q == z).map(|i| i + 1).unwrap_or(0);
        let tiv = if c.tabs_on && job.closed && z < c.ztab - 1e-9 { tab_iv(e, c, job, &pts) } else { None };
        if let Some(l) = &lead {
            // back to the start of the arc (it is in the waste, so this is free air), down, and onto the line
            e.go("G1", Some(l.s[0]), Some(l.s[1]), Some(c.z0 + pz), c.feed);
            e.go("G1", None, None, Some(c.z0 + z), c.plunge);
            for q in &l.arc_in { e.go("G1", Some(q[0]), Some(q[1]), Some(c.z0 + z), c.feed); }
        }
        if let Some(iv) = tiv {
            tab_pass(e, c, &pts, z, &iv);
        } else if let (Some(h), Some((_, ang))) = (&helix, c.helix) {
            // down in a spiral at the start of the path (the tool is there, at the height of the pass above), a flat turn to clear the
            // floor of the hole, then the pass itself
            let per_turn = std::f64::consts::TAU * h.r * ang.to_radians().tan();
            let turns = ((pz - z) / per_turn).ceil().max(1.0);
            let sp = helix_steps(h.r);
            let n = (turns * sp as f64) as usize;
            for k in 1..=n {
                let th = h.th0 + h.sign * std::f64::consts::TAU * turns * k as f64 / n as f64;
                let q = if k == n { pts[0] } else { [h.c[0] + h.r * th.cos(), h.c[1] + h.r * th.sin()] };
                e.go("G1", Some(q[0]), Some(q[1]), Some(c.z0 + pz + (z - pz) * k as f64 / n as f64), c.feed);
            }
            for k in 1..=sp {
                let th = h.th0 + h.sign * std::f64::consts::TAU * k as f64 / sp as f64;
                let q = if k == sp { pts[0] } else { [h.c[0] + h.r * th.cos(), h.c[1] + h.r * th.sin()] };
                e.go("G1", Some(q[0]), Some(q[1]), Some(c.z0 + z), c.feed);
            }
            flat_run(e, c, &pts, job.closed, z, job.troch);
        } else if c.ramp && lead.is_none() && job.closed && (!job.pocket || c.kind == "pocket") && pts.len() > 2 && (!inner_plunge || job.gen == 0 || job.entry) {
            let mut lc = vec![0.0];
            let mut t = 0.0;
            for i in 1..pts.len() { t += (pts[i][0] - pts[i - 1][0]).hypot(pts[i][1] - pts[i - 1][1]); lc.push(t); }
            for (i, q) in pts.iter().enumerate() { e.go("G1", Some(q[0]), Some(q[1]), Some(c.z0 + pz + (z - pz) * lc[i] / t), c.feed); }
            // the sloped lap leaves a sloped floor, but the next lap ramps down from there and cuts deeper everywhere, so
            // only the last depth needs a flat lap to level the floor: 3 depth passes are 3 ramps and one flat lap, not 6 laps
            // a pocket ring is cut one depth at a time, so its last depth is the last of the operation; when the rings inside
            // plunge into the slot of the ones outside, those must leave a flat floor at every depth
            if if job.pocket { inner_plunge || c.zs.last() == Some(&z) } else { zl.last() == Some(&z) } {
                e.lap = true;
                flat_run(e, c, &pts, job.closed, z, job.troch);
                e.lap = false;
            }
        } else {
            // an open line is cut back and forth: each depth starts where the last one ended, instead of cutting a line
            // straight back across the work from the end to the start of the path at the new depth
            if !linked { e.go("G1", None, None, Some(c.z0 + z), c.plunge); }
            if at_end { let r: Vec<[f64; 2]> = pts.iter().rev().copied().collect(); flat_run(e, c, &r, false, z, false); }
            else { flat_run(e, c, &pts, job.closed, z, job.troch); }
            if !job.closed { at_end = !at_end; }
        }
        if let Some(l) = &lead { for q in &l.arc_out { e.go("G1", Some(q[0]), Some(q[1]), Some(c.z0 + z), c.feed); } }
        pz = z;
    }
    // inside a pocket the tool stays down for the next ring to link to (run_jobs lifts it when the rings are done)
    if e.link_ok && job.pocket && zl.len() == 1 { e.last_ring = Some((zl[0], pts)); }
    else { e.last_ring = None; e.go("G0", None, None, Some(c.sz), 0.0); }
}

pub(crate) fn zero_offsets(st: &Stock) -> (f64, f64) {
    let ox = match st.zr.as_str() { "lr" | "ur" => st.w, "c" => st.w / 2.0, _ => 0.0 };
    let oy = match st.zr.as_str() { "ul" | "ur" => st.h, "c" => st.h / 2.0, _ => 0.0 };
    (ox, oy)
}
fn zero_label(zr: &str) -> &'static str {
    match zr { "lr" => "lower-right corner", "ul" => "upper-left corner", "ur" => "upper-right corner", "c" => "center", _ => "lower-left corner" }
}

/// Prefix every line with a line number: N10, N20, ...
pub fn number_lines(lines: Vec<String>) -> Vec<String> {
    lines.into_iter().enumerate().map(|(i, l)| format!("N{} {}", (i + 1) * 10, l)).collect()
}

/// A tool's name as the G-code writes it in a comment: plain ASCII, no brackets (Mach3 and some LinuxCNC setups choke on more).
pub(crate) fn tool_label(name: &str) -> String {
    name.replace(['″', '"'], "in").replace(['(', ')'], "-").chars().filter(|c| c.is_ascii() && !c.is_ascii_control()).collect()
}

/// A program stop with a message the operator can read. GRBL senders such as gSender drop (bracketed) comments before sending and
/// show a `;` comment instead, so GRBL gets `M0 ; message`; Mach3 has no `;` comments, so it gets `M0 (message)`.
pub fn stop_line(mach: bool, msg: &str) -> String { if mach { format!("M0 ({msg})") } else { format!("M0 ; {msg}") } }

/// A whole-line comment `(text)` written as `; text` (Marlin has no brackets for comments).
fn marlin_comment(line: &str) -> String {
    let t = line.trim();
    match t.strip_prefix('(').and_then(|r| r.strip_suffix(')')) { Some(inner) => format!("; {}", inner.trim()), None => line.to_string() }
}

/// A stop for Marlin: `M0 text`, the text plain ASCII with no letter touching a number (a reader would take "Z0" for a move).
pub fn marlin_stop(msg: &str) -> String {
    let mut t = String::new();
    let mut prev_alpha = false;
    for c in msg.chars().filter(|c| c.is_ascii() && !c.is_ascii_control() && !matches!(c, ';' | '(' | ')')) {
        if prev_alpha && (c.is_ascii_digit() || c == '.' || c == '-') { t.push(' '); }
        prev_alpha = c.is_ascii_alphabetic();
        t.push(c);
    }
    format!("M0 {}", t.trim())
}

/// The message of a line written by `stop_line` (either form), when it is one.
pub fn stop_message(line: &str) -> Option<&str> {
    let line = line.trim_end();
    if let Some(m) = line.strip_prefix("M0 ; ") { return Some(m); }
    if let Some(m) = line.strip_prefix("M0 (") { return Some(m.strip_suffix(')').unwrap_or(m)); }
    line.strip_prefix("M0 ").filter(|m| !m.is_empty())
}

/// Which tool is in the spindle, and the Mach3 / LinuxCNC tool numbers (in order of first use).
#[derive(Default)]
/// `r` is the spindle speed that is running; `None` while the spindle is stopped (the next tool selection starts it again).
struct ToolSt { d: Option<f64>, r: Option<f64>, t: Option<String>, ids: Vec<String>, spun: bool }

/// Emit what it takes to start cutting with `tool`: spindle start, or a tool change when another tool was in.
fn select_tool(e: &mut Em, st: &mut ToolSt, mach: bool, tool: &Tool, sz: f64, dia_txt: &str, un: &str) {
    if !st.ids.contains(&tool.id) { st.ids.push(tool.id.clone()); }
    let tno = st.ids.iter().position(|i| *i == tool.id).unwrap_or(0) + 1;
    // Mach3 and some LinuxCNC setups choke on anything but plain ASCII inside a comment
    let tname = tool_label(&tool.name);
    let m6 = format!("T{} M6 (Tool {}: {})", tno, tno, tname);
    let rpm = tool.rpm;
    st.spun = true;
    match st.d {
        None => {
            if mach { e.g.push(m6); } else { e.g.push(format!("(Tool: {})", tname)); }
            e.spindle_on(rpm); e.spin_wait();
        }
        Some(_) if st.t.as_deref() != Some(tool.id.as_str()) => {
            e.go("G0", None, None, Some(sz), 0.0);
            e.spindle_off();
            if mach { e.g.push(m6); }
            else {
                let m = if e.marlin { format!("Stop the spindle and change tool to {} {}, then touch off Z0 and resume", dia_txt, un) } else { format!("Change tool to {} {}, then touch off Z0 and resume", dia_txt, un) };
                e.stop(false, &m); e.g.push(format!("(Tool: {})", tname));
            }
            e.spindle_on(rpm);
            e.spin_wait();
        }
        Some(_) if st.r != Some(rpm) => { e.spindle_on(rpm); e.spin_wait(); }
        _ => {}
    }
    st.d = Some(tool.dia); st.r = Some(rpm); st.t = Some(tool.id.clone()); e.lf = None;
}

/// Emit what it takes to start drawing with a pen: no spindle, ever. A tool change when another tool was in (the spindle stops first
/// if it ever ran), and a marker line the checker reads so that it does not call the moves "cutting with the spindle off".
/// Rest machining of a pocket: after the main cutter, a smaller flat cutter visits only what the main one could not reach.
#[allow(clippy::too_many_arguments)]
fn rest_pass(e: &mut Em, ts: &mut ToolSt, notes: &mut Vec<String>, data: &ProjectData, o: &Operation, k: usize, mach: bool, main: &OpCtx, region: &[Path], tool: &Tool, id: &str) {
    let pre = format!("Op {}: ", k + 1);
    let (ku, un) = (e.ku, if e.imp { "in" } else { "mm" });
    let Some(rt) = data.tools.iter().find(|t| t.id == id) else { notes.push(tr_f("{pre}rest machining skipped: its tool is not in the tool list.", &[("pre", &pre)])); return };
    if rt.shape != "flat" || tool.shape != "flat" { notes.push(tr_f("{pre}rest machining needs flat end mills (the main tool and the cleanup tool).", &[("pre", &pre)])); return; }
    if rt.dia >= tool.dia - 1e-9 { notes.push(tr_f("{pre}rest machining skipped: the cleanup tool ({v} {un}) must be smaller than the main tool ({v2} {un2}).", &[("pre", &pre), ("v", &num(to_fixed(rt.dia / ku, 4))), ("un", &un), ("v2", &num(to_fixed(tool.dia / ku, 4))), ("un2", &un)])); return; }
    if !(rt.dia > 0.0 && rt.so > 0.0 && rt.feed > 0.0 && rt.plunge > 0.0 && rt.pd > 0.0) { notes.push(tr_f("{pre}rest machining skipped: check the cleanup tool's values.", &[("pre", &pre)])); return; }
    let area = crate::rest::cleanup_region(region, tool.dia / 2.0, rt.dia / 2.0);
    if area.is_empty() { notes.push(tr_f("{pre}rest machining: nothing is left for the {v} {un} tool to clear.", &[("pre", &pre), ("v", &num(to_fixed(rt.dia / ku, 4))), ("un", &un)])); return; }
    let pd = o.p.pass_depth.filter(|v| *v > 0.0).unwrap_or(tool.pd).min(rt.pd);
    let nz = (o.p.depth / pd - 1e-9).ceil().clamp(1.0, 5000.0) as usize;
    let zs: Vec<f64> = (0..nz).map(|i| -(o.p.depth / nz as f64) * (i as f64 + 1.0)).collect();
    let rctx = OpCtx { kind: "pocket", dia: rt.dia, so: rt.so, plunge: rt.plunge, feed: rt.feed, ramp: main.ramp, rev: main.rev, helix: None, adapt: false, z0: main.z0, sz: main.sz, zs: zs.clone(),
        tabs_on: false, ztab: 0.0, tab_w: 5.0, tab_n: 4.0, lead: 0.0, slow: 0.0, troch: None };
    let mut jobs = mk_jobs(&rctx, &area, &[], &[], rt.dia / 2.0);
    if jobs.is_empty() { notes.push(tr_f("{pre}rest machining: what is left is too narrow for the {v} {un} tool.", &[("pre", &pre), ("v", &num(to_fixed(rt.dia / ku, 4))), ("un", &un)])); return; }
    select_tool(e, ts, mach, rt, main.sz, &num(to_fixed(rt.dia / ku, 4)), un);
    e.g.push(format!("(Operation {}: pocket, corners and narrow parts, tool {} {})", k + 1, num(to_fixed(rt.dia / ku, 4)), un));
    e.alt = true;
    run_jobs(e, &rctx, &mut jobs, &area, &zs, &[]);
    e.alt = false;
}

/// How wide the shape is at its narrowest, up to `max_dia`: the biggest tool diameter that still fits, found by halving.
fn narrowest_width(region: &[Path], max_dia: f64) -> f64 {
    let (mut lo, mut hi) = (0.0_f64, max_dia / 2.0);
    for _ in 0..14 {
        let mid = (lo + hi) / 2.0;
        if off_raw(region, -mid * S).is_empty() { hi = mid; } else { lo = mid; }
    }
    2.0 * lo
}

/// Why an operation that should cut something produced no toolpath, in words that tell the user what to change. `None` when it is not a case
/// we can name (the caller then says what it always said).
#[allow(clippy::too_many_arguments)]
fn no_toolpath_reason(data: &ProjectData, k: usize, kind: &str, tool: &Tool, region: &[Path], closed: &[Path], ku: f64, un: &str) -> Option<String> {
    if !matches!(kind, "pocket" | "inside") { return None; }
    let pre = format!("Op {}: ", k + 1);
    let kname = if kind == "pocket" { "Pocket" } else { "Profile inside" };
    let fl = |v: f64| num(to_fixed(v / ku, if ku == 1.0 { 2 } else { 4 }));
    let tname = if tool.name.is_empty() { "tool".to_string() } else { tool_label(&tool.name) };
    if closed.is_empty() || region.is_empty() {
        return Some(format!("{pre}{kname} needs closed shapes, and this operation has none (open lines cannot be pocketed: close them, or use Profile on the line)."));
    }
    let width = narrowest_width(region, tool.dia);
    // the biggest cutter of the same kind (flat, ball...) in the project that does fit
    let fits = data.tools.iter().filter(|t| t.shape == tool.shape && t.dia > 0.0 && t.dia <= width - 0.05).max_by(|a, b| a.dia.total_cmp(&b.dia));
    let advice = match fits {
        Some(t) => format!("Use a tool of {} {un} or less (your {} fits), or make the shape bigger.", fl(width), tool_label(&t.name)),
        None => format!("Use a tool of {} {un} or less (none of your tools is that small), or make the shape bigger.", fl(width)),
    };
    Some(format!("{pre}{kname}: the {tname} is {} {un} wide, but the shape is only about {} {un} wide at its narrowest, so the tool does not fit inside. {advice}", fl(tool.dia), fl(width)))
}

fn select_pen(e: &mut Em, st: &mut ToolSt, mach: bool, tool: &Tool, sz: f64) {
    if !st.ids.contains(&tool.id) { st.ids.push(tool.id.clone()); }
    let tno = st.ids.iter().position(|i| *i == tool.id).unwrap_or(0) + 1;
    let tname = tool_label(&tool.name);
    let m6 = format!("T{} M6 (Tool {}: {})", tno, tno, tname);
    match &st.t {
        None => { if mach { e.g.push(m6); } else { e.g.push(format!("(Tool: {})", tname)); } }
        Some(t) if *t != tool.id => {
            e.go("G0", None, None, Some(sz), 0.0);
            if st.spun { e.spindle_off(); }
            if mach { e.g.push(m6); }
            else { e.stop(false, &format!("Change tool to the pen {}, then touch off Z0 on the paper and resume", tname)); e.g.push(format!("(Tool: {})", tname)); }
        }
        _ => {}
    }
    e.g.push("(Pen: the spindle stays off)".into());
    st.d = Some(tool.dia); st.r = None; st.t = Some(tool.id.clone()); e.lf = None;
}

/// How far above the stock an air cut runs: 10 mm, or more when the operation is deeper than that, so that even its lowest move stays 2 mm above the stock.
fn air_lift(depth: f64) -> f64 { 10.0_f64.max(depth + 2.0) }

/// A Draw operation: the pen follows the outline of every shape once, down at Z0 (a little below it for a spring-loaded holder),
/// lifted a few millimetres between strokes. The strokes are ordered nearest first so the pen travels as little as it can.
fn draw_op(e: &mut Em, ts: &mut ToolSt, notes: &mut Vec<String>, data: &ProjectData, o: &Operation, k: usize, mach: bool, mine: &[&LoopData]) -> Result<(), String> {
    let pre = format!("Op {}: ", k + 1);
    let tool = data.tools.iter().find(|t| t.id == o.p.tool).ok_or_else(|| tr_f("Operation {n}: choose a pen (Manage… to create one)", &[("n", &(k + 1))]))?;
    if tool.shape != "pen" { return Err(tr_f("Operation {n}: Draw needs a pen or marker; choose one in Manage… (type: Pen / marker)", &[("n", &(k + 1))])); }
    if !(tool.feed > 0.0 && tool.plunge > 0.0) { return Err(tr_f("Operation {n}: check the pen's draw speed and pen-down speed", &[("n", &(k + 1))])); }
    let z0 = if o.p.air || data.job.air { air_lift(o.p.depth) } else { 0.0 };
    let sz = data.job.safe + z0;
    let down = z0 - o.p.depth.max(0.0);
    let lift = o.p.lift.filter(|v| *v > 0.0).unwrap_or(2.0).min(data.job.safe.max(0.1));
    let up = z0 + lift;
    // what is drawn: every outline, closed or open; a drill point has none
    let mut strokes: Vec<(Vec<[f64; 2]>, bool)> = vec![];
    for l in mine {
        let n = l.pts.len() / 2;
        if n < 2 { continue; }
        let p = l.path();
        let closed = l.closed() && n > 2;
        let v = path_f(&p, false, closed);
        if v.len() >= 2 { strokes.push((v, closed)); }
    }
    // an edge shared by two shapes is drawn once
    let strokes = dedupe_edges(strokes);
    let mut strokes: Vec<(Vec<[f64; 2]>, bool, bool)> = strokes.into_iter().map(|(v, c)| (v, c, false)).collect();
    // the closed shapes and the line spacing, kept to check that a join between two lines of the fill stays inside the shapes
    let mut fill: Option<(Vec<Vec<[f64; 2]>>, f64)> = None;
    if let Some(h) = &o.p.hatch {
        let gap = h.gap.filter(|g| *g > 0.0).unwrap_or(tool.dia).max(0.05);
        let polys: Vec<Vec<[f64; 2]>> = strokes.iter().filter(|(_, c, _)| *c).map(|(v, _, _)| v.clone()).collect();
        if polys.is_empty() { notes.push(tr_f("{pre}there are no closed shapes to fill.", &[("pre", &pre)])); }
        let mut lines = hatch_lines(&polys, h.angle, gap);
        if h.cross { lines.extend(hatch_lines(&polys, h.angle + 90.0, gap)); }
        if lines.len() > 200_000 { return Err(tr_f("Operation {n}: the fill would need {lines} lines; use a wider line spacing", &[("n", &(k + 1)), ("lines", &lines.len())])); }
        if !h.outline { strokes.retain(|(_, c, _)| !*c); }
        strokes.extend(lines.into_iter().map(|l| (l, false, true)));
        fill = Some((polys, gap));
    }
    if strokes.is_empty() { notes.push(tr_f("{pre}nothing to draw.", &[("pre", &pre)])); return Ok(()); }
    select_pen(e, ts, mach, tool, sz);
    e.g.push(format!("(Operation {}: draw with {}, pen down at {} {} below Z0, up at {} {} above it)", k + 1, tool_label(&tool.name), num(to_fixed(o.p.depth.max(0.0) / e.ku, e.dec())), if e.imp { "in" } else { "mm" }, num(to_fixed(lift / e.ku, e.dec())), if e.imp { "in" } else { "mm" }));
    e.go("G0", None, None, Some(sz), 0.0);
    let join_under = o.p.join.filter(|v| *v > 0.0).unwrap_or(0.0);
    let mut here = [e.cur[0], e.cur[1]];
    let reps = o.p.repeat.unwrap_or(1).clamp(1, 20);
    let dwell = o.p.dwell.filter(|v| *v > 0.0).map(|v| v.min(30.0));
    let mut idx = 0;
    // whether the pen is down at `here`, and whether the stroke it just drew was a line of the fill
    let (mut pen_down, mut last_fill) = (false, false);
    // the direction back along the last stroke from its end (into the shape, for a line of the fill)
    let mut back = [0.0, 0.0];
    for rep in 0..reps {
    if reps > 1 { e.g.push(format!("(Repeat {} of {})", rep + 1, reps)); }
    let mut todo = strokes.clone();
    while !todo.is_empty() {
        // the stroke whose start (or end, for an open path; or any corner, for a closed one) is nearest the pen
        let d2 = |a: [f64; 2]| (a[0] - here[0]).powi(2) + (a[1] - here[1]).powi(2);
        let mut best = (f64::MAX, 0usize, 0usize, false); // distance, stroke, start vertex, reversed
        for (i, (v, closed, _)) in todo.iter().enumerate() {
            if *closed { for (j, q) in v.iter().enumerate().take(v.len() - 1) { let d = d2(*q); if d < best.0 { best = (d, i, j, false); } } }
            else {
                let (a, b) = (d2(v[0]), d2(v[v.len() - 1]));
                if a < best.0 { best = (a, i, 0, false); }
                if b < best.0 { best = (b, i, 0, true); }
            }
        }
        let (_, i, j, rev) = best;
        let (mut v, closed, is_fill) = todo.remove(i);
        if closed { v.pop(); v.rotate_left(j); let a = v[0]; v.push(a); }
        if rev { v.reverse(); }
        idx += 1;
        e.pn = idx;
        let a = v[0];
        let d = best.0.sqrt();
        // stay down and draw across when the gap is small enough (the lines of a fill: when the way across lies inside the shapes)
        let join = pen_down && d > 1e-9 && (d <= join_under || (is_fill && last_fill && fill.as_ref().is_some_and(|(polys, gap)| d <= gap * 1.6 && chord_inside(polys, here, a, back, gap * 0.1))));
        if join {
            e.go("G1", Some(a[0]), Some(a[1]), Some(down), tool.feed);
        } else {
            if pen_down { e.go("G0", None, None, Some(up), 0.0); }
            if d > 1e-9 || !pen_down { e.go("G0", Some(a[0]), Some(a[1]), None, 0.0); }
            e.go("G1", None, None, Some(down), tool.plunge);
            if let Some(w) = dwell { e.g.push(format!("G4 P{}", num(to_fixed(w, 2)))); }
        }
        for q in &v[1..] { e.go("G1", Some(q[0]), Some(q[1]), Some(down), tool.feed); }
        pen_down = true;
        last_fill = is_fill;
        if v.len() >= 2 {
            let (p, q) = (v[v.len() - 2], v[v.len() - 1]);
            let l = (p[0] - q[0]).hypot(p[1] - q[1]).max(1e-12);
            back = [(p[0] - q[0]) / l, (p[1] - q[1]) / l];
        }
        here = *v.last().expect("a stroke has points");
    }
    }
    if pen_down { e.go("G0", None, None, Some(up), 0.0); }
    e.pn = 0;
    e.go("G0", None, None, Some(sz), 0.0);
    Ok(())
}

/// Whether the straight way from `a` to `b` lies inside the closed polygons (even-odd), judged at three points along it, each
/// moved `nudge` along `inward` first: a line of the fill ends on the edge, and the way along the edge is as good as inside.
fn chord_inside(polys: &[Vec<[f64; 2]>], a: [f64; 2], b: [f64; 2], inward: [f64; 2], nudge: f64) -> bool {
    let inside = |p: [f64; 2]| -> bool {
        let mut n = 0;
        for v in polys { for w in v.windows(2) {
            let (p0, p1) = (w[0], w[1]);
            if (p0[1] > p[1]) != (p1[1] > p[1]) && p[0] < p0[0] + (p[1] - p0[1]) / (p1[1] - p0[1]) * (p1[0] - p0[0]) { n += 1; }
        } }
        n % 2 == 1
    };
    [0.25, 0.5, 0.75].iter().all(|t| inside([a[0] + (b[0] - a[0]) * t + inward[0] * nudge, a[1] + (b[1] - a[1]) * t + inward[1] * nudge]))
}

/// Draws an edge that two shapes share once: the strokes are cut into their segments, a segment met twice is kept once, and the
/// segments are chained into strokes again. Strokes without a shared segment come back untouched.
fn dedupe_edges(strokes: Vec<(Vec<[f64; 2]>, bool)>) -> Vec<(Vec<[f64; 2]>, bool)> {
    use std::collections::{HashMap, HashSet};
    let key = |p: [f64; 2]| ((p[0] * 1000.0).round() as i64, (p[1] * 1000.0).round() as i64);
    let mut seen: HashSet<((i64, i64), (i64, i64))> = HashSet::new();
    let mut dup = false;
    let mut segs: Vec<([f64; 2], [f64; 2])> = vec![];
    for (v, _) in &strokes {
        for w in v.windows(2) {
            let (a, b) = (key(w[0]), key(w[1]));
            if a == b { continue; }
            if seen.insert((a.min(b), a.max(b))) { segs.push((w[0], w[1])); } else { dup = true; }
        }
    }
    if !dup { return strokes; }
    let mut at: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (i, s) in segs.iter().enumerate() { at.entry(key(s.0)).or_default().push(i); at.entry(key(s.1)).or_default().push(i); }
    let mut used = vec![false; segs.len()];
    let mut out = vec![];
    // chains start where a line ends or branches; what is left is whole loops
    let mut starts: Vec<usize> = (0..segs.len()).filter(|&i| at[&key(segs[i].0)].len() != 2 || at[&key(segs[i].1)].len() != 2).collect();
    starts.extend(0..segs.len());
    for s0 in starts {
        if used[s0] { continue; }
        // begin at the end of the segment that is a real end, if there is one
        let (mut a, mut b) = segs[s0];
        if at[&key(a)].len() == 2 && at[&key(b)].len() != 2 { std::mem::swap(&mut a, &mut b); }
        used[s0] = true;
        let mut v = vec![a, b];
        loop {
            let here = *v.last().expect("a chain has points");
            let next = at[&key(here)].iter().copied().find(|&i| !used[i]);
            let Some(i) = next else { break };
            if at[&key(here)].len() != 2 { break; }
            used[i] = true;
            let (p, q) = segs[i];
            v.push(if key(p) == key(here) { q } else { p });
        }
        let closed = v.len() > 3 && key(v[0]) == key(*v.last().expect("a chain has points"));
        out.push((v, closed));
    }
    out
}

/// Parallel lines `gap` apart at `angle` degrees that fill the closed polygons (even-odd: a shape inside another is a hole).
/// Each line is cut where it enters and leaves the shapes, so one is a list of two-point strokes.
fn hatch_lines(polys: &[Vec<[f64; 2]>], angle: f64, gap: f64) -> Vec<Vec<[f64; 2]>> {
    let (s, c) = angle.to_radians().sin_cos();
    // into a frame where the lines are horizontal
    let to = |p: [f64; 2]| [p[0] * c + p[1] * s, -p[0] * s + p[1] * c];
    let from = |p: [f64; 2]| [p[0] * c - p[1] * s, p[0] * s + p[1] * c];
    let rot: Vec<Vec<[f64; 2]>> = polys.iter().map(|v| v.iter().map(|&p| to(p)).collect()).collect();
    let (mut y0, mut y1) = (f64::MAX, f64::MIN);
    for p in rot.iter().flatten() { y0 = y0.min(p[1]); y1 = y1.max(p[1]); }
    let mut out = vec![];
    if y0 > y1 { return out; }
    let mut row = 0usize;
    let mut y = y0 + gap / 2.0;
    while y < y1 {
        let mut xs: Vec<f64> = vec![];
        for v in &rot {
            for w in v.windows(2) {
                let (a, b) = (w[0], w[1]);
                // half-open at the lower end, so a corner on the line counts once
                if (a[1] <= y) != (b[1] <= y) { xs.push(a[0] + (y - a[1]) / (b[1] - a[1]) * (b[0] - a[0])); }
            }
        }
        xs.sort_by(|a, b| a.total_cmp(b));
        let mut segs: Vec<[f64; 2]> = xs.chunks_exact(2).filter(|p| p[1] - p[0] > 0.05).map(|p| [p[0], p[1]]).collect();
        // every other line runs the other way, so the pen travels back and forth
        if row % 2 == 1 { segs.reverse(); for s in &mut segs { s.reverse(); } }
        for s in segs { out.push(vec![from([s[0], y]), from([s[1], y])]); }
        row += 1;
        y = y0 + gap / 2.0 + row as f64 * gap;
    }
    out
}

/// A pause the operator asked for after an operation: lift, stop the spindle (if there is one), wait.
fn op_pause(e: &mut Em, ts: &mut ToolSt, o: &Operation, k: usize, mach: bool, sz: f64) {
    if let Some(msg) = &o.p.pause {
        let msg: String = msg.replace(['″', '"'], "in").replace(['(', ')'], "-").chars().filter(|c| c.is_ascii() && !c.is_ascii_control()).collect::<String>().trim().chars().take(80).collect();
        e.go("G0", None, None, Some(sz), 0.0);
        if ts.spun { e.spindle_off(); }
        let msg = if msg.is_empty() { format!("Operation {} done: resume when ready", k + 1) } else { msg };
        let msg = if e.marlin && ts.spun { format!("Stop the spindle. {msg}") } else { msg };
        e.stop(mach, &msg);
        ts.r = None;
        e.lf = None;
    }
}

/// Trace closed rings with a V-bit, each at its own depth (the tip's Z).
fn emit_rings(e: &mut Em, rings: &[(Path, f64)], rev: bool, z0: f64, sz: f64, hop: f64, plunge: f64, feed: f64) {
    for (idx, (p, z)) in rings.iter().enumerate() {
        let pts = path_f(p, rev, true);
        let a = pts[0];
        e.pn = idx + 1;
        e.go("G0", None, None, Some(if idx > 0 { z0 + hop } else { sz }), 0.0);
        e.go("G0", Some(a[0]), Some(a[1]), None, 0.0);
        e.go("G1", None, None, Some(z0 + z), plunge);
        for q in pts { e.go("G1", Some(q[0]), Some(q[1]), Some(z0 + z), feed); }
    }
    e.go("G0", None, None, Some(sz), 0.0);
}

/// Stock left for the finishing pass after roughing a relief, mm.
const RELIEF_LEAVE: f64 = 0.3;

/// A 3D relief: the roughing tool clears the bulk in layers, the finishing tool follows the surface.
/// How deep a relief operation cuts: what was typed in, or else the model's height at its current size
/// (never more than the stock is thick).
pub fn relief_depth(data: &ProjectData, p: &crate::model::OpParams) -> f64 {
    match (&data.relief, p.d_man) {
        (Some(r), false) => ((r.zmax * r.scale).max(0.1)).min(data.stock.t),
        _ => p.depth,
    }
}

fn relief_op(e: &mut Em, ts: &mut ToolSt, notes: &mut Vec<String>, data: &ProjectData, machine: &Machine, o: &Operation, k: usize, mach: bool, sz_init: f64) -> Result<(), String> {
    use crate::relief::{finish_lines, Cleared, Field, Footprint, Rough};
    let pre = format!("Op {}: ", k + 1);
    let un = if e.imp { "in" } else { "mm" };
    let ku = e.ku;
    let Some(rel) = &data.relief else { return Err(tr_f("Operation {n}: import a 3D model first (File menu, Import 3D Model)", &[("n", &(k + 1))])); };
    let depth = relief_depth(data, &o.p);
    let tool_opt = data.tools.iter().find(|t| t.id == o.p.tool);
    let rough = if o.p.r_off { None } else { o.p.tool2.as_deref().and_then(|id| data.tools.iter().find(|t| t.id == id)) };
    if o.p.r_off && o.p.f_off { return Err(tr_f("Operation {n}: roughing and finishing are both switched off, so there is nothing to cut", &[("n", &(k + 1))])); }
    if !(depth > 0.0) { return Err(tr_f("Operation {n}: check the depth", &[("n", &(k + 1))])); }
    // the finishing tool is only needed when finishing; without it the roughing tool sets the margins
    let tool = match (tool_opt, o.p.f_off) {
        (Some(t), _) => t,
        (None, true) => rough.ok_or_else(|| tr_f("Operation {n}: choose a roughing tool", &[("n", &(k + 1))]))?,
        (None, false) => return Err(tr_f("Operation {n}: choose a finishing tool (Manage… to create one)", &[("n", &(k + 1))])),
    };
    if !o.p.f_off && !(tool.dia > 0.0 && tool.so > 0.0 && tool.feed > 0.0 && tool.plunge > 0.0) { return Err(tr_f("Operation {n}: check the finishing tool's values", &[("n", &(k + 1))])); }
    // custom feeds and speeds: the finishing tool's are `custom`, the roughing tool's `custom2` (the stepovers have their own fields)
    let (tool_own, rough_own);
    let tool = match &o.p.custom { Some(cf) if !o.p.f_off => { tool_own = custom_tool(cf, tool, machine, notes, &pre, "finishing"); &tool_own } _ => tool };
    let rough = match (&o.p.custom2, rough) { (Some(cf), Some(rt)) => { rough_own = custom_tool(cf, rt, machine, notes, &pre, "roughing"); Some(&rough_own) } (_, r) => r };
    let leave = o.p.r_leave.unwrap_or(RELIEF_LEAVE).clamp(0.0, 5.0);
    let z0 = if o.p.air || data.job.air { air_lift(o.p.depth) } else { 0.0 };
    let sz = data.job.safe + z0;
    let hop = data.job.safe.min(1.0);
    let st = &data.stock;
    if depth > st.t + 1e-6 { notes.push(tr_f("⚠ {pre}depth exceeds stock thickness.", &[("pre", &pre)])); }
    let (mw, mh) = rel.size();
    if rel.x < -1e-6 || rel.y < -1e-6 || rel.x + mw > st.w + 1e-6 || rel.y + mh > st.h + 1e-6 {
        notes.push(tr_f("⚠ {pre}the model ({mw} x {mh} mm) extends beyond the stock.", &[("pre", &pre), ("mw", &format!("{:.0}", mw)), ("mh", &format!("{:.0}", mh))]));
    }
    let fgeo = ToolGeo::new(tool);
    let rmax = tool.dia / 2.0 + 0.2;
    let rmax = rough.map_or(rmax, |r| rmax.max(r.dia / 2.0 + 0.2));
    // (the roughing plan's footprint is a little wider than its cutter, to cover the rounding of its coarse grid)
    let f = Field::new(rel, depth, rmax + 1.0 + rough.map_or(0.0, |r| 0.8 * r.dia / 6.0));
    let g = f.g;
    let dec = if e.imp { 4 } else { 3 };
    let fnum = move |v: f64| num(to_fixed(v / ku, dec));

    // 1. roughing with the second tool
    let mut layers = 0usize;
    // how far out from the model the roughing cutter's edge reaches (mm): the finishing lines must reach as far, or a ledge is left around the pocket
    let mut rough_reach = 0.0f64;
    if let Some(rt) = rough {
        if !(rt.dia > 0.0 && rt.so > 0.0 && rt.feed > 0.0 && rt.plunge > 0.0 && rt.pd > 0.0) { return Err(tr_f("Operation {n}: check the roughing tool's values", &[("n", &(k + 1))])); }
        let rg = ToolGeo::new(rt);
        let kc = ((rt.dia / 6.0 / g).round() as usize).max(1);
        // the plan reaches as far out as the cutter, plus the extra width of its footprint, so a cell at its edge is not blocked by the model's rim
        let margin = (((rt.dia / 2.0 + 0.2 + 0.7 * kc as f64 * g) / g).ceil() as usize).min(f.pad);
        // no further out than the finishing tool cleans (its edge at the end of its lines), so the roughing does not cut more than is finished
        let margin = if o.p.f_off { margin } else {
            let allowed = (tool.dia + 0.2 - rt.dia / 2.0).max(0.0) + 0.2 + 0.7 * kc as f64 * g;
            margin.min((allowed / g).ceil() as usize)
        };
        rough_reach = margin as f64 * g + rt.dia / 2.0;
        let rp = Rough::new(&f, kc, rt.dia / 2.0, leave as f32, |rho| rg.rise(rho), margin);
        let range = -(rp.min_t as f64);
        if range > 1e-6 {
            let pdr = o.p.pass_depth.filter(|v| *v > 0.0).unwrap_or(rt.pd);
            let n = ((range / pdr) - 1e-9).ceil().max(1.0) as usize;
            let dz = range / n as f64;
            let rstep = ((rt.dia * o.p.r_so.filter(|v| *v > 0.0).unwrap_or(rt.so) / 100.0 / rp.gc).round() as usize).max(1);
            select_tool(e, ts, mach, rt, sz, &fnum(rt.dia), un);
            e.alt = true;
            e.g.push(format!("(Operation {}: relief, roughing in {} layers, {} {} {}, leaving {} {})", k + 1, n, rg.shape.label(), fnum(rt.dia), un, fnum(leave), un));
            let mut first = true;
            let (rr, rise) = (rt.dia / 2.0, |rho: f64| rg.rise(rho));
            let mut cleared = Cleared::new(&rp);
            for li in 0..n {
                let z = -dz * (li as f64 + 1.0);
                e.pn = li + 1;
                // rows, zigzag: left to right, then right to left
                let mut segs: Vec<([f64; 2], [f64; 2])> = Vec::new();
                let mut ltr = true;
                let mut cj = 0;
                while cj < rp.ny {
                    let runs = rp.runs(cj, z as f32);
                    let y = rp.y(cj);
                    let mut row: Vec<([f64; 2], [f64; 2])> = runs.iter().map(|&(a, b)| ([rp.x(a), y], [rp.x(b), y])).collect();
                    if !ltr { row.reverse(); row = row.into_iter().map(|(a, b)| (b, a)).collect(); }
                    if !row.is_empty() { ltr = !ltr; }
                    segs.extend(row);
                    cj += rstep;
                }
                // The rows leave scallops where the cleared area ends along them (the round cutter's end between two rows), so the
                // ends of the runs of every row are followed once more, row after row, which cuts those walls straight.
                for left in [true, false] {
                    let mut before: Vec<[f64; 2]> = Vec::new();
                    for cj in 0..rp.ny {
                        let y = rp.y(cj);
                        let runs = rp.runs(cj, z as f32);
                        // only the outer wall: the first start and the last end of the row
                        let now: Vec<[f64; 2]> = if left { runs.first().map(|&(a, _)| [rp.x(a), y]) } else { runs.last().map(|&(_, b)| [rp.x(b), y]) }.into_iter().collect();
                        for pt in &now {
                            let near = before.iter().filter(|q| (q[0] - pt[0]).abs() <= 2.0 * rp.gc + 1e-6).min_by(|p, q| (p[0] - pt[0]).abs().total_cmp(&(q[0] - pt[0]).abs()));
                            if let Some(q) = near { if rp.open_line(*q, *pt, z as f32) { segs.push((*q, *pt)); } }
                        }
                        before = now;
                    }
                }
                let mut prev: Option<[f64; 2]> = None;
                for (a, b) in segs {
                    let linked = prev.is_some_and(|p| (p[0] - a[0]).hypot(p[1] - a[1]) < 3.0 * rt.dia && rp.open_line(p, a, z as f32));
                    if linked {
                        if let Some(p) = prev { cleared.cut(p, a, z, rr, &rise); }
                        e.go("G1", Some(a[0]), Some(a[1]), Some(z0 + z), rt.feed);
                    } else {
                        e.go("G0", None, None, Some(if first { sz } else { z0 + hop }), 0.0);
                        e.go("G0", Some(a[0]), Some(a[1]), None, 0.0);
                        // down in a rapid move only to just above the highest stock under the cutter: the layers above leave ledges
                        // beside the high parts of the model, and a start next to one is under the cutter's edge
                        let drop = (cleared.tip_height(a, rr, &rise).max(z) + 0.3).min(hop);
                        e.go("G0", None, None, Some(z0 + drop), 0.0);
                        e.go("G1", None, None, Some(z0 + z), rt.plunge);
                    }
                    first = false;
                    cleared.cut(a, b, z, rr, &rise);
                    e.go("G1", Some(b[0]), Some(b[1]), Some(z0 + z), rt.feed);
                    prev = Some(b);
                }
            }
            e.go("G0", None, None, Some(sz), 0.0);
            e.alt = false;
            layers = n;
        } else {
            notes.push(tr_f("{pre}nothing to rough: the model is flat.", &[("pre", &pre)]));
        }
    } else if !o.p.r_off {
        notes.push(tr_f("{pre}no roughing tool chosen: the finishing tool cuts everything (slow, and hard on the tool). Pick a flat end mill as the roughing tool.", &[("pre", &pre)]));
    }

    let mut nlines = 0usize;
    if !o.p.f_off {
        // 2. finishing with the main tool, lines along X following the surface
        let fp = Footprint::new(g, tool.dia / 2.0, |rho| fgeo.rise(rho));
        let fso = o.p.f_so.filter(|v| *v > 0.0).unwrap_or(tool.so);
        let step = ((tool.dia * fso / 100.0 / g).round() as usize).max(1);
        if step as f64 * g > tool.dia * fso / 100.0 * 1.6 { notes.push(tr_f("{pre}the model's resolution ({v} {un}) limits the finishing line spacing; re-import it finer for a smoother surface.", &[("pre", &pre), ("v", &fnum(g)), ("un", &un)])); }
        let margin = (((tool.dia / 2.0 + 0.2) / g).ceil() as usize).max(((rough_reach - (2.0 * (tool.dia / 2.0) * leave - leave * leave).max(0.0).sqrt().min(tool.dia / 2.0)) / g).ceil().max(0.0) as usize).min(f.pad);
        // the lines along X, along Y (the surface turned, and the lines turned back), or both, X first
        let dir = o.p.f_dir.as_deref().unwrap_or("x");
        let mut sets: Vec<Vec<Vec<[f64; 3]>>> = Vec::new();
        if dir != "y" { sets.push(finish_lines(&f, &fp, margin, step, 0.01)); }
        if dir == "y" || dir == "xy" {
            let ft = f.transposed();
            let mut ls = finish_lines(&ft, &fp, margin, step, 0.01);
            for l in ls.iter_mut() { for p in l.iter_mut() { *p = [p[1], p[0], p[2]]; } }
            sets.push(ls);
        }
        select_tool(e, ts, mach, tool, sz, &fnum(tool.dia), un);
        e.g.push(format!("(Operation {}: relief, finishing, {} {} {}, lines {} {} apart)", k + 1, fgeo.shape.label(), fnum(tool.dia), un, fnum(step as f64 * g), un));
        let mut count = 0usize;
        for (si, lines) in sets.iter().enumerate() {
            if si == 1 { e.g.push(format!("(Operation {}: relief, finishing, second direction)", k + 1)); }
            // only the stretches that cut: the light parts of a picture and the margin around it are left alone, with a lift between the pieces
            let (mut first, mut at_end, mut prev_li) = (true, false, 0usize);
            for (li, line) in lines.iter().enumerate() {
                let pts: Vec<[f64; 3]> = if li % 2 == 1 { line.iter().rev().copied().collect() } else { line.clone() };
                for (run, from_start, to_end) in crate::relief::cut_runs(&pts, 0.02) {
                    count += 1;
                    e.pn = layers + count;
                    let a = run[0];
                    if first {
                        // the first run of a direction: up, across to its start, down (the end of the last line is far away)
                        e.go("G0", None, None, Some(if si == 0 { sz } else { z0 + hop }), 0.0);
                        e.go("G0", Some(a[0]), Some(a[1]), None, 0.0);
                        e.go("G0", None, None, Some(z0 + hop), 0.0);
                        e.go("G1", None, None, Some(z0 + a[2]), tool.plunge);
                    } else if at_end && from_start && prev_li + 1 == li {
                        // from the end of one line to the start of the next, without lifting
                        e.go("G1", Some(a[0]), Some(a[1]), Some(z0 + a[2]), tool.feed);
                    } else {
                        e.go("G0", None, None, Some(z0 + hop), 0.0);
                        e.go("G0", Some(a[0]), Some(a[1]), None, 0.0);
                        e.go("G1", None, None, Some(z0 + a[2]), tool.plunge);
                    }
                    first = false;
                    at_end = to_end;
                    prev_li = li;
                    for p in &run[1..] { e.go("G1", Some(p[0]), Some(p[1]), Some(z0 + p[2]), tool.feed); }
                }
            }
        }
        nlines = count;
        e.go("G0", None, None, Some(sz), 0.0);
        if dir == "xy" { notes.push(tr_f("{pre}finishing in both directions takes twice as long; the second pass evens out the ridges the first one leaves between its lines.", &[("pre", &pre)])); }
        if tool.shape == "flat" { notes.push(tr_f("{pre}a flat end mill as the finishing tool leaves a stepped surface; use a ball nose.", &[("pre", &pre)])); }
    }
    // 3. detail: a smaller ball finishes only what the finishing ball could not reach
    let detail = if o.p.f_off { None } else { o.p.detail_tool().and_then(|id| data.tools.iter().find(|t| t.id == id)) };
    if let Some(dt) = detail {
        if !(dt.dia > 0.0 && dt.so > 0.0 && dt.feed > 0.0 && dt.plunge > 0.0) { return Err(tr_f("Operation {n}: check the detail tool's values", &[("n", &(k + 1))])); }
        let dgeo = ToolGeo::new(dt);
        if dt.dia >= tool.dia {
            notes.push(tr_f("{pre}the detail tool ({v} {un}) is not smaller than the finishing tool ({v2} {un2}): choose a smaller ball nose.", &[("pre", &pre), ("v", &fnum(dt.dia)), ("un", &un), ("v2", &fnum(tool.dia)), ("un2", &un)]));
        } else {
            use crate::relief::{dilate, leftover_mask, detail_lines};
            let big = Footprint::new(g, tool.dia / 2.0, |rho| fgeo.rise(rho));
            let bm = (((tool.dia / 2.0 + 0.2) / g).ceil() as usize).min(f.pad);
            let mask = leftover_mask(&f, &big, bm, 0.05);
            let total = ((f.nx - 2 * f.pad) * (f.ny - 2 * f.pad)).max(1);
            let left = mask.iter().filter(|v| **v).count();
            if left == 0 {
                notes.push(tr_f("{pre}the finishing tool reaches the whole surface: the detail tool is not needed.", &[("pre", &pre)]));
            } else {
                let rc = ((dt.dia / 2.0 / g).ceil() as usize).max(1);
                let need = dilate(&mask, f.nx, f.ny, rc);
                let small = Footprint::new(g, dt.dia / 2.0, |rho| dgeo.rise(rho));
                let dso = o.p.d_so.filter(|v| *v > 0.0).unwrap_or(dt.so);
                let step = ((dt.dia * dso / 100.0 / g).round() as usize).max(1);
                let rows = detail_lines(&f, &small, &need, step, 2 * rc, 0.01);
                select_tool(e, ts, mach, dt, sz, &fnum(dt.dia), un);
                e.det = true;
                e.g.push(format!("(Operation {}: relief, detail, {} {} {}, lines {} {} apart)", k + 1, dgeo.shape.label(), fnum(dt.dia), un, fnum(step as f64 * g), un));
                let mut n = 0usize;
                let mut first = true;
                for (ri, row) in rows.iter().enumerate() {
                    let row: Vec<&Vec<[f64; 3]>> = if ri % 2 == 1 { row.iter().rev().collect() } else { row.iter().collect() };
                    for seg in row {
                        let pts: Vec<[f64; 3]> = if ri % 2 == 1 { seg.iter().rev().copied().collect() } else { seg.clone() };
                        n += 1;
                        e.pn = layers + nlines + n;
                        let a = pts[0];
                        e.go("G0", None, None, Some(if first { sz } else { z0 + hop }), 0.0);
                        e.go("G0", Some(a[0]), Some(a[1]), None, 0.0);
                        e.go("G1", None, None, Some(z0 + a[2]), dt.plunge);
                        first = false;
                        for p in &pts[1..] { e.go("G1", Some(p[0]), Some(p[1]), Some(z0 + p[2]), dt.feed); }
                    }
                }
                e.go("G0", None, None, Some(sz), 0.0);
                e.det = false;
                notes.push(tr_f("{pre}the detail tool finishes the {pct}% of the surface the finishing tool could not reach.", &[("pre", &pre), ("pct", &format!("{:.0}", 100.0 * left as f64 / total as f64))]));
            }
        }
    }
    let _ = sz_init;
    Ok(())
}

/// `tool` with an operation's custom feeds and speeds, held to the machine's limits (with a note when they were held).
fn custom_tool(cf: &CustomFeeds, tool: &Tool, machine: &Machine, notes: &mut Vec<String>, pre: &str, which: &str) -> Tool {
    let asked = cf.apply(tool);
    let what = machine.hold_text(&asked);
    if !what.is_empty() {
        let who = if which.is_empty() { String::new() } else { format!(" ({which})") };
        notes.push(tr_f("⚠ {pre}Custom feeds and speeds{who} held to the machine's limits: {what}.", &[("pre", &pre), ("who", &who), ("what", &what)])); // the sign first, like every warning note
    }
    machine.hold(&asked)
}

/// Numbers no machine could use: a damaged or hand-edited project file can hold them, and they would make the generator run for
/// hours, use all the memory or write infinite times. They are refused with a message instead.
fn sanity(data: &ProjectData) -> Result<(), String> {
    let ok = |v: f64, max: f64| v.is_finite() && v.abs() <= max;
    let st = &data.stock;
    if !(ok(st.w, 1e5) && ok(st.h, 1e5) && ok(st.t, 1e5)) { return Err(tr("The stock size is out of range (up to 100 m).").into()); }
    if !ok(data.job.safe, 1e4) { return Err(tr("The safe Z is out of range.").into()); }
    for t in &data.tools {
        if !(ok(t.dia, 1e3) && ok(t.pd, 1e4) && ok(t.so, 1e4) && ok(t.feed, 1e6) && ok(t.plunge, 1e6) && ok(t.rpm, 1e6)) {
            return Err(tr_f("Tool {v}: a value is out of range.", &[("v", &(if t.name.is_empty() { &t.id } else { &t.name }))]));
        }
    }
    if data.loops.iter().any(|l| l.pts.iter().any(|v| !ok(*v as f64, 1e9))) { return Err(tr("A shape has a point far outside any work area.").into()); }
    for o in &data.ops {
        if !ok(o.p.depth, 1e4) { return Err(tr("An operation's depth is out of range.").into()); }
    }
    Ok(())
}

/// Photo V-carve: the picture etched with a V-bit along parallel lines, deeper where it is darker (see `photo.rs`).
fn photo_op(e: &mut Em, ts: &mut ToolSt, notes: &mut Vec<String>, data: &ProjectData, machine: &Machine, o: &Operation, k: usize, mach: bool) -> Result<(), String> {
    use crate::photo::{lines, Pass, Tones};
    let pre = format!("Op {}: ", k + 1);
    let un = if e.imp { "in" } else { "mm" };
    let ku = e.ku;
    let Some(rel) = &data.relief else { return Err(tr_f("Operation {n}: import a picture first (File menu, Import picture)", &[("n", &(k + 1))])); };
    let tool = data.tools.iter().find(|t| t.id == o.p.tool).ok_or_else(|| tr_f("Operation {n}: choose a tool (Manage… to create one)", &[("n", &(k + 1))]))?;
    if !matches!(tool.shape.as_str(), "vbit" | "engrave" | "taper") { return Err(tr_f("Operation {n}: Photo V-carve needs a V-bit or an engraving bit", &[("n", &(k + 1))])); }
    let tool_own;
    let tool = match &o.p.custom { Some(cf) => { tool_own = custom_tool(cf, tool, machine, notes, &pre, ""); &tool_own } None => tool };
    let depth = o.p.depth;
    if !(tool.dia > 0.0 && depth > 0.0 && tool.feed > 0.0 && tool.plunge > 0.0) { return Err(tr_f("Operation {n}: check tool, depth and feed values", &[("n", &(k + 1))])); }
    let z0 = if o.p.air || data.job.air { air_lift(depth) } else { 0.0 };
    let sz = data.job.safe + z0;
    let hop = data.job.safe.min(1.0);
    let geo = ToolGeo::new(tool);
    // the groove at full depth is as wide as the lines are far apart (at 100 %), so black leaves no flat wood between them
    let wmax = 2.0 * geo.r_at(depth);
    if !(wmax > 0.0) { return Err(tr_f("Operation {n}: check tool, depth and feed values", &[("n", &(k + 1))])); }
    let pct = o.p.f_so.filter(|v| *v > 0.0).unwrap_or(100.0).clamp(20.0, 400.0);
    let spacing = wmax * pct / 100.0;
    let st = &data.stock;
    if depth > st.t + 1e-6 { notes.push(tr_f("⚠ {pre}depth exceeds stock thickness.", &[("pre", &pre)])); }
    let (mw, mh) = rel.size();
    if rel.x < -1e-6 || rel.y < -1e-6 || rel.x + mw > st.w + 1e-6 || rel.y + mh > st.h + 1e-6 {
        notes.push(tr_f("⚠ {pre}the picture ({mw} x {mh} mm) extends beyond the stock.", &[("pre", &pre), ("mw", &format!("{:.0}", mw)), ("mh", &format!("{:.0}", mh))]));
    }
    if spacing < 0.15 { notes.push(tr_f("⚠ {pre}the lines are only {v} {un} apart: that is finer than most machines can follow; use a bigger depth or a wider bit.", &[("pre", &pre), ("v", &format!("{:.2}", spacing / ku)), ("un", &un)])); }
    let dec = if e.imp { 4 } else { 3 };
    let fnum = move |v: f64| num(to_fixed(v / ku, dec));
    let tones = Tones::new(rel);
    let dir = o.p.f_dir.as_deref().unwrap_or("x");
    let mut sets = Vec::new();
    let (p1, p2) = if dir == "xy" { (Pass::First, Pass::Second) } else { (Pass::Single, Pass::Single) };
    if dir == "x" || dir == "xy" { sets.push(lines(&tones, depth, spacing, true, 0.01, p1)); }
    if dir == "y" { sets.push(lines(&tones, depth, spacing, false, 0.01, p1)); }
    if dir == "xy" { sets.push(lines(&tones, depth, spacing, false, 0.01, p2)); }
    select_tool(e, ts, mach, tool, sz, &fnum(tool.dia), un);
    e.g.push(format!("(Operation {}: photo V-carve, {} {} {}, lines {} {} apart, up to {} {} deep)", k + 1, geo.shape.label(), fnum(tool.dia), un, fnum(spacing), un, fnum(depth), un));
    let mut count = 0usize;
    let mut first = true;
    for (si, set) in sets.iter().enumerate() {
        if si == 1 { e.g.push(format!("(Operation {}: photo V-carve, second direction)", k + 1)); }
        for line in set {
            count += 1;
            e.pn = count;
            for run in line {
                let a = run[0];
                e.go("G0", None, None, Some(if first { sz } else { z0 + hop }), 0.0);
                e.go("G0", Some(a[0]), Some(a[1]), None, 0.0);
                e.go("G0", None, None, Some(z0 + hop.min(0.5)), 0.0);
                e.go("G1", None, None, Some(z0 + a[2]), tool.plunge);
                first = false;
                for p in &run[1..] { e.go("G1", Some(p[0]), Some(p[1]), Some(z0 + p[2]), tool.feed); }
            }
        }
    }
    e.go("G0", None, None, Some(sz), 0.0);
    if count == 0 { notes.push(tr_f("{pre}the picture is too light: nothing is cut.", &[("pre", &pre)])); }
    if dir == "xy" { notes.push(tr_f("{pre}lines in both directions: the second direction crosses only the darker parts, for deeper blacks.", &[("pre", &pre)])); }
    Ok(())
}

pub fn generate(data: &ProjectData, units: Units) -> Result<Output, String> {
    sanity(data)?;
    let ku = units.factor();
    let un = units.name();
    let imp = units == Units::Imperial;
    let fl = |v: f64| to_fixed(v / ku, if imp { 4 } else { 3 });
    let st = &data.stock;
    let mut machine = data.machine.clone().unwrap_or_default();
    // a speed or time factor of zero would make the time infinite
    crate::machines::normalize(&mut machine);
    let mut limit_notes: Vec<String> = Vec::new();
    let limited;
    let data = if machine.rpm_min.is_some() || machine.rpm_max.is_some() || machine.feed_max.is_some() || machine.plunge_max.is_some() {
        let mut d = data.clone();
        let used = serde_json::to_string(&d.ops).unwrap_or_default();
        for t in d.tools.iter_mut() {
            if !used.contains(&format!("\"{}\"", t.id)) { continue; }
            let (r0, f0, p0) = (t.rpm, t.feed, t.plunge);
            let h = machine.hold(t);
            let mut what: Vec<String> = vec![];
            if h.rpm != r0 { what.push(format!("spindle {} rpm (tool: {})", num(h.rpm), num(r0))); }
            if h.feed != f0 { what.push(format!("feed {} {}/min (tool: {})", num(fl(h.feed)), un, num(fl(f0)))); }
            if h.plunge != p0 { what.push(format!("plunge {} {}/min (tool: {})", num(fl(h.plunge)), un, num(fl(p0)))); }
            if !what.is_empty() { limit_notes.push(tr_f("⚠ {tool}: held to the machine's limits, {what}.", &[("tool", &if t.name.is_empty() { tr("Tool") } else { &t.name }), ("what", &what.join(", "))])); }
        }
        for t in d.tools.iter_mut() { *t = machine.hold(t); }
        limited = d;
        &limited
    } else { data };
    // air cut is per operation; an old project-level flag still applies to every operation
    let sz_init = data.job.safe + if data.job.air { 10.0 } else { 0.0 };
    let (ox, oy) = zero_offsets(st);
    let zt = if st.zm == "top" { 0.0 } else { st.t - st.zh };
    let mut e = Em { g: vec![], cur: [ox, oy, sz_init], lf: None, time: 0.0, tc: 0.0, pn: 0, oi: 0, lap: false, pw: None, last_ring: None, link_ok: false, troch_lines: vec![], moves: vec![], lastg: 0, alt: false, det: false, marks: vec![], lead_skipped: 0, helix_skipped: 0, ox, oy, zt, ku, imp, rap: machine.rapid, tsc: machine.tsc, spin: if data.job.marlin() { 0.0 } else { machine.spin_up_s() }, rates: machine.rates(), capped: 0, marlin: data.job.marlin() };
    let mut notes: Vec<String> = limit_notes;

    if data.loops.iter().filter(|l| !data.ops.iter().any(|o| o.id == l.op && o.p.surf)).any(|l| l.pts.chunks_exact(2).any(|p| (p[0] as f64) < 0.0 || (p[1] as f64) < 0.0 || (p[0] as f64) > st.w * S || (p[1] as f64) > st.h * S)) {
        notes.push(tr("⚠ Shapes extend beyond the stock.").into());
    }
    if data.loops.iter().any(|l| !data.ops.iter().any(|o| o.id == l.op)) { notes.push(tr("Some shapes have no operation (not machined).").into()); }
    if st.w > machine.x + 1e-6 || st.h > machine.y + 1e-6 || st.t > machine.z + 1e-6 {
        notes.push(tr_f("⚠ The stock is larger than the machine work area ({v} × {v2} × {v3} {un}).", &[("v", &num(fl(machine.x))), ("v2", &num(fl(machine.y))), ("v3", &num(fl(machine.z))), ("un", &un)]));
    }
    let mach = data.job.mach();
    e.g.push(format!("(PutiaCNC - {})", data.job.dialect_name()));
    e.g.push(format!("(Stock {} x {} x {} {}; XY0 = {} of stock, Z0 = {})", num(fl(st.w)), num(fl(st.h)), num(fl(st.t)), un, zero_label(&st.zr),
        if st.zm == "top" { "top surface".to_string() } else { format!("stock bottom + {} {}", num(fl(st.zh)), un) }));
    if e.marlin {
        // what Marlin knows: units and absolute moves. It has no work coordinate systems to pick, so the zero is where the operator sets it.
        e.g.push(if imp { "G20 G90" } else { "G21 G90" }.into());
        e.g.push("(Marlin: jog the tool to the zero of the job and set it there with G92 X0 Y0 Z0 before you run this file)".into());
        e.g.push("(Spindle: by hand. The program stops to ask you to start and stop it)".into());
    } else if mach {
        // metric or imperial, absolute, XY plane, feed per minute; cancel cutter compensation, tool length and canned cycles
        e.g.push(format!("{} G90 G17 G94", if imp { "G20" } else { "G21" }));
        e.g.push("G40 G49 G80".into());
        e.g.push(data.job.wcs_name().into());
    } else {
        // metric or imperial, absolute, XY plane, feed per minute, the work coordinate system (G54 unless the job says another): nothing is left over from before
        e.g.push(format!("{} G90 G17 G94 {}", if imp { "G20" } else { "G21" }, data.job.wcs_name()));
    }

    let custom = |s: &Option<String>| -> Vec<String> { s.as_deref().unwrap_or("").lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect() };
    let (start_code, end_code) = (custom(&machine.start_code), custom(&machine.end_code));
    // the machine's own start lines go in last, below, so arc fitting never sees them; remember where
    let start_at = e.g.len();

    // the tool may be wherever the last job or the zeroing left it, so lift to safe Z before anything moves sideways
    // (the moves below assume the tool is already there and write nothing, so this line is written by hand)
    e.g.push(format!("G0 Z{}", num(to_fixed((sz_init + zt) / ku, e.dec()))));
    let mut ts = ToolSt::default();
    let mut any = false;

    for (k, o) in data.ops.iter().enumerate() {
        e.oi = k;
        let pre = format!("Op {}: ", k + 1);
        if o.p.kind == "relief" {
            relief_op(&mut e, &mut ts, &mut notes, data, &machine, o, k, mach, sz_init)?;
            any = true;
            continue;
        }
        if o.p.kind == "photo" {
            photo_op(&mut e, &mut ts, &mut notes, data, &machine, o, k, mach)?;
            op_pause(&mut e, &mut ts, o, k, mach, data.job.safe + if o.p.air || data.job.air { air_lift(o.p.depth) } else { 0.0 });
            any = true;
            continue;
        }
        let mut mine: Vec<&LoopData> = data.loops.iter().filter(|l| l.op == o.id).collect();
        if o.p.kind != "drill" {
            let n = mine.len();
            mine.retain(|l| !crate::shapes::is_point(l));
            if mine.len() < n { notes.push(tr_f("{pre}{n} drill point(s) skipped: only Drill operations use points.", &[("pre", &pre), ("n", &(n - mine.len()))])); }
        }
        if mine.is_empty() { notes.push(no_shapes_note(k)); continue; }
        if o.p.kind == "draw" {
            draw_op(&mut e, &mut ts, &mut notes, data, o, k, mach, &mine)?;
            op_pause(&mut e, &mut ts, o, k, mach, data.job.safe + if o.p.air || data.job.air { air_lift(o.p.depth) } else { 0.0 });
            any = true;
            continue;
        }
        let tool = data.tools.iter().find(|t| t.id == o.p.tool)
            .ok_or_else(|| tr_f("Operation {n}: choose a tool (Manage… to create one)", &[("n", &(k + 1))]))?;
        if tool.shape == "pen" { return Err(tr_f("Operation {n}: a pen only draws; use a Draw operation for it, or choose a cutting tool", &[("n", &(k + 1))])); }
        // this operation's own feeds and speeds, held to the machine's limits like the tool's
        let tool_own;
        let tool = match &o.p.custom {
            Some(cf) => { tool_own = custom_tool(cf, tool, &machine, &mut notes, &pre, if matches!(o.p.kind.as_str(), "inlay" | "plug") { "V-bit" } else { "" }); &tool_own }
            None => tool,
        };
        let (dia, so, pd, feed, plunge) = (tool.dia, tool.so, tool.pd, tool.feed, tool.plunge);
        let depth = o.p.depth;
        let z0 = if o.p.air || data.job.air { air_lift(depth) } else { 0.0 };
        let sz = data.job.safe + z0;
        if !(dia > 0.0 && depth > 0.0 && pd > 0.0 && so > 0.0 && feed > 0.0 && plunge > 0.0) {
            return Err(tr_f("Operation {n}: check tool, depth and feed values", &[("n", &(k + 1))]));
        }
        let kind = o.p.kind.as_str();
        let geo = ToolGeo::new(tool);
        let rr = dia / 2.0;
        let closed: Vec<Path> = mine.iter().filter(|l| l.closed() && l.pts.len() / 2 > 2).map(|l| l.path()).collect();
        let open: Vec<Path> = mine.iter().filter(|l| !l.closed()).map(|l| l.path()).collect();
        if depth > st.t { notes.push(tr_f("⚠ {pre}depth exceeds stock thickness.", &[("pre", &pre)])); }
        // drilling goes by each shape's centre; the union of the shapes (slow when there are many) is not needed
        let region = if kind == "drill" { Vec::new() } else { clip::simplify_even_odd(&closed) };
        if kind != "online" && kind != "drill" && !open.is_empty() { notes.push(tr_f("{pre}{n} open path(s) skipped.", &[("pre", &pre), ("n", &open.len())])); }

        let pd = o.p.pass_depth.filter(|v| *v > 0.0).unwrap_or(pd);
        let nz = (depth / pd - 1e-9).ceil() as usize;
        // a pass depth of a thousandth of the depth would write millions of passes (and run the computer out of memory)
        if nz > 5000 { return Err(tr_f("Operation {n}: a pass depth of {v2} {un} for a depth of {v3} {un2} would take {nz} passes; raise the pass depth.", &[("n", &(k + 1)), ("v2", &num(pd / ku)), ("un", &un), ("v3", &num(fl(depth))), ("un2", &un), ("nz", &nz)])); }
        let zs: Vec<f64> = (0..nz).map(|i| -(depth / nz as f64) * (i as f64 + 1.0)).collect();
        let tab_h = o.p.tab_h.unwrap_or(2.0);
        let tabs_req = o.p.tabs && (kind == "outside" || kind == "inside" || kind == "online"); // open paths on a line are cut without tabs
        let tabs_on = tabs_req && tab_h > 0.0 && tab_h < depth - 1e-6;
        let adapt = o.p.adaptive && kind == "pocket";
        let so = if adapt { o.p.adaptive_so.filter(|v| *v > 0.0).unwrap_or(12.0).clamp(2.0, 40.0) } else { so };
        let mut ctx = OpCtx { kind, dia, so, adapt, plunge, feed, ramp: o.p.ramp, rev: false, helix: if o.p.helix && matches!(kind, "outside" | "inside" | "pocket") { Some((o.p.helix_d.filter(|v| *v > 0.0).unwrap_or(100.0).clamp(20.0, 400.0), o.p.helix_a.filter(|v| *v > 0.0).unwrap_or(3.0).clamp(0.5, 45.0))) } else { None }, z0, sz, zs: zs.clone(),
            tabs_on, ztab: -(depth - tab_h), tab_w: o.p.tab_w.unwrap_or(5.0), tab_n: o.p.tab_n.unwrap_or(4.0),
            lead: if kind == "outside" || kind == "inside" { o.p.lead.filter(|r| *r > 0.0).unwrap_or(0.0) } else { 0.0 },
            slow: if matches!(kind, "outside" | "inside" | "pocket") { o.p.cslow.filter(|p| *p > 0.0 && *p < 100.0).map_or(0.0, |p| p / 100.0) } else { 0.0 },
            troch: if kind == "pocket" && !adapt && o.p.troch { Some((dia * 0.2, dia * o.p.troch_so.filter(|v| *v > 0.0).unwrap_or(20.0).clamp(3.0, 60.0) / 100.0)) } else { None } };

        if kind == "inlay" || kind == "plug" {
            let female = kind == "inlay";
            let label = if female { "inlay pocket" } else { "inlay plug" };
            if !geo.cone { return Err(tr_f("Operation {n}: an inlay needs a V-bit, engraving or tapered tool; choose one in Manage…", &[("n", &(k + 1))])); }
            let Some(ft) = o.p.tool2.as_deref().and_then(|id| data.tools.iter().find(|t| t.id == id)) else {
                return Err(tr_f("Operation {n}: choose the flat end mill that clears the pocket and cuts the plug out", &[("n", &(k + 1))]));
            };
            if ToolGeo::new(ft).cone { return Err(tr_f("Operation {n}: the clearing tool of an inlay must be a flat end mill", &[("n", &(k + 1))])); }
            let ft_own;
            let ft = match &o.p.custom2 { Some(cf) => { ft_own = custom_tool(cf, ft, &machine, &mut notes, &pre, "flat end mill"); &ft_own } None => ft };
            if !(ft.dia > 0.0 && ft.pd > 0.0 && ft.so > 0.0 && ft.feed > 0.0 && ft.plunge > 0.0) {
                return Err(tr_f("Operation {n}: check the clearing tool's values", &[("n", &(k + 1))]));
            }
            if region.is_empty() { notes.push(tr_f("{pre}no closed shapes to cut.", &[("pre", &pre)])); continue; }
            if geo.rt > 1e-9 { notes.push(tr_f("{pre}the inlay assumes a sharp V-bit tip; with a tip radius the plug will not fit exactly.", &[("pre", &pre)])); }
            let tn = geo.tn;
            let pdepth = depth.min(geo.z_full);
            if depth > geo.z_full + 1e-6 { notes.push(tr_f("{pre}depth limited to {v} {un} (the V-bit diameter is reached).", &[("pre", &pre), ("v", &num(fl(pdepth))), ("un", &un)])); }
            // how far the walls slope sideways over the whole depth
            let total = pdepth * tn;
            let fit = o.p.fit.unwrap_or(0.05).max(0.0);
            let rf = ft.dia / 2.0;
            let hop = data.job.safe.min(1.0);
            let sv = (dia * so / 100.0 * 0.25).min(0.3).max(0.05);
            let fpd = o.p.pass_depth.filter(|v| *v > 0.0).unwrap_or(ft.pd);
            let conv = o.p.dir == "conv";
            let mkzs = |d: f64| -> Vec<f64> { let n = ((d / fpd) - 1e-9).ceil().max(1.0) as usize; (0..n).map(|i| -(d / n as f64) * (i as f64 + 1.0)).collect() };
            let fctx = |kind: &'static str, zs: Vec<f64>, rev: bool| OpCtx {
                kind, dia: ft.dia, so: ft.so, plunge: ft.plunge, feed: ft.feed, ramp: o.p.ramp, rev, helix: None, adapt: false, z0, sz, zs,
                tabs_on: false, ztab: 0.0, tab_w: 0.0, tab_n: 0.0, lead: 0.0, slow: 0.0, troch: None,
            };
            let ring_rev = !conv;
            let fdia = num(fl(ft.dia));
            let vtxt = format!("{} deg V-bit {} {}", num(if tool.angle != 0.0 { tool.angle } else { 60.0 }), num(fl(dia)), un);
            let ftxt = format!("flat {} {}", fdia, un);
            // V-bit rings: tip depth and the sideways position of the tool go together along the slope
            let mut rings: Vec<(Path, f64)> = Vec::new();
            if female {
                // the tool at offset d inside the outline has its tip d / tn deep, so the wall slopes at the cone's angle
                let mut cur = region.clone();
                let mut d = 0.0;
                loop {
                    let next = (d + sv).min(total);
                    if next - d < 1e-9 { break; }
                    cur = off_raw(&cur, -(next - d) * S);
                    d = next;
                    let q = clean_paths(&cur);
                    if q.is_empty() { break; }
                    let z = (d / tn).min(pdepth);
                    for p in q { rings.push((p, -z)); }
                    if d >= total - 1e-9 { break; }
                }
            } else {
                // plug: the V-bit runs along the wall of the boss, deepest at the base of the boss
                let base = if fit > 0.0 { off(&region, -fit * S) } else { region.clone() };
                let mut cur = base;
                let mut d = 0.0;
                loop {
                    let z = pdepth - d / tn;
                    if z < 0.02 || cur.is_empty() { break; }
                    let q = clean_paths(&cur);
                    if q.is_empty() { break; }
                    for p in q { rings.push((p, -z)); }
                    let step = sv.min(total - d);
                    if step < 1e-6 { break; }
                    cur = off_raw(&cur, -step * S);
                    d += step;
                }
                // shallow rings first
                rings.reverse();
            }
            if rings.is_empty() { notes.push(tr_f("{pre}no V-bit toolpath: the shapes are too thin for this depth.", &[("pre", &pre)])); }

            if female {
                // 1. flat end mill clears the floor, up to where the walls begin
                let floor = off(&region, -total * S);
                let zsf = mkzs(pdepth);
                let c = fctx("pocket", zsf.clone(), !conv);
                let mut jobs = mk_jobs(&c, &floor, &[], &[], rf);
                if jobs.is_empty() {
                    notes.push(tr_f("{pre}the floor is too narrow for the flat end mill; the V-bit cuts all of it.", &[("pre", &pre)]));
                } else {
                    select_tool(&mut e, &mut ts, mach, ft, sz, &fdia, un);
                    e.alt = true;
                    e.g.push(format!("(Operation {}: {}, clear the floor, {})", k + 1, label, ftxt));
                    for &z in &zsf { for j in jobs.iter_mut() { cut(&mut e, &c, j, &[z], &[]); } }
                    e.alt = false;
                }
                // 2. V-bit cuts the sloped walls
                select_tool(&mut e, &mut ts, mach, tool, sz, &num(fl(dia)), un);
                e.g.push(format!("(Operation {}: {}, sloped walls, {})", k + 1, label, vtxt));
                emit_rings(&mut e, &rings, ring_rev, z0, sz, hop, plunge, feed);
            } else {
                // 1. V-bit carves the sloped sides of the plug
                select_tool(&mut e, &mut ts, mach, tool, sz, &num(fl(dia)), un);
                e.g.push(format!("(Operation {}: {}, sloped sides, {})", k + 1, label, vtxt));
                emit_rings(&mut e, &rings, ring_rev, z0, sz, hop, plunge, feed);
                // 2. flat end mill cuts the plug out, through the stock
                let base = if fit > 0.0 { off(&region, -fit * S) } else { region.clone() };
                let zso = mkzs(st.t);
                let c = fctx("outside", zso.clone(), conv);
                let mut jobs = mk_jobs(&c, &base, &[], &[], rf);
                if jobs.is_empty() { notes.push(tr_f("{pre}nothing to cut out.", &[("pre", &pre)])); }
                else {
                    select_tool(&mut e, &mut ts, mach, ft, sz, &fdia, un);
                    e.alt = true;
                    e.g.push(format!("(Operation {}: {}, cut out through the stock, {})", k + 1, label, ftxt));
                    let guard: Vec<Path> = jobs.iter().filter(|j| !j.pocket || j.gen == 0).map(|j| j.p.clone()).collect();
                    for j in jobs.iter_mut() { cut(&mut e, &c, j, &zso, &guard); }
                    e.alt = false;
                    notes.push(tr_f("{pre}the plug is cut free of the stock: hold it down, and it is sanded flush after gluing.", &[("pre", &pre)]));
                }
            }
            any = true;
            continue;
        }

        let mut jobs: Vec<Job> = Vec::new();
        let mut vr: Vec<(Path, f64)> = Vec::new();
        let mut flat_clear: Option<(Tool, Vec<Path>, OpCtx, Vec<Job>, Vec<f64>)> = None;
        let mut by_pass = false;
        let mut holes: Vec<[f64; 2]> = Vec::new();
        // the walls cut to size in a last pass (when the depth passes left some stock on them)
        let mut fin: Vec<Job> = Vec::new();
        if kind == "drill" {
            let (mut wide, mut odd) = (0, 0);
            for l in mine.iter().filter(|l| l.closed() && l.pts.len() / 2 > 2) {
                let Some(b) = crate::shapes::bbox(l) else { continue };
                holes.push([(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0]);
                if (b[2] - b[0]).max(b[3] - b[1]) > dia * 1.1 + 1e-6 { wide += 1; }
                if !crate::shapes::is_circle(l) && !crate::shapes::is_point(l) { odd += 1; }
            }
            if wide > 0 { notes.push(tr_f("{pre}{n} hole(s) are wider than the tool, so they will come out the tool's size (use Pocket or Profile inside to cut them to size).", &[("pre", &pre), ("n", &wide)])); }
            if odd > 0 { notes.push(tr_f("{pre}{n} shape(s) are not circles; drilled at their centre.", &[("pre", &pre), ("n", &odd)])); }
            if !open.is_empty() { notes.push(tr_f("{pre}{n} open path(s) skipped.", &[("pre", &pre), ("n", &open.len())])); }
            // visit the holes in a short order: always the nearest one next, starting from where the tool is
            let mut from = [e.cur[0], e.cur[1]];
            let mut left = std::mem::take(&mut holes);
            while !left.is_empty() {
                let k = (0..left.len()).min_by(|&a, &b| {
                    let (da, db) = ((left[a][0] - from[0]).hypot(left[a][1] - from[1]), (left[b][0] - from[0]).hypot(left[b][1] - from[1]));
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                }).unwrap();
                from = left.remove(k);
                holes.push(from);
            }
        } else if kind == "vcarve" {
            if !(geo.cone || matches!(geo.shape, ShapeKind::Ball | ShapeKind::Arc)) { return Err(tr_f("Operation {n}: V-carve needs a V-bit, engraving, tapered, ball nose or arc profile tool (choose one in Manage…)", &[("n", &(k + 1))])); }
            let mut zmax = depth.min(geo.z_full);
            if depth > geo.z_full + 1e-6 { notes.push(tr_f("{pre}V-carve depth limited to {v} {un} (the tool diameter is reached).", &[("pre", &pre), ("v", &num(fl(zmax))), ("un", &un)])); }
            let sv = (dia * so / 100.0 * 0.25).min(0.3).max(0.05);
            // a flat floor: the V-bit carves only the sloped band down to the flat depth, and a flat end mill clears the floor inside it
            let mut dmax = f64::INFINITY;
            let mut left: Vec<Path> = Vec::new();
            if let Some(fd) = o.p.flat.filter(|v| *v > 1e-6) {
                if fd < zmax - 1e-9 { zmax = fd; }
                else if fd > zmax + 1e-9 { notes.push(tr_f("{pre}the flat depth ({v} {un}) is deeper than the V-carve depth, so it is {v2} {un2}.", &[("pre", &pre), ("v", &num(fl(fd))), ("un", &un), ("v2", &num(fl(zmax))), ("un2", &un)])); }
                if let Some(id) = o.p.tool2.as_deref() {
                    match data.tools.iter().find(|t| t.id == id) {
                        None => notes.push(tr_f("{pre}the flat end mill is not in the tool list: the V-bit clears the floor.", &[("pre", &pre)])),
                        Some(rt) if rt.shape != "flat" || !(rt.dia > 0.0 && rt.so > 0.0 && rt.feed > 0.0 && rt.plunge > 0.0 && rt.pd > 0.0) =>
                            notes.push(tr_f("{pre}\"Clear with\" needs a flat end mill with its values set: the V-bit clears the floor.", &[("pre", &pre)])),
                        Some(rt) => {
                            // this operation's own values for the flat end mill (the V-bit's are `custom`)
                            let rt_own;
                            let rt = match &o.p.custom2 { Some(cf) => { rt_own = custom_tool(cf, rt, &machine, &mut notes, &pre, "flat end mill"); &rt_own } None => rt };
                            // how far in from the edge the V-bit's wall reaches the flat depth: from there inwards the floor is flat
                            let (mut lo, mut hi) = (0.0_f64, geo.r);
                            for _ in 0..50 { let mid = (lo + hi) / 2.0; if geo.rise(mid) < zmax { lo = mid } else { hi = mid } }
                            let df = hi;
                            let area = off_raw(&region, -df * S);
                            let pd = o.p.pass_depth.filter(|v| *v > 0.0).unwrap_or(rt.pd).min(rt.pd);
                            let nz = (zmax / pd - 1e-9).ceil().clamp(1.0, 5000.0) as usize;
                            let zs: Vec<f64> = (0..nz).map(|i| -(zmax / nz as f64) * (i as f64 + 1.0)).collect();
                            let rctx = OpCtx { kind: "pocket", dia: rt.dia, so: rt.so, plunge: rt.plunge, feed: rt.feed, ramp: ctx.ramp, rev: o.p.dir != "conv", helix: None, adapt: false, z0: ctx.z0, sz: ctx.sz, zs: zs.clone(),
                                tabs_on: false, ztab: 0.0, tab_w: 5.0, tab_n: 4.0, lead: 0.0, slow: 0.0, troch: None };
                            let fj = if area.is_empty() { Vec::new() } else { mk_jobs(&rctx, &area, &[], &[], rt.dia / 2.0) };
                            if fj.is_empty() {
                                notes.push(tr_f("{pre}the flat floor is too narrow for the {v} {un} end mill (or there is none): the V-bit carves it all.", &[("pre", &pre), ("v", &num(fl(rt.dia))), ("un", &un)]));
                            } else {
                                dmax = df;
                                left = floor_left(&area, rt.dia / 2.0);
                                flat_clear = Some((rt.clone(), area, rctx, fj, zs));
                            }
                        }
                    }
                }
            }
            let mut cur = region.clone();
            let mut d = 0.0;
            // parts of the shape that die out between a ring and the next (a thin stroke, a narrow arm) would be left with a ridge up to the
            // step wide along their middle: carve their middle with finer steps. Each ring's check only needs that ring and the next, so the
            // checks are collected here and run side by side afterwards; their results go in front of the ring they belong to, as before.
            let mut checks: Vec<(usize, Vec<Path>, Vec<Path>, f64, f64)> = Vec::new();
            for _ in 1..3000 {
                let step = sv.min(dmax - d);
                if step < 1e-6 { break; }
                let next = off_raw(&cur, -step * S);
                let q = clean_paths(&next);
                if q.is_empty() { break; }
                checks.push((vr.len(), cur.clone(), next.clone(), step, d));
                cur = next;
                d += step;
                let z = -geo.rise(d).min(zmax);
                for p in q { vr.push((p, z)); }
            }
            {
                use rayon::prelude::*;
                let found: Vec<Vec<(Path, f64)>> = checks.par_iter().map(|(_, c, n, st, dd)| lost_parts(c, n, *st, *dd, &geo, zmax, dmax)).collect();
                // from the back, so the insert positions of the earlier rings stay right
                for ((at, ..), parts) in checks.iter().zip(found).rev() { vr.splice(*at..*at, parts); }
            }
            // the last full step overshoots the centre line: finish with smaller steps so that narrow parts
            // are carved right to their middle, not left with a ridge
            let mut step = sv;
            for _ in 0..40 {
                if d >= dmax - 1e-6 { break; }
                step /= 2.0;
                if step < 0.01 { break; }
                let next = off_raw(&cur, -step * S);
                let q = clean_paths(&next);
                if q.is_empty() { continue; }
                cur = next;
                d += step;
                let z = -geo.rise(d).min(zmax);
                for p in q { vr.push((p, z)); }
                step *= 2.0; // it fitted: try the same step again
            }
            // the corners and narrow parts of the floor that the end mill cannot get into: the V-bit clears them, tip at the floor's depth
            if flat_clear.is_some() && d >= dmax - 1e-3 && !left.is_empty() {
                vr.extend(floor_rings(&left, sv, -zmax));
                notes.push(tr_f("{pre}the V-bit clears the corners and narrow parts of the floor that the flat end mill is too big for.", &[("pre", &pre)]));
            }
            if flat_clear.is_some() && d < dmax - 1e-3 {
                // the shape ran out before the flat depth was reached: the V-bit has done it all
                flat_clear = None;
                notes.push(tr_f("{pre}the shape is narrower than the flat floor needs, so the V-bit carves it all and the flat end mill is not used.", &[("pre", &pre)]));
            }
        } else if geo.cone && kind != "online" {
            by_pass = true;
            notes.push(tr_f("{pre}{label}: walls are sloped, with the top edge on the line.", &[("pre", &pre), ("label", &crate::i18n::tr_dyn(geo.shape.label()))]));
            if kind == "pocket" { notes.push(tr_f("{pre}a pocket cut with a cone tool has a ridged floor (try V-carve or a flat tool).", &[("pre", &pre)])); }
        } else {
            let rm = if matches!(geo.shape, ShapeKind::Ball | ShapeKind::Arc) && depth < geo.z_full { geo.r_at(depth) } else { rr };
            if rm < rr - 1e-6 && kind != "online" { notes.push(tr_f("{pre}depth is below the ball radius, so the cut is narrower than the tool ({v} {un}).", &[("pre", &pre), ("v", &num(fl(rm * 2.0))), ("un", &un)])); }
            jobs = mk_jobs(&ctx, &region, &closed, &open, rm);
            // stock to leave: the depth passes keep `wl` away from the walls, and a finishing pass cuts them to size
            if let Some(wl) = o.p.w_leave.filter(|v| *v > 0.0 && matches!(kind, "outside" | "inside" | "pocket")).map(|v| v.min(2.0)) {
                let rough = mk_jobs(&ctx, &region, &closed, &open, rm + wl);
                if rough.is_empty() {
                    notes.push(tr_f("{pre}too narrow to leave {v} {un} on the walls: it is cut to size in one go.", &[("pre", &pre), ("v", &num(fl(wl))), ("un", &un)]));
                } else {
                    fin = if kind == "pocket" { off(&region, -rm * S).into_iter().map(|p| Job { p, closed: true, pocket: false, gen: 0, iv: None, troch: false, skin: false, entry: false }).collect() } else { std::mem::take(&mut jobs) };
                    jobs = rough;
                    notes.push(tr_f("{pre}the walls are cut {v} {un} oversize in the depth passes, then to size in a finishing pass.", &[("pre", &pre), ("v", &num(fl(wl))), ("un", &un)]));
                }
            }
        }
        ctx.rev = (kind == "inside" || kind == "pocket" || kind == "vcarve") != (o.p.dir == "conv");
        if if kind == "drill" { holes.is_empty() } else if kind == "vcarve" { vr.is_empty() } else { !by_pass && jobs.is_empty() } {
            // a pocket the main tool is too wide for is cut whole by its Corners tool, when it has one
            if kind == "pocket" && !by_pass {
                if let Some(id) = o.p.rest.as_deref() {
                    let before = e.moves.len();
                    rest_pass(&mut e, &mut ts, &mut notes, data, o, k, mach, &ctx, &region, tool, id);
                    if e.moves.len() > before {
                        let rn = data.tools.iter().find(|t| t.id == id).map(|t| tool_label(&t.name)).unwrap_or_default();
                        notes.push(tr_f("{pre}the {tool} is wider than the shape (about {w} {un}), so the whole pocket is cut with the Corners tool, the {corners}.",
                            &[("pre", &pre), ("tool", &tool_label(&tool.name)), ("w", &num(to_fixed(narrowest_width(&region, dia) / ku, 2))), ("un", &un), ("corners", &rn)]));
                        op_pause(&mut e, &mut ts, o, k, mach, sz);
                        any = true;
                        continue;
                    }
                }
            }
            notes.push(no_toolpath_reason(data, k, kind, tool, &region, &closed, ku, un).unwrap_or_else(|| tr_f("{pre}no toolpath (tool too large?).", &[("pre", &pre)])));
            continue;
        }
        if tabs_req && !tabs_on { notes.push(tr_f("{pre}tabs skipped: the tab height must be smaller than the cut depth.", &[("pre", &pre)])); }
        if tabs_on {
            if let Some(tp) = &o.p.tab_pts {
                let pts: Vec<[f64; 2]> = tp.iter().filter_map(|t| crate::shapes::tab_resolve(&data.loops, o.id, t).map(|r| r.0)).collect();
                assign_manual_tabs(&ctx, &mut jobs, &pts, &mut notes, &pre);
                assign_manual_tabs(&ctx, &mut fin, &pts, &mut Vec::new(), &pre);
            }
        }

        select_tool(&mut e, &mut ts, mach, tool, sz, &num(fl(dia)), un);
        e.g.push(format!("(Operation {}: {}, tool {} {}{})", k + 1, kind, num(fl(dia)), un,
            if geo.cone { format!(", {} deg", num(if tool.angle != 0.0 { tool.angle } else { 60.0 })) } else { String::new() }));

        if kind == "drill" {
            let hop = data.job.safe.min(1.0);
            for (idx, h) in holes.iter().enumerate() {
                e.pn = 0;
                e.go("G0", None, None, Some(if idx > 0 { z0 + hop } else { sz }), 0.0);
                e.go("G0", Some(h[0]), Some(h[1]), None, 0.0);
                e.go("G0", None, None, Some(z0 + 1.0), 0.0);
                for (i, &z) in zs.iter().enumerate() {
                    e.pn = i + 1;
                    e.go("G1", None, None, Some(z0 + z), plunge);
                    if i + 1 < zs.len() {
                        // peck: out of the hole to clear the chips, then back down to just above the bottom
                        e.go("G0", None, None, Some(z0 + 1.0), 0.0);
                        e.go("G0", None, None, Some(z0 + z + 0.3), 0.0);
                    }
                }
                e.go("G0", None, None, Some(z0 + hop), 0.0);
            }
            e.go("G0", None, None, Some(sz), 0.0);
        } else if kind == "vcarve" {
            let hop = data.job.safe.min(1.0);
            for (idx, (p, z)) in vr.iter().enumerate() {
                let mut pts = path_f(p, ctx.rev, true);
                let a = pts[0];
                e.pn = idx + 1;
                e.go("G0", None, None, Some(if idx > 0 { z0 + hop } else { sz }), 0.0);
                e.go("G0", Some(a[0]), Some(a[1]), None, 0.0);
                e.go("G1", None, None, Some(z0 + z), plunge);
                for q in pts.drain(..) { e.go("G1", Some(q[0]), Some(q[1]), Some(z0 + z), feed); }
            }
            e.go("G0", None, None, Some(sz), 0.0);
            // then the flat floor with the flat end mill, down to the flat depth
            if let Some((rt, area, rctx, mut fj, zs)) = flat_clear.take() {
                let (ku, un2) = (e.ku, if e.imp { "in" } else { "mm" });
                let dia_txt = num(to_fixed(rt.dia / ku, 4));
                select_tool(&mut e, &mut ts, mach, &rt, sz, &dia_txt, un2);
                e.g.push(format!("(Operation {}: V-carve, flat floor, tool {} {})", k + 1, dia_txt, un2));
                e.alt = true;
                run_jobs(&mut e, &rctx, &mut fj, &area, &zs, &[]);
                e.alt = false;
            }
        } else if by_pass {
            for &z in &zs {
                let mut jb = mk_jobs(&ctx, &region, &closed, &open, geo.r_at(-z));
                let guard: Vec<Path> = jb.iter().filter(|j| !j.pocket || j.gen == 0).map(|j| j.p.clone()).collect();
                run_jobs(&mut e, &ctx, &mut jb, &region, &[z], &guard);
            }
        } else if kind == "pocket" {
            run_jobs(&mut e, &ctx, &mut jobs, &region, &zs, &[]);
            finish_pass(&mut e, &ctx, &mut fin, &region, &zs, tool, depth, k);
            if let Some(id) = o.p.rest.as_deref() {
                rest_pass(&mut e, &mut ts, &mut notes, data, o, k, mach, &ctx, &region, tool, id);
            }
        } else {
            let guard: Vec<Path> = jobs.iter().filter(|j| !j.pocket || j.gen == 0).map(|j| j.p.clone()).collect();
            run_jobs(&mut e, &ctx, &mut jobs, &region, &zs, &guard);
            finish_pass(&mut e, &ctx, &mut fin, &region, &zs, tool, depth, k);
        }
        if e.helix_skipped > 0 {
            notes.push(tr_f("{pre}helical entry skipped on {n} path(s): not enough room for the circle, so they enter as the Ramp in setting says.", &[("pre", &pre), ("n", &e.helix_skipped)]));
            e.helix_skipped = 0;
        }
        if e.lead_skipped > 0 {
            notes.push(tr_f("{pre}lead-in/out skipped on {n} path(s): not enough room for the arc.", &[("pre", &pre), ("n", &e.lead_skipped)]));
            e.lead_skipped = 0;
        }
        // a pause the operator asked for: lift, stop the spindle, wait; the next operation starts the spindle again
        op_pause(&mut e, &mut ts, o, k, mach, sz);
        any = true;
    }
    if !any {
        // say why, operation by operation, when we know; the general advice only when nothing more specific is known
        let why: Vec<&String> = notes.iter().filter(|n| n.starts_with("Op ")).collect();
        return Err(if why.is_empty() { tr_f("No toolpath: attach closed shapes to an operation (or the tool is too large). {notes}", &[("notes", &notes.join(" "))]) }
            else { tr_f("No toolpath. {why}", &[("why", &why.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" "))]) });
    }
    if ts.spun && e.marlin { e.stop(false, "Stop the spindle, then resume"); } else if ts.spun { e.g.push("M5".into()); }
    e.g.push("G0 X0 Y0".into());
    // Marlin has no end-of-program word (M30 would delete a file on its SD card)
    if e.marlin { e.g.push("(End of program)".into()); } else { e.g.push(if mach { "M30" } else { "M2" }.into()); }
    let cut_len: f64 = e.moves.iter().filter(|m| m.cut).map(|m| ((m.to[0] - m.from[0]).powi(2) + (m.to[1] - m.from[1]).powi(2) + (m.to[2] - m.from[2]).powi(2)).sqrt()).sum();
    if machine.arcs != Some(true) && !e.troch_lines.is_empty() {
        // trochoidal loops are always written as arcs (as plain short lines the machine would slow down at every corner)
        let mut n = 0;
        for &(a, b) in e.troch_lines.clone().iter().rev() {
            let (lines, k) = crate::arcs::fit_arcs(&e.g[a..b.min(e.g.len())], e.dec(), ku);
            if k > 0 { e.g.splice(a..b.min(e.g.len()), lines); n += k; }
        }
        if n > 0 { notes.push(tr_f("Trochoidal loops written as {n} G2/G3 arcs: run an air cut first if this machine has not done arcs before.", &[("n", &n)])); }
    }
    if machine.arcs == Some(true) {
        let (lines, n) = crate::arcs::fit_arcs(&e.g, e.dec(), ku);
        if n > 0 { e.g = lines; notes.push(tr_n(n as u64, "{n} arc written as G2/G3: shorter file; run an air cut first if this machine has not done arcs before.", "{n} arcs written as G2/G3: shorter file; run an air cut first if this machine has not done arcs before.")); }
    }
    if !start_code.is_empty() || !end_code.is_empty() {
        let last = e.g.len().saturating_sub(1);
        for (k, l) in end_code.iter().enumerate() { e.g.insert(last + k, l.clone()); }
        for (k, l) in start_code.iter().enumerate() { e.g.insert(start_at + k, l.clone()); }
        notes.push(tr_f("{machine}: {start} and {end} of your own G-code added; the time estimate does not include any moves in them.", &[("machine", &machine.name),
            ("start", &tr_n(start_code.len() as u64, "{n} start line", "{n} start lines")), ("end", &tr_n(end_code.len() as u64, "{n} end line", "{n} end lines"))]));
    }
    if e.marlin { e.g = e.g.into_iter().map(|l| marlin_comment(&l)).collect(); }
    if data.job.numbered { e.g = number_lines(e.g); }
    if e.capped > 0 { notes.push(tr_n(e.capped as u64, "{n} cutting move asked for more than the machine's top speed on an axis; the time estimate holds it down to it, as the controller does.", "{n} cutting moves asked for more than the machine's top speed on an axis; the time estimate holds them down to it, as the controller does.")); }
    // last of all, the text itself is read back by a checker that shares nothing with the code above
    notes.extend(crate::verify::hazards(&e.g));
    // with an acceleration set, the moves take what the machine really needs (the waits for the spindle stay as they were)
    if let Some(m) = machine.motion() {
        let before: f64 = e.moves.iter().map(|mv| mv.dt).sum();
        let after = crate::motion::retime(&mut e.moves, &m, machine.tsc);
        e.time += after - before;
        e.tc = e.moves.iter().filter(|mv| mv.cut).map(|mv| mv.dt).sum();
    }
    Ok(Output { lines: e.g, moves: e.moves, time_min: e.time, cut_time_min: e.tc, cut_len_mm: cut_len, notes, tab_marks: e.marks })
}

#[cfg(test)]
mod to_fixed_tests {
    use super::*;
    #[test]
    fn the_short_way_matches_the_long_way() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
        let mut vals: Vec<f64> = vec![0.125, 0.375, 2.5, -2.5, 1.005, 0.0005, 123.4565, -0.0049999, 0.0, -0.0, 1e14, 299.9995, 0.3, 4.35];
        for _ in 0..50_000 {
            let r = next();
            let mag = 10f64.powi((r % 9) as i32 - 3);
            let v = ((next() >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 2.0 * mag;
            vals.push(v);
            // values on a grid of halves of the last kept digit, where the ties live
            vals.push(((next() % 2_000_000) as f64 - 1_000_000.0) / 2000.0);
        }
        for &v in &vals { for dec in 0..=5 {
            let (a, b) = (to_fixed(v, dec), to_fixed_exact(v, dec));
            assert!(a == b || (a == 0.0 && b == 0.0), "{v} to {dec} places: {a} vs {b}");
        } }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_floor_the_end_mill_cannot_reach_is_its_square_corners_and_narrow_parts() {
        let sq = |w: f64, h: f64| -> Path { vec![[0, 0], [(w * S) as i64, 0], [(w * S) as i64, (h * S) as i64], [0, (h * S) as i64]].into_iter().map(|p| [p[0], p[1]]).collect() };
        // a 10 mm square floor, a 3 mm end mill: only the four corners are out of its reach (r² (1 - π/4) each)
        let left = floor_left(&[sq(10.0, 10.0)], 1.5);
        let a: f64 = left.iter().map(|p| clip::area(p).abs()).sum::<f64>() / (S * S);
        assert!((a - 4.0 * 1.5 * 1.5 * (1.0 - std::f64::consts::FRAC_PI_4)).abs() < 0.1, "{a}");
        // a 2 mm wide strip is too narrow for it: all of it is left for the V-bit
        let left = floor_left(&[sq(20.0, 2.0)], 1.5);
        let a: f64 = left.iter().map(|p| clip::area(p).abs()).sum::<f64>() / (S * S);
        assert!((a - 40.0).abs() < 0.5, "{a}");
        // the V-bit's rings for it stay inside the piece, at the floor's depth
        let rings = floor_rings(&left, 0.3, -2.5);
        assert!(!rings.is_empty() && rings.iter().all(|(_, z)| *z == -2.5));
    }
    #[test]
    fn to_fixed_matches_javascript() {
        assert_eq!(to_fixed(0.0625, 3), 0.063); // exact tie rounds up, like JS
        assert_eq!(to_fixed(2.5, 0), 3.0);
        assert_eq!(to_fixed(-0.0005, 3), -0.001);
        assert_eq!(to_fixed(1.005, 2), 1.0); // 1.005 is really 1.00499999999999989...
        assert_eq!(to_fixed(60.3535, 3), 60.353); // the double is 60.35349999..., so JS also gives 60.353
        assert_eq!(to_fixed(8.345, 2), 8.35); // 8.3450000000000006394..., rounds up
        assert_eq!(num(to_fixed(-0.0001, 3)), "0");
        assert_eq!(num(5.0), "5");
        assert_eq!(num(0.5), "0.5");
    }
    fn drill_project(depth: f64, pass: Option<f64>) -> ProjectData {
        let mut d = crate::shapes::blank_project().data;
        d.loops.clear();
        d.loops.push(crate::shapes::new_circle([100.0, 20.0], 1.5, 1));
        d.loops.push(crate::shapes::new_circle([10.0, 10.0], 1.5, 1));
        d.loops.push(crate::shapes::new_circle([12.0, 30.0], 1.5, 1));
        d.ops.clear();
        let mut p = crate::shapes::default_op_params(&d.tools[0].id);
        p.kind = "drill".into();
        p.depth = depth;
        p.pass_depth = pass;
        d.ops.push(Operation { id: 1, p });
        d
    }

    #[test]
    fn drill_visits_each_hole_nearest_first_and_pecks() {
        let d = drill_project(6.0, Some(2.0));
        let o = generate(&d, Units::Metric).unwrap();
        // the nearest hole to the origin first, then the next closest, then the far one
        let plunges: Vec<[f64; 2]> = o.moves.iter().filter(|m| m.cut && m.to[2] < m.from[2]).map(|m| [m.to[0], m.to[1]]).collect();
        let mut order: Vec<[f64; 2]> = vec![];
        for p in plunges { if order.last() != Some(&p) { order.push(p); } }
        assert_eq!(order, vec![[10.0, 10.0], [12.0, 30.0], [100.0, 20.0]]);
        // 6 mm in 2 mm pecks = 3 plunges per hole, never any sideways cutting
        assert_eq!(o.moves.iter().filter(|m| m.cut).count(), 9);
        assert!(o.moves.iter().filter(|m| m.cut).all(|m| m.from[0] == m.to[0] && m.from[1] == m.to[1]));
        let bottom = o.moves.iter().map(|m| m.to[2]).fold(f64::MAX, f64::min);
        assert!((bottom + 6.0).abs() < 1e-9);
        assert!(o.gcode().contains("(Operation 1: drill"));
    }

    #[test]
    fn drill_points_are_drilled_where_they_are_and_other_operations_skip_them() {
        let mut d = drill_project(3.0, None);
        d.loops.clear();
        d.loops.push(crate::shapes::new_point([20.0, 20.0], 1));
        d.loops.push(crate::shapes::new_point([40.0, 25.0], 1));
        let o = generate(&d, Units::Metric).unwrap();
        let mut plunges: Vec<[f64; 2]> = o.moves.iter().filter(|m| m.cut && m.to[2] < m.from[2]).map(|m| [m.to[0], m.to[1]]).collect();
        plunges.dedup();
        assert_eq!(plunges.len(), 2);
        assert!((plunges[0][0] - 20.0).abs() < 1e-6 && (plunges[1][0] - 40.0).abs() < 1e-6);
        assert!(!o.notes.iter().any(|n| n.contains("not circles")), "{:?}", o.notes);
        // the same points under a pocket are ignored, with a note
        d.ops[0].p.kind = "pocket".into();
        let r = generate(&d, Units::Metric);
        if let Ok(o) = r { assert!(o.notes.iter().any(|n| n.contains("drill point")), "{:?}", o.notes); }
    }

    #[test]
    fn drill_in_one_go_when_the_peck_is_deep_enough() {
        let d = drill_project(3.0, Some(5.0));
        let o = generate(&d, Units::Metric).unwrap();
        assert_eq!(o.moves.iter().filter(|m| m.cut).count(), 3);
    }

    #[test]
    fn drill_warns_about_holes_wider_than_the_tool() {
        let mut d = drill_project(3.0, None);
        d.loops.push(crate::shapes::new_circle([50.0, 50.0], 10.0, 1));
        let o = generate(&d, Units::Metric).unwrap();
        assert!(o.notes.iter().any(|n| n.contains("wider than the tool")));
    }

    #[test]
    fn line_numbers_are_optional() {
        let mut d = drill_project(3.0, None);
        let plain = generate(&d, Units::Metric).unwrap();
        assert!(!plain.lines[0].starts_with('N'));
        d.job.numbered = true;
        let n = generate(&d, Units::Metric).unwrap();
        assert_eq!(n.lines.len(), plain.lines.len());
        assert_eq!(n.lines[0], format!("N10 {}", plain.lines[0]));
        assert!(n.lines[n.lines.len() - 1].starts_with(&format!("N{} M2", n.lines.len() * 10)));
        // same moves and time either way
        assert_eq!(n.moves.len(), plain.moves.len());
        // the setting survives a save and load
        let j = serde_json::to_string(&d).unwrap();
        assert!(serde_json::from_str::<ProjectData>(&j).unwrap().job.numbered);
    }

    #[test]
    fn the_machines_own_start_and_end_code_is_added() {
        let mut d = drill_project(3.0, None);
        let plain = generate(&d, Units::Metric).unwrap();
        let mut m = d.machine.clone().unwrap_or_default();
        m.start_code = Some("M3 S8000\n\n  G4 P2  \n".into());
        m.end_code = Some("G53 G0 X0 Y200".into());
        d.machine = Some(m);
        let o = generate(&d, Units::Metric).unwrap();
        assert_eq!(o.lines.len(), plain.lines.len() + 3);
        // after the setup lines, before the first tool; the end block just before the final M2
        let i = o.lines.iter().position(|l| l == "M3 S8000").unwrap();
        assert_eq!(o.lines[i + 1], "G4 P2");
        assert_eq!(&o.lines[..i], &plain.lines[..i]);
        let n = o.lines.len();
        assert_eq!(&o.lines[n - 3..], &["G0 X0 Y0".to_string(), "G53 G0 X0 Y200".to_string(), "M2".to_string()][..]);
        // the moves and the time do not change, and the notes say so
        assert_eq!(o.moves.len(), plain.moves.len());
        assert!(o.notes.iter().any(|x| x.contains("2 start lines") && x.contains("1 end line")));
        // line numbers cover them too
        d.job.numbered = true;
        let nn = generate(&d, Units::Metric).unwrap();
        assert!(nn.lines[i].ends_with("M3 S8000") && nn.lines[i].starts_with('N'));
        // an empty box adds nothing
        d.job.numbered = false;
        d.machine.as_mut().unwrap().start_code = Some("  \n".into());
        d.machine.as_mut().unwrap().end_code = None;
        assert_eq!(generate(&d, Units::Metric).unwrap().lines, plain.lines);
        // saved with the machine
        let j = serde_json::to_string(d.machine.as_ref().unwrap()).unwrap();
        assert!(!j.contains("endCode") && j.contains("startCode"));
    }

    #[test]
    fn mach_dialect_has_its_own_header_tool_changes_and_end() {
        let mut d = drill_project(3.0, None);
        // a second operation with a different tool
        let t2 = d.tools[1].id.clone();
        let mut p = crate::shapes::default_op_params(&t2);
        p.kind = "drill".into();
        p.depth = 3.0;
        d.ops.push(Operation { id: 2, p });
        d.loops.push(crate::shapes::new_circle([80.0, 40.0], 1.0, 2));
        let grbl = generate(&d, Units::Metric).unwrap();
        assert!(grbl.gcode().contains("M0 ; Change tool") && grbl.lines.last().unwrap() == "M2" && !grbl.gcode().contains("M6"));

        d.job.post = "mach".into();
        let o = generate(&d, Units::Metric).unwrap();
        let g = o.gcode();
        assert!(o.lines[0].contains("Mach3"));
        assert!(g.contains("G21 G90 G17 G94") && g.contains("G40 G49 G80") && g.contains("\nG54"));
        let m6: Vec<&String> = o.lines.iter().filter(|l| l.contains("M6")).collect();
        assert_eq!(m6.len(), 2, "{m6:?}");
        assert!(m6[0].starts_with("T1 M6") && m6[1].starts_with("T2 M6"));
        assert!(m6.iter().all(|l| l.is_ascii()), "{m6:?}");
        assert!(!g.contains("M0"));
        // the spindle starts after the first tool is in
        let (i6, i3) = (o.lines.iter().position(|l| l.starts_with("T1")).unwrap(), o.lines.iter().position(|l| l.starts_with("M3")).unwrap());
        assert!(i6 < i3);
        assert_eq!(o.lines.last().unwrap(), "M30");
        // the same moves as the GRBL output
        assert_eq!(o.moves.len(), grbl.moves.len());
        let j = serde_json::to_string(&d).unwrap();
        assert!(serde_json::from_str::<ProjectData>(&j).unwrap().job.mach());
    }

    #[test]
    fn marlin_output_has_no_spindle_words_and_asks_the_operator() {
        let mut d = drill_project(3.0, None);
        let t2 = d.tools[1].id.clone();
        let mut p = crate::shapes::default_op_params(&t2);
        p.kind = "drill".into();
        p.depth = 3.0;
        d.ops.push(Operation { id: 2, p });
        d.loops.push(crate::shapes::new_circle([80.0, 40.0], 1.0, 2));
        let grbl = generate(&d, Units::Metric).unwrap();
        d.job.post = "marlin".into();
        let o = generate(&d, Units::Metric).unwrap();
        assert!(o.lines[0].contains("Marlin"), "{}", o.lines[0]);
        for bad in ["M3", "M5", "M2", "M30", "M6", "G54", "G17", "G94", "G4 "] { assert!(!o.lines.iter().any(|l| l.contains(bad)), "{bad} in {:?}", o.lines.iter().filter(|l| l.contains(bad)).collect::<Vec<_>>()); }
        assert!(o.lines.iter().all(|l| l.starts_with("; ") || !(l.contains('(') || l.contains(')'))), "a bracket comment is left");
        let stops: Vec<&String> = o.lines.iter().filter(|l| l.starts_with("M0 ")).collect();
        assert!(stops.iter().any(|l| l.contains("Start the spindle at")), "{stops:?}");
        assert!(stops.iter().any(|l| l.contains("Stop the spindle and change tool")), "{stops:?}");
        assert!(stops.last().unwrap().contains("Stop the spindle"), "{stops:?}");
        // a message is plain text with no letter touching a number
        assert!(stops.iter().all(|l| !l.contains(';') && !l.contains("Z0") && l.is_ascii()), "{stops:?}");
        // the same moves as GRBL, and the checker and the preview read it without complaint
        assert_eq!(o.moves.len(), grbl.moves.len());
        assert!(!o.notes.iter().any(|n| n.contains("spindle")), "{:?}", o.notes);
        let r = crate::replay::replay(&o.lines, &d);
        assert!(r.info.iter().any(|i| matches!(&i.kind, crate::replay::Kind::Stop(m) if m.starts_with("Start the spindle"))));
        assert!(r.info.iter().any(|i| matches!(&i.kind, crate::replay::Kind::Tool(_))));
        assert_eq!(d.job.wcs_count(), 1);
        // numbered lines keep working
        d.job.numbered = true;
        let n = generate(&d, Units::Metric).unwrap();
        assert!(n.lines.iter().all(|l| l.starts_with('N')));
        assert!(serde_json::from_str::<ProjectData>(&serde_json::to_string(&d).unwrap()).unwrap().job.marlin());
    }

    #[test]
    fn cone_radius_grows_with_depth() {
        let t = Tool { id: "t".into(), name: "v".into(), sys: "mm".into(), shape: "vbit".into(), angle: 90.0, flutes: 2, dia: 6.0, rpm: 1.0, feed: 1.0, plunge: 1.0, so: 40.0, pd: 1.0, notes: String::new(), tip: 0.0, arc: 0.0, concave: false, flute: 0.0, shank: 0.0, stick: 0.0, color: None };
        let g = ToolGeo::new(&t);
        assert!((g.r_at(1.5) - 1.5).abs() < 1e-9);
        assert!((g.r_at(10.0) - 3.0).abs() < 1e-9);
        assert!((g.z_full - 3.0).abs() < 1e-9);
    }
}
