//! Revit element objects decoded generically from the schema, with their owned pointers
//! (deferred contents) resolved into a tree. Base for reading the stored geometry (`GRep`,
//! `GPolyMesh`, `GBRep` faces and loops, curves, transforms).
//!
//! Clean-room, from byte observations only (see docs/rvt-rea-notes.md).

use crate::rvt_browser::{prim_size, Schema, Ty};

/// A decoded value.
#[derive(Debug, Clone)]
pub enum G {
    I(i64),
    F(f64),
    S(String),
    /// Doubles (fixed or variable arrays of `07`, compounds of doubles such as XYZ).
    Fs(Vec<f64>),
    /// Integers (arrays of `04`/`05`/`06`).
    Is(Vec<i64>),
    Ids(Vec<i64>),
    O(Obj),
    L(Vec<Obj>),
    /// Owned pointer: index into [`Tree::objs`] (resolved after the body), or `None` (null).
    P(Option<usize>),
    Ps(Vec<Option<usize>>),
    /// Raw pointer / back-reference.
    R(u32),
    Raw(Vec<u8>),
}

#[derive(Debug, Clone, Default)]
pub struct Obj {
    pub tag: u16,
    pub fields: Vec<(&'static str, G)>,
}

impl Obj {
    pub fn get(&self, k: &str) -> Option<&G> {
        self.fields.iter().find(|(n, _)| *n == k).map(|(_, v)| v)
    }
    pub fn int(&self, k: &str) -> Option<i64> {
        match self.get(k)? {
            G::I(v) => Some(*v),
            _ => None,
        }
    }
    pub fn float(&self, k: &str) -> Option<f64> {
        match self.get(k)? {
            G::F(v) => Some(*v),
            _ => None,
        }
    }
    pub fn fs(&self, k: &str) -> Option<&[f64]> {
        match self.get(k)? {
            G::Fs(v) => Some(v),
            _ => None,
        }
    }
    pub fn ptr(&self, k: &str) -> Option<usize> {
        match self.get(k)? {
            G::P(v) => *v,
            _ => None,
        }
    }
    pub fn ptrs(&self, k: &str) -> Vec<usize> {
        match self.get(k) {
            Some(G::Ps(v)) => v.iter().flatten().copied().collect(),
            Some(G::P(Some(v))) => vec![*v],
            _ => vec![],
        }
    }
    pub fn obj(&self, k: &str) -> Option<&Obj> {
        match self.get(k)? {
            G::O(o) => Some(o),
            _ => None,
        }
    }
    pub fn list(&self, k: &str) -> &[Obj] {
        match self.get(k) {
            Some(G::L(l)) => l,
            _ => &[],
        }
    }
}

/// An element and the objects its owned pointers lead to (in file order).
#[derive(Debug, Default)]
pub struct Tree {
    pub id: i64,
    pub root: Obj,
    pub objs: Vec<Obj>,
    /// Pending pointers that did not decode (tag), if any: the tree is then partial.
    pub failed: Option<u16>,
    pub start: usize,
    pub end: usize,
    /// Explicit local ids of the deferred objects (raw pointers `R(id)` refer to them).
    pub local: std::collections::HashMap<u32, usize>,
}

pub struct Dec<'a> {
    pub s: &'a Schema,
    pub d: &'a [u8],
    pub w: usize,
    pending: Vec<(u16, usize)>,
    /// Local object ids already queued (explicit-id pointers).
    seen: std::collections::HashMap<u32, usize>,
    pub max_objs: usize,
    pub debug: bool,
    /// End of the element being decoded (its header size), when known: bounds a blob skip.
    limit: usize,
    /// Local ids queued during a trial decode (undone after it).
    journal: Option<Vec<u32>>,
    /// Look past extensible storage blobs (costly search): views only, where what follows
    /// (schedule tables) is read; elsewhere the tree stops at the blob.
    skip_blobs: bool,
}

/// Pending entry standing for the body of an extensible storage blob (`ESEntity.m_blob`): its
/// layout comes from the add-in's own schema, not from `Formats/Latest`.
const BLOB: u16 = u16::MAX;
/// Farthest a blob body is skipped over looking for the next object.
const MAX_BLOB: usize = 4 << 20;

