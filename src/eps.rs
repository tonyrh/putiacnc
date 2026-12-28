//! EPS import: a small PostScript interpreter that runs the path, transform and painting operators (and the
//! procedures a file defines to abbreviate them), then hands the painted paths to the SVG import.
//! Text and raster images are not converted.
use crate::i18n::{tr, tr_f};
use crate::svg::Imported;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

#[derive(Clone)]
enum V { Num(f64), Lit(Rc<str>), Name(Rc<str>), Str, Proc(Rc<[V]>), Arr(Rc<[V]>), Mark, Dict(usize), Op(Rc<str>) }

/// Splits the program into objects; `{ }` become procedures.
fn scan(s: &[u8]) -> Vec<V> {
    let mut stack: Vec<Vec<V>> = vec![vec![]];
    let mut i = 0;
    let delim = |c: u8| c.is_ascii_whitespace() || b"()<>[]{}/%".contains(&c);
    while i < s.len() {
        let c = s[i];
        i += 1;
        let v = match c {
            b'%' => { while i < s.len() && s[i] != b'\n' && s[i] != b'\r' { i += 1; } continue; }
            b'(' => { let mut d = 1; while i < s.len() && d > 0 { match s[i] { b'\\' => i += 1, b'(' => d += 1, b')' => d -= 1, _ => {} } i += 1; } V::Str }
            b'<' if s.get(i) == Some(&b'<') => { i += 1; V::Mark }
            b'>' if s.get(i) == Some(&b'>') => { i += 1; V::Name(">>".into()) }
            b'<' => { while i < s.len() && s[i] != b'>' { i += 1; } i += 1; V::Str }
            b'{' => { stack.push(vec![]); continue; }
            b'}' => { if stack.len() < 2 { continue; } V::Proc(stack.pop().unwrap().into()) }
            b'[' => V::Mark,
            b']' => V::Name("]".into()),
            c if c.is_ascii_whitespace() || c == b')' || c == b'>' => continue,
            _ => {
                let start = if c == b'/' { if s.get(i) == Some(&b'/') { i += 1; } i } else { i - 1 };
                while i < s.len() && !delim(s[i]) { i += 1; }
                let w = String::from_utf8_lossy(&s[start..i]);
                if c == b'/' { V::Lit(w.as_ref().into()) }
                else if let Some(n) = w.parse::<f64>().ok().filter(|n| n.is_finite()) { V::Num(n) }
                else { V::Name(w.as_ref().into()) }
            }
        };
        stack.last_mut().unwrap().push(v);
    }
    stack.swap_remove(0)
}

#[derive(Clone)]
struct Gs { m: [f64; 6], path: String, cur: [f64; 2], start: [f64; 2] }

struct Ps {
    st: Vec<V>, dicts: Vec<HashMap<Rc<str>, V>>, open: Vec<usize>, g: Gs, saved: Vec<Gs>,
    out: Vec<String>, seen: BTreeSet<String>, ops: usize, depth: usize, text: bool, image: bool,
}