fn u16_at(d: &[u8], p: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(p..p + 2)?.try_into().ok()?))
}
fn u32_at(d: &[u8], p: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(p..p + 4)?.try_into().ok()?))
}

impl<'a> Dec<'a> {
    pub fn new(s: &'a Schema, d: &'a [u8], w: usize) -> Self {
        Dec { s, d, w, pending: Vec::new(), seen: Default::default(), max_objs: 200_000, debug: std::env::var_os("RVT_GEOM_DEBUG").is_some(), limit: usize::MAX, journal: None, skip_blobs: false }
    }

    fn id(&self, p: usize) -> Option<i64> {
        let b = self.d.get(p..p + self.w)?;
        Some(if self.w == 8 { i64::from_le_bytes(b.try_into().ok()?) } else { i32::from_le_bytes(b.try_into().ok()?) as i64 })
    }

    fn prim(&self, b0: u8, p: usize) -> Option<G> {
        let d = self.d;
        Some(match b0 {
            7 => G::F(f64::from_le_bytes(d.get(p..p + 8)?.try_into().ok()?)),
            6 => G::F(f32::from_le_bytes(d.get(p..p + 4)?.try_into().ok()?) as f64),
            0x0b => G::I(i64::from_le_bytes(d.get(p..p + 8)?.try_into().ok()?)),
            4 => G::I(i32::from_le_bytes(d.get(p..p + 4)?.try_into().ok()?) as i64),
            5 => G::I(u32_at(d, p)? as i64),
            3 => G::I(u16_at(d, p)? as i64),
            1 | 2 => G::I(*d.get(p)? as i64),
            9 => G::Raw(d.get(p..p + 16)?.to_vec()),
            _ => return None,
        })
    }

    /// A run of `n` primitives of type `b0` as doubles or integers.
    fn run(&self, b0: u8, p: usize, n: usize) -> Option<(G, usize)> {
        let sz = prim_size(b0)?;
        let e = p.checked_add(n.checked_mul(sz)?)?;
        let b = self.d.get(p..e)?;
        let g = match b0 {
            7 => G::Fs(b.chunks_exact(8).map(|c| f64::from_le_bytes(c.try_into().unwrap())).collect()),
            4 => G::Is(b.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap()) as i64).collect()),
            5 => G::Is(b.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap()) as i64).collect()),
            6 => G::Fs(b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap()) as f64).collect()),
            0x0b => G::Is(b.chunks_exact(8).map(|c| i64::from_le_bytes(c.try_into().unwrap())).collect()),
            3 => G::Is(b.chunks_exact(2).map(|c| u16::from_le_bytes(c.try_into().unwrap()) as i64).collect()),
            _ => G::Is(b.iter().map(|&c| c as i64).collect()),
        };
        Some((g, e))
    }

    pub fn fields(&mut self, tag: u16, mut p: usize, out: &mut Obj, depth: u32) -> Option<usize> {
        if depth > 32 {
            return None;
        }
        out.tag = tag;
        let s = self.s;
        let chain = s.chain(tag)?;
        out.fields.reserve_exact(chain.len());
        for (name, ty) in chain {
            // extensible storage entity: `ffffffff` and its schema GUID; the body is queued like
            // any deferred object but has no class to read it by (skipped, see `tree`)
            if ty.b0 == 0x0e && ty.b1 == 1 && *name == "m_blob" && u32_at(self.d, p) == Some(0xffff_ffff) && self.s.chain(u16_at(self.d, p + 4)?).is_none() {
                out.fields.push((name, G::Raw(self.d.get(p + 4..p + 20)?.to_vec())));
                self.pending.push((BLOB, p));
                p += 20;
                continue;
            }
            match self.val(*ty, p, depth) {
                Some((g, q)) => {
                    p = q;
                    if let Some(g) = g {
                        out.fields.push((name, g));
                    }
                }
                None => {
                    if self.debug {
                        eprintln!("  fail {}.{name} {:02x} {:02x} at {p:#x}", s.name(tag), ty.b0, ty.b1);
                    }
                    return None;
                }
            }
        }
        Some(p)
    }

    fn ptr(&mut self, p: usize) -> Option<(G, usize)> {
        let v = u32_at(self.d, p)?;
        if v == 0 {
            return Some((G::P(None), p + 4));
        }
        let t = u16_at(self.d, p + 4)?;
        if self.s.chain(t).is_none() {
            return None;
        }
        if v == 0xffff_ffff {
            let idx = self.pending.len();
            self.pending.push((t, p));
            Some((G::P(Some(idx)), p + 6))
        } else if v < 0x100_0000 {
            // Explicit local id: the first mention queues the body (FIFO), later ones are refs.
            if let Some(&idx) = self.seen.get(&v) {
                return Some((G::P(Some(idx)), p + 6));
            }
            if v <= 2 {
                return Some((G::R(v), p + 6));
            }
            let idx = self.pending.len();
            self.seen.insert(v, idx);
            if let Some(j) = &mut self.journal {
                j.push(v);
            }
            self.pending.push((t, p));
            Some((G::P(Some(idx)), p + 6))
        } else {
            None
        }
    }

    fn val(&mut self, ty: Ty, p: usize, depth: u32) -> Option<(Option<G>, usize)> {
        let d = self.d;
        if ty.b0 == 0x0e {
            return match ty.b1 {
                1 | 2 => self.ptr(p).map(|(g, q)| (Some(g), q)),
                3 => Some((Some(G::R(u32_at(d, p)?)), p + 4)),
                // fixed / variable arrays of raw pointers
                0x13 => {
                    let n = ty.n as usize;
                    let v: Option<Vec<i64>> = (0..n).map(|i| u32_at(d, p + 4 * i).map(|x| x as i64)).collect();
                    Some((Some(G::Is(v?)), p + 4 * n))
                }
                0x53 => {
                    let n = u32_at(d, p)? as usize;
                    if n > 2_000_000 {
                        return None;
                    }
                    let v: Option<Vec<i64>> = (0..n).map(|i| u32_at(d, p + 4 + 4 * i).map(|x| x as i64)).collect();
                    Some((Some(G::Is(v?)), p + 4 + 4 * n))
                }
                0x11 | 0x12 => {
                    let mut p = p;
                    let mut v = Vec::new();
                    for _ in 0..ty.n.min(4096) {
                        let (g, q) = self.ptr(p)?;
                        p = q;
                        v.push(match g {
                            G::P(x) => x,
                            _ => None,
                        });
                    }
                    Some((Some(G::Ps(v)), p))
                }
                0x10 => {
                    let mut p = p;
                    let mut l = Vec::new();
                    for _ in 0..ty.n.min(4096) {
                        if ty.tag == self.s.id_tag {
                            p += self.w;
                        } else {
                            let mut o = Obj::default();
                            p = self.fields(ty.tag, p, &mut o, depth + 1)?;
                            l.push(o);
                        }
                    }
                    Some((Some(G::L(l)), p))
                }
                0x51 | 0x52 => {
                    let n = u32_at(d, p)? as usize;
                    if n > 2_000_000 {
                        return None;
                    }
                    let mut p = p + 4;
                    let mut v = Vec::with_capacity(n.min(4096));
                    for _ in 0..n {
                        let (g, q) = self.ptr(p)?;
                        p = q;
                        v.push(match g {
                            G::P(x) => x,
                            _ => None,
                        });
                    }
                    Some((Some(G::Ps(v)), p))
                }
                0x50 => {
                    let n = u32_at(d, p)? as usize;
                    let p = p + 4;
                    if ty.tag == self.s.id_tag {
                        if n > 10_000_000 / self.w {
                            return None;
                        }
                        let v: Option<Vec<i64>> = (0..n).map(|i| self.id(p + i * self.w)).collect();
                        return Some((Some(G::Ids(v?)), p + n * self.w));
                    }
                    if n > 2_000_000 {
                        return None;
                    }
                    let mut p = p;
                    let mut l = Vec::with_capacity(n.min(4096));
                    for _ in 0..n {
                        let mut e = Obj::default();
                        p = self.fields(ty.tag, p, &mut e, depth + 1)?;
                        l.push(e);
                    }
                    Some((Some(G::L(l)), p))
                }
                0 => {
                    if ty.tag == self.s.id_tag {
                        return Some((Some(G::I(self.id(p)?)), p + self.w));
                    }
                    let mut o = Obj::default();
                    let p = self.fields(ty.tag, p, &mut o, depth + 1)?;
                    Some((Some(G::O(o)), p))
                }
                _ => None,
            };
        }
        if ty.b0 == 8 && ty.b1 == 0x60 {
            let n = u32_at(d, p)? as usize;
            if n > 1 << 20 {
                return None;
            }
            let b = d.get(p + 4..p + 4 + 2 * n)?;
            let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            return Some((Some(G::S(String::from_utf16_lossy(&u))), p + 4 + 2 * n));
        }
        // compounds (0d): `en` elements of `e0` each
        let (eb0, per) = if ty.b0 == 0x0d { (ty.e0, ty.en.max(1) as usize) } else { (ty.b0, 1) };
        if ty.b0 == 0x0d && eb0 == 0x0e && ty.tag == self.s.id_tag {
            // compounds of ids (id triples…): the ids in a row
            let (n, p) = match ty.b1 {
                0 => (per, p),
                0x10 => (per * ty.n as usize, p),
                0x50 => (per * u32_at(d, p)? as usize, p + 4),
                _ => return None,
            };
            if n > 10_000_000 / self.w {
                return None;
            }
            let v: Option<Vec<i64>> = (0..n).map(|i| self.id(p + i * self.w)).collect();
            return Some((Some(G::Ids(v?)), p + n * self.w));
        }
        prim_size(eb0)?;
        match ty.b1 {
            0 => {
                if per == 1 {
                    let g = self.prim(eb0, p)?;
                    Some((Some(g), p + prim_size(eb0)?))
                } else {
                    let (g, q) = self.run(eb0, p, per)?;
                    Some((Some(g), q))
                }
            }
            0x10 => {
                let (g, q) = self.run(eb0, p, per * ty.n as usize)?;
                Some((Some(g), q))
            }
            0x50 => {
                let n = u32_at(d, p)? as usize;
                if n > 50_000_000 {
                    return None;
                }
                let (g, q) = self.run(eb0, p + 4, per * n)?;
                Some((Some(g), q))
            }
            _ => None,
        }
    }

    /// The pending objects from `i` on (up to four, or a blob) decode one after the other from
    /// `p`. Leaves the queue as it was.
    fn decodes_from(&mut self, i: usize, mut p: usize) -> bool {
        let n = self.pending.len();
        self.journal = Some(Vec::new());
        let mut ok = true;
        for k in i..(i + 4).min(n) {
            let tg = self.pending[k].0;
            if tg == BLOB {
                break;
            }
            match self.fields(tg, p, &mut Obj::default(), 0) {
                Some(q) => p = q,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        self.pending.truncate(n);
        for v in self.journal.take().unwrap_or_default() {
            self.seen.remove(&v);
        }
        ok
    }

    /// Decodes an object of class `tag` at `p` with all its deferred contents (FIFO).
    pub fn tree(&mut self, tag: u16, p: usize) -> Option<Tree> {
        self.pending.clear();
        self.seen.clear();
        let mut t = Tree { start: p, ..Default::default() };
        let mut p = self.fields(tag, p, &mut t.root, 0)?;
        let mut i = 0;
        while i < self.pending.len() {
            if i >= self.max_objs {
                t.failed = Some(0);
                break;
            }
            let (tg, _) = self.pending[i];
            if tg == BLOB && !self.skip_blobs {
                t.failed = Some(tg);
                break;
            }
            if tg == BLOB {
                // a blob body: the next object starts where it and the ones after it decode
                t.objs.push(Obj::default());
                if i + 1 == self.pending.len() {
                    // last: it ends with the element
                    if self.limit < self.d.len() {
                        p = p.max(self.limit);
                    }
                    break;
                }
                match (p..(p + MAX_BLOB).min(self.limit).min(self.d.len())).find(|&q| self.decodes_from(i + 1, q)) {
                    Some(q) => p = q,
                    None => {
                        t.failed = Some(0);
                        break;
                    }
                }
                i += 1;
                continue;
            }
            let mut o = Obj::default();
            match self.fields(tg, p, &mut o, 0) {
                Some(q) => {
                    p = q;
                    t.objs.push(o);
                }
                None => {
                    if self.debug {
                        eprintln!(" deferred #{i} {} failed at {p:#x}; pending: {:?}", self.s.name(tg), self.pending[i..].iter().take(40).map(|x| self.s.name(x.0)).collect::<Vec<_>>());
                    }
                    t.failed = Some(tg);
                    break;
                }
            }
            i += 1;
        }
        t.end = p;
        t.local = std::mem::take(&mut self.seen);
        t.id = t.root.int("m_id").unwrap_or(i64::MIN);
        Some(t)
    }
}

/// Element headers `[id][u32][u32 size][u16 tag]` of classes in `want`, with the body decoded
/// (`m_id` = header id). Returns (header offset, tag, size, tree).
pub fn elements(s: &Schema, d: &[u8], w: usize, want: &dyn Fn(u16) -> bool, mut f: impl FnMut(usize, u16, u32, Tree)) {
    elements_dbg(s, d, w, want, &mut f, &mut |_, _| {})
}

pub fn elements_dbg(s: &Schema, d: &[u8], w: usize, want: &dyn Fn(u16) -> bool, f: &mut dyn FnMut(usize, u16, u32, Tree), fail: &mut dyn FnMut(usize, u16)) {
    if d.len() < 16 + w {
        return;
    }
    let (mut dec, mut at) = (Dec::new(s, d, w), 8 + w);
    while let Some(e) = dec.next(&mut at, d.len() - 6, want, fail) {
        f(e.at - 8 - w, e.t, e.size, e.tree);
    }
}

/// An element found: where its tag is, where the search goes on after it.
struct Found {
    at: usize,
    after: usize,
    t: u16,
    size: u32,
    tree: Tree,
}

impl Dec<'_> {
    /// The next element whose tag is from `at` on, before `until`. `at` moves on after it.
    fn next(&mut self, at: &mut usize, until: usize, want: &dyn Fn(u16) -> bool, fail: &mut dyn FnMut(usize, u16)) -> Option<Found> {
        let (d, w) = (self.d, self.w);
        while *at < until {
            let i = *at;
            *at += 1;
            let t = u16::from_le_bytes([d[i], d[i + 1]]);
            if !want(t) {
                continue;
            }
            let v = u32::from_le_bytes([d[i + 2], d[i + 3], d[i + 4], d[i + 5]]);
            if v != 0 && v != 0xffff_ffff {
                continue;
            }
            let Some(eid) = self.id(i - 8 - w) else { continue };
            let size = u32::from_le_bytes([d[i - 4], d[i - 3], d[i - 2], d[i - 1]]);
            if !(17..0x1000_0000).contains(&size) || eid <= 0 {
                continue;
            }
            self.limit = i + size as usize;
            self.skip_blobs = self.s.isa(t, "DBView");
            match self.tree(t, i + 2) {
                Some(tree) if tree.id == eid => {
                    // never past the element (its header size)
                    *at = tree.end.min(i + size as usize).max(i + 1);
                    return Some(Found { at: i, after: *at, t, size, tree });
                }
                None => fail(i - 8 - w, t),
                _ => {}
            }
        }
        None
    }
}