impl Ps {
    fn num(&mut self) -> f64 { match self.st.pop() { Some(V::Num(n)) => n, _ => 0.0 } }
    fn pt(&mut self) -> [f64; 2] { let y = self.num(); [self.num(), y] }
    fn ap(&self, p: [f64; 2]) -> [f64; 2] { let m = self.g.m; [m[0] * p[0] + m[2] * p[1] + m[4], m[1] * p[0] + m[3] * p[1] + m[5]] }
    fn concat(&mut self, o: [f64; 6]) {
        let m = self.g.m;
        self.g.m = [m[0] * o[0] + m[2] * o[1], m[1] * o[0] + m[3] * o[1], m[0] * o[2] + m[2] * o[3], m[1] * o[2] + m[3] * o[3],
            m[0] * o[4] + m[2] * o[5] + m[4], m[1] * o[4] + m[3] * o[5] + m[5]];
    }
    fn seg(&mut self, cmd: char, pts: &[[f64; 2]]) {
        self.g.path.push(cmd);
        for &p in pts { let d = self.ap(p); self.g.path.push_str(&format!("{:.4} {:.4} ", d[0], d[1])); }
        if let Some(&l) = pts.last() { self.g.cur = l; if cmd == 'M' { self.g.start = l; } }
    }
    fn arc(&mut self, ccw: bool) {
        let (a1, a0, r) = (self.num(), self.num(), self.num());
        let c = self.pt();
        let mut sw = a1 - a0;
        if ccw { while sw < 0.0 { sw += 360.0; } } else { while sw > 0.0 { sw -= 360.0; } }
        let sw = sw.clamp(-360.0, 360.0).to_radians();
        let n = (sw.abs() / std::f64::consts::FRAC_PI_2).ceil().max(1.0);
        let d = sw / n;
        let k = 4.0 / 3.0 * (d / 4.0).tan();
        let at = |a: f64| [c[0] + r * a.cos(), c[1] + r * a.sin()];
        let mut a = a0.to_radians();
        self.seg(if self.g.path.is_empty() { 'M' } else { 'L' }, &[at(a)]);
        for _ in 0..n as usize {
            let (p, q) = (at(a), at(a + d));
            self.seg('C', &[[p[0] - k * r * a.sin(), p[1] + k * r * a.cos()], [q[0] + k * r * (a + d).sin(), q[1] - k * r * (a + d).cos()], q]);
            a += d;
        }
    }
    fn paint(&mut self) {
        let p = std::mem::take(&mut self.g.path);
        // a lone move draws nothing; filling then stroking the same outline must give one shape
        if p.contains(['L', 'C']) && self.seen.insert(p.clone()) { self.out.push(p); }
    }
    fn exec(&mut self, v: &V) -> bool {
        match v {
            V::Name(n) => match self.open.iter().rev().find_map(|&d| self.dicts[d].get(n)).cloned() {
                Some(V::Proc(p)) => self.run(&p),
                Some(V::Op(o)) => self.op(&o),
                Some(x) => { self.st.push(x); true }
                None => self.op(n),
            },
            x => { self.st.push(x.clone()); true }
        }
    }
    /// False when reading must stop (an image, or a runaway program).
    fn run(&mut self, p: &[V]) -> bool {
        if self.depth > 64 { return false; }
        self.depth += 1;
        let ok = p.iter().all(|v| { self.ops += 1; self.ops < 20_000_000 && self.st.len() < 100_000 && self.exec(v) });
        self.depth -= 1;
        ok
    }
    fn call(&mut self, v: Option<V>) -> bool { match v { Some(V::Proc(p)) => self.run(&p), _ => true } }
    fn op(&mut self, n: &str) -> bool {
        match n {
            "add" | "sub" | "mul" | "div" => { let [a, b] = self.pt(); self.st.push(V::Num(match n { "add" => a + b, "sub" => a - b, "mul" => a * b, _ => a / b })); }
            "neg" => { let a = self.num(); self.st.push(V::Num(-a)); }
            "abs" => { let a = self.num(); self.st.push(V::Num(a.abs())); }
            "dup" => { if let Some(v) = self.st.last().cloned() { self.st.push(v); } }
            "pop" => { self.st.pop(); }
            "exch" => { let l = self.st.len(); if l > 1 { self.st.swap(l - 1, l - 2); } }
            "copy" => { let k = self.num() as usize; let l = self.st.len(); if k <= l { let t = self.st[l - k..].to_vec(); self.st.extend(t); } }
            "index" => { let k = self.num() as usize; if let Some(v) = self.st.len().checked_sub(k + 1).map(|i| self.st[i].clone()) { self.st.push(v); } }
            "roll" => { let j = self.num() as i64; let k = self.num() as usize; let l = self.st.len(); if k > 0 && k <= l { self.st[l - k..].rotate_right(j.rem_euclid(k as i64) as usize); } }
            "def" => { let v = self.st.pop(); if let (Some(v), Some(V::Lit(k)), Some(&d)) = (v, self.st.pop(), self.open.last()) { self.dicts[d].insert(k, v); } }
            "load" => { if let Some(V::Lit(k)) = self.st.pop() { let v = self.open.iter().rev().find_map(|&d| self.dicts[d].get(&k)).cloned(); self.st.push(v.unwrap_or(V::Op(k))); } }
            "bind" | "readonly" | "executeonly" => {}
            "dict" => { self.st.pop(); self.dicts.push(HashMap::new()); self.st.push(V::Dict(self.dicts.len() - 1)); }
            ">>" => { while !matches!(self.st.pop(), Some(V::Mark) | None) {} self.dicts.push(HashMap::new()); self.st.push(V::Dict(self.dicts.len() - 1)); }
            "userdict" | "currentdict" => { let d = if n == "userdict" { 0 } else { *self.open.last().unwrap_or(&0) }; self.st.push(V::Dict(d)); }
            "begin" => { if let Some(V::Dict(d)) = self.st.pop() { self.open.push(d); } else { self.open.push(0); } }
            "end" => { if self.open.len() > 1 { self.open.pop(); } }
            "true" | "false" => self.st.push(V::Num((n == "true") as u8 as f64)),
            "eq" | "ne" | "lt" | "gt" => { let [a, b] = self.pt(); self.st.push(V::Num(match n { "eq" => a == b, "ne" => a != b, "lt" => a < b, _ => a > b } as u8 as f64)); }
            "where" => { let found = match self.st.pop() { Some(V::Lit(k)) => self.open.iter().rev().copied().find(|&d| self.dicts[d].contains_key(&k)), _ => None }; if let Some(d) = found { self.st.push(V::Dict(d)); } self.st.push(V::Num(found.is_some() as u8 as f64)); }
            "if" => { let p = self.st.pop(); if self.num() != 0.0 { return self.call(p); } }
            "ifelse" => { let (b, a) = (self.st.pop(), self.st.pop()); let p = if self.num() != 0.0 { a } else { b }; return self.call(p); }
            "exec" => { let p = self.st.pop(); return self.call(p); }
            "repeat" => { let p = self.st.pop(); for _ in 0..self.num().clamp(0.0, 100_000.0) as usize { if !self.call(p.clone()) { return false; } } }
            "]" => { let at = self.st.iter().rposition(|v| matches!(v, V::Mark)).unwrap_or(0); let a: Vec<V> = self.st.drain(at..).skip(1).collect(); self.st.push(V::Arr(a.into())); }
            "moveto" => { let p = self.pt(); self.seg('M', &[p]); }
            "lineto" => { let p = self.pt(); self.seg('L', &[p]); }
            "rmoveto" | "rlineto" => { let d = self.pt(); let c = self.g.cur; self.seg(if n == "rmoveto" { 'M' } else { 'L' }, &[[c[0] + d[0], c[1] + d[1]]]); }
            "curveto" | "rcurveto" => {
                let c3 = self.pt(); let c2 = self.pt(); let c1 = self.pt();
                let o = if n == "rcurveto" { self.g.cur } else { [0.0, 0.0] };
                self.seg('C', &[c1, c2, c3].map(|p| [p[0] + o[0], p[1] + o[1]]));
            }
            "closepath" => { if !self.g.path.is_empty() { self.g.path.push('Z'); self.g.cur = self.g.start; } }
            "arc" | "arcn" => self.arc(n == "arc"),
            "rectfill" | "rectstroke" | "rectclip" => {
                let [w, h] = self.pt(); let [x, y] = self.pt();
                if n != "rectclip" {
                    let keep = std::mem::take(&mut self.g.path);
                    self.seg('M', &[[x, y]]);
                    for p in [[x + w, y], [x + w, y + h], [x, y + h]] { self.seg('L', &[p]); }
                    self.g.path.push('Z');
                    self.paint();
                    self.g.path = keep;
                }
            }
            "stroke" | "fill" | "eofill" => self.paint(),
            "newpath" => self.g.path.clear(),
            "translate" => { let [x, y] = self.pt(); self.concat([1.0, 0.0, 0.0, 1.0, x, y]); }
            "scale" => { let [x, y] = self.pt(); self.concat([x, 0.0, 0.0, y, 0.0, 0.0]); }
            "rotate" => { let a = self.num().to_radians(); self.concat([a.cos(), a.sin(), -a.sin(), a.cos(), 0.0, 0.0]); }
            "concat" => { if let Some(V::Arr(a)) = self.st.pop() { let v: Vec<f64> = a.iter().filter_map(|v| if let V::Num(n) = v { Some(*n) } else { None }).collect(); if let Ok(m) = v.try_into() { self.concat(m); } } }
            "gsave" | "save" => { self.saved.push(self.g.clone()); if n == "save" { self.st.push(V::Mark); } }
            "grestore" | "restore" => {
                if n == "restore" { self.st.pop(); }
                if let Some(g) = self.saved.pop() { self.g = g; }
            }
            // graphics state and fonts: only their operands matter
            "setlinewidth" | "setlinecap" | "setlinejoin" | "setmiterlimit" | "setgray" | "setflat" | "setpagedevice" | "setoverprint" | "setfont" | "setglobal" => { self.st.pop(); }
            "setdash" => { self.st.pop(); self.st.pop(); }
            "setrgbcolor" | "sethsbcolor" => { for _ in 0..3 { self.st.pop(); } }
            "setcmykcolor" => { for _ in 0..4 { self.st.pop(); } }
            "show" | "ashow" | "widthshow" | "awidthshow" | "xshow" | "xyshow" | "glyphshow" | "charpath" => self.text = true,
            "image" | "imagemask" | "colorimage" => { self.image = true; return false; }
            _ => {}
        }
        true
    }
}