/// `elements`, decoded by several threads: the same elements in the same order, given to `f` by
/// this thread.
pub fn elements_par(s: &Schema, d: &[u8], w: usize, want: &(dyn Fn(u16) -> bool + Sync), f: impl FnMut(usize, u16, u32, Tree)) {
    elements_by(s, d, w, want, 1 << 20, f)
}

/// `elements_par` by stretches of `stretch` bytes.
fn elements_by(s: &Schema, d: &[u8], w: usize, want: &(dyn Fn(u16) -> bool + Sync), stretch: usize, mut f: impl FnMut(usize, u16, u32, Tree)) {
    if d.len() < 16 + w {
        return;
    }
    let (start, end) = (8 + w, d.len() - 6);
    let n = (end - start).div_ceil(stretch);
    let threads = std::thread::available_parallelism().map_or(1, |t| t.get()).min(16).min(n);
    std::thread::scope(|sc| {
        // each thread takes its turn; a few stretches ahead at most, their trees are large
        let turns: Vec<_> = (0..threads)
            .map(|k| {
                let (tx, rx) = std::sync::mpsc::sync_channel::<(Vec<Found>, usize)>(1);
                sc.spawn(move || {
                    let mut dec = Dec::new(s, d, w);
                    for i in (k..n).step_by(threads) {
                        let mut at = start + i * stretch;
                        let until = (at + stretch).min(end);
                        let found = std::iter::from_fn(|| dec.next(&mut at, until, want, &mut |_, _| {})).collect();
                        if tx.send((found, at)).is_err() {
                            return;
                        }
                    }
                });
                rx
            })
            .collect();
        let mut dec = Dec::new(s, d, w);
        // where the search in one go would be
        let mut at = start;
        for i in 0..n {
            // (a thread stopped by a panic: the scope passes it on)
            let Ok((found, stop)) = turns[i % threads].recv() else { return };
            for e in found {
                // a stretch may start inside an element of the one before and find in it what is
                // no element: searched again from the right place, until both searches meet
                while e.at < at && at < e.after {
                    match dec.next(&mut at, e.after, want, &mut |_, _| {}) {
                        Some(x) => f(x.at - 8 - w, x.t, x.size, x.tree),
                        None => break,
                    }
                }
                if e.at >= at {
                    at = e.after;
                    f(e.at - 8 - w, e.t, e.size, e.tree);
                }
            }
            at = at.max(stop);
        }
    });
}

#[cfg(test)]
#[test]
fn elements_on_threads_are_the_same() {
    // two classes, the second with its id (64 bits) and an array of u32
    let field = |n: &str, b0: u8, b1: u8| [&(n.len() as u32).to_le_bytes()[..], n.as_bytes(), &[b0, b1, 0, 0]].concat();
    let class = |n: &str, f: &[Vec<u8>]| [&(n.len() as u16).to_le_bytes()[..], n.as_bytes(), &[0; 6], &(f.len() as u32).to_le_bytes(), &f.concat(), &[0; 4]].concat();
    let s = Schema::parse(&[class("Other", &[]), class("Elt", &[field("m_id", 0x0b, 0), field("m_v", 5, 0x50)])].concat());
    let t = s.tag_of("Elt").unwrap();
    let element = |id: i64, v: &[u8]| {
        let body = [&id.to_le_bytes()[..], &(v.len() as u32 / 4).to_le_bytes(), v].concat();
        // (padded: a body starts with 0 or ffffffff after its tag, here the id's low half)
        [&id.to_le_bytes()[..], &[0; 4], &(body.len() as u32 + 8).to_le_bytes(), &t.to_le_bytes(), &body].concat()
    };
    // elements holding what looks like others, some reaching past their end
    let mut d = Vec::new();
    for k in 1..60i64 {
        let mut inner = [element(k << 34, &[7; 12]), element(k << 35, &[0; 40])].concat();
        inner.truncate(inner.len() - (k as usize % 9) * 4);
        inner.resize(inner.len().next_multiple_of(4), 0);
        d.extend(element(k << 32, &inner));
        d.extend(vec![0; k as usize % 5]);
    }
    d.extend([0; 32]);
    let mut all = Vec::new();
    elements(&s, &d, 8, &|x| x == t, |at, _, size, tr| all.push((at, size, tr.id, tr.end)));
    assert!(all.len() >= 59);
    for stretch in [5, 16, 61, 150, 1000, 1 << 20] {
        let mut par = Vec::new();
        elements_by(&s, &d, 8, &|x| x == t, stretch, |at, _, size, tr| par.push((at, size, tr.id, tr.end)));
        assert_eq!(par, all, "stretch {stretch}");
    }
}