/// The drawing operators of an Illustrator page.
const AI_NAMES: &[u8] = b"/mo {moveto} def /li {lineto} def /cv {curveto} def /cp {closepath} def /f {fill} def /ef {eofill} def \
    /@ {stroke} def /np {newpath} def /clp {newpath} def /eoclp {newpath} def /ct {concat} def /pgsv {gsave} def /pgrs {grestore} def";

pub fn import(data: &[u8]) -> Result<Imported, String> {
    // a DOS EPS wraps the PostScript in a binary header that also holds a preview picture
    let le = |i: usize| data.get(i..i + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    let ps = if data.starts_with(&[0xC5, 0xD0, 0xD3, 0xC6]) { data.get(le(4)..le(4).saturating_add(le(8))).unwrap_or(&[]) } else { data };
    if !ps.starts_with(b"%!") { return Err(tr("This does not look like an EPS file.").into()); }
    let head = String::from_utf8_lossy(ps);
    let bbox = |key: &str| head.lines().filter_map(|l| l.strip_prefix(key)).find_map(|l| {
        let v: Vec<f64> = l.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        <[f64; 4]>::try_from(v).ok()
    });
    let Some(b) = bbox("%%HiResBoundingBox:").or_else(|| bbox("%%BoundingBox:")).filter(|b| b[2] > b[0] && b[3] > b[1]) else {
        return Err(tr_f("Could not read EPS: {e}", &[("e", &"BoundingBox")]));
    };
    let g = Gs { m: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], path: String::new(), cur: [0.0; 2], start: [0.0; 2] };
    let mut p = Ps { st: vec![], dicts: vec![HashMap::new()], open: vec![0], g, saved: vec![], out: vec![], seen: BTreeSet::new(), ops: 0, depth: 0, text: false, image: false };
    // Illustrator's prolog needs far more of PostScript than this: run only the page, with its short names defined here
    let find = |from: usize, key: &[u8]| ps[from..].windows(key.len()).position(|w| w == key).map(|i| from + i);
    let page = find(0, b"Adobe_AGM").and_then(|_| find(0, b"%%EndPageSetup"));
    match page {
        Some(at) => {
            p.run(&scan(AI_NAMES));
            p.run(&scan(&ps[at..find(at, b"%%PageTrailer").unwrap_or(ps.len())]));
        }
        None => { p.run(&scan(ps)); }
    }
    let (w, h) = (b[2] - b[0], b[3] - b[1]);
    let paths: String = p.out.iter().map(|d| format!("<path d=\"{d}\"/>")).collect();
    let svg = format!("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}pt\" height=\"{h}pt\" viewBox=\"0 0 {w} {h}\"><g transform=\"matrix(1 0 0 -1 {} {})\">{paths}</g></svg>", -b[0], b[3]);
    let mut imp = crate::svg::import(svg.as_bytes())?;
    imp.warnings.clear();
    if p.text { imp.warnings.push(tr("Text in the EPS file was skipped; convert it to outlines and export again.").into()); }
    if p.image { imp.warnings.push(tr("The EPS file has a raster image: reading stopped there.").into()); }
    if imp.loops.is_empty() { imp.warnings.push(tr("The EPS file contains no vector outlines that could be read.").into()); }
    Ok(imp)
}
