//! Boolean subtraction of closed triangle meshes (BSP trees, after the csg.js method): the
//! void solids of a Revit family cut its solids.

type V3 = [f64; 3];

const EPS: f64 = 1e-7;

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V3, b: V3) -> V3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn lerp(a: V3, b: V3, t: f64) -> V3 {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

#[derive(Clone, Copy)]
struct Plane {
    n: V3,
    w: f64,
}

impl Plane {
    fn of(a: V3, b: V3, c: V3) -> Option<Plane> {
        let n = cross(sub(b, a), sub(c, a));
        let l = dot(n, n).sqrt();
        (l > 1e-12).then(|| {
            let n = [n[0] / l, n[1] / l, n[2] / l];
            Plane { n, w: dot(n, a) }
        })
    }
    fn flip(&mut self) {
        self.n = [-self.n[0], -self.n[1], -self.n[2]];
        self.w = -self.w;
    }
}

#[derive(Clone)]
struct Poly {
    v: Vec<V3>,
    plane: Plane,
}

impl Poly {
    fn flip(&mut self) {
        self.v.reverse();
        self.plane.flip();
    }
}

const COPLANAR: u8 = 0;
const FRONT: u8 = 1;
const BACK: u8 = 2;

/// Puts `p`, or its parts on each side of `pl`, in `f` and `b`; one in the plane is given back,
/// with whether it faces the same way.
fn split(pl: &Plane, p: Poly, f: &mut Vec<Poly>, b: &mut Vec<Poly>) -> Option<(Poly, bool)> {
    let side = |v: &V3| {
        let t = dot(pl.n, *v) - pl.w;
        if t < -EPS { BACK } else if t > EPS { FRONT } else { COPLANAR }
    };
    match p.v.iter().fold(0, |k, v| k | side(v)) {
        COPLANAR => {
            let same = dot(pl.n, p.plane.n) > 0.0;
            return Some((p, same));
        }
        FRONT => f.push(p),
        BACK => b.push(p),
        _ => {
            let types: Vec<u8> = p.v.iter().map(side).collect();
            let n = p.v.len();
            let (mut fv, mut bv) = (Vec::with_capacity(n + 1), Vec::with_capacity(n + 1));
            for i in 0..n {
                let j = (i + 1) % n;
                let (ti, tj) = (types[i], types[j]);
                let (vi, vj) = (p.v[i], p.v[j]);
                if ti != BACK {
                    fv.push(vi);
                }
                if ti != FRONT {
                    bv.push(vi);
                }
                if (ti | tj) == (FRONT | BACK) {
                    let t = (pl.w - dot(pl.n, vi)) / dot(pl.n, sub(vj, vi));
                    let v = lerp(vi, vj, t);
                    fv.push(v);
                    bv.push(v);
                }
            }
            if fv.len() >= 3 {
                f.push(Poly { v: fv, plane: p.plane });
            }
            if bv.len() >= 3 {
                b.push(Poly { v: bv, plane: p.plane });
            }
        }
    }
    None
}

#[derive(Default)]
struct Node {
    plane: Option<Plane>,
    front: Option<Box<Node>>,
    back: Option<Box<Node>>,
    polys: Vec<Poly>,
}

impl Node {
    fn new(polys: Vec<Poly>) -> Node {
        let mut n = Node::default();
        n.build(polys);
        n
    }
    fn invert(&mut self) {
        for p in &mut self.polys {
            p.flip();
        }
        if let Some(pl) = &mut self.plane {
            pl.flip();
        }
        if let Some(f) = &mut self.front {
            f.invert();
        }
        if let Some(b) = &mut self.back {
            b.invert();
        }
        std::mem::swap(&mut self.front, &mut self.back);
    }
    /// The parts of `polys` out of the solid, added to `out`; whether some was in it.
    fn clip_polys(&self, polys: Vec<Poly>, out: &mut Vec<Poly>) -> bool {
        let Some(pl) = &self.plane else {
            out.extend(polys);
            return false;
        };
        let (mut f, mut b) = (Vec::new(), Vec::new());
        for p in polys {
            if let Some((p, same)) = split(pl, p, &mut f, &mut b) {
                if same { f.push(p) } else { b.push(p) }
            }
        }
        let cut = match &self.front {
            Some(n) => n.clip_polys(f, out),
            None => {
                out.extend(f);
                false
            }
        };
        match &self.back {
            Some(n) => n.clip_polys(b, out) || cut,
            None => !b.is_empty() || cut,
        }
    }
    /// The same, one the solid takes nothing of kept whole.
    fn clip_whole(&self, polys: Vec<Poly>) -> Vec<Poly> {
        let mut out = Vec::new();
        for p in polys {
            let n = out.len();
            if !self.clip_polys(vec![p.clone()], &mut out) {
                out.truncate(n);
                out.push(p);
            }
        }
        out
    }
    fn build(&mut self, polys: Vec<Poly>) {
        if polys.is_empty() {
            return;
        }
        let pl = *self.plane.get_or_insert(polys[0].plane);
        let (mut f, mut b) = (Vec::new(), Vec::new());
        for p in polys {
            self.polys.extend(split(&pl, p, &mut f, &mut b).map(|c| c.0));
        }
        if !f.is_empty() {
            self.front.get_or_insert_with(Default::default).build(f);
        }
        if !b.is_empty() {
            self.back.get_or_insert_with(Default::default).build(b);
        }
    }
}

fn polys_of(pos: &[[f32; 3]], tri: &[[u32; 3]]) -> Vec<Poly> {
    tri.iter()
        .filter_map(|t| {
            let v: Vec<V3> = t.iter().map(|&i| pos[i as usize].map(|x| x as f64)).collect();
            Plane::of(v[0], v[1], v[2]).map(|plane| Poly { v, plane })
        })
        .collect()
}

/// Most triangles of either operand: past it the cut is skipped (the BSP grows fast).
pub const MAX_TRIS: usize = 4000;

/// `a` minus `b` (closed meshes, same frame): the triangles of the result, or None when
/// either is too large or the result is empty.
pub fn subtract(a: (&[[f32; 3]], &[[u32; 3]]), b: (&[[f32; 3]], &[[u32; 3]])) -> Option<(Vec<[f32; 3]>, Vec<[u32; 3]>)> {
    if a.1.len() > MAX_TRIS || b.1.len() > MAX_TRIS || a.1.is_empty() || b.1.is_empty() {
        return None;
    }
    let flip = |mut l: Vec<Poly>| {
        l.iter_mut().for_each(Poly::flip);
        l
    };
    // the faces of `a` the box of `b` reaches, less what is in `b` (turned, so that a face on one
    // of `b`'s goes or stays as its solid does); the others as they are
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for p in b.1.iter().flatten().map(|&i| b.0[i as usize]) {
        (0..3).for_each(|k| (lo[k], hi[k]) = (lo[k].min(p[k] as f64), hi[k].max(p[k] as f64)));
    }
    let reached = |p: &Poly| (0..3).all(|k| p.v.iter().any(|v| v[k] >= lo[k] - EPS) && p.v.iter().any(|v| v[k] <= hi[k] + EPS));
    let (pa, pb) = (polys_of(a.0, a.1), polys_of(b.0, b.1));
    let (near, mut polys): (Vec<Poly>, Vec<Poly>) = pa.iter().cloned().partition(reached);
    polys.extend(flip(Node::new(pb.clone()).clip_whole(flip(near))));
    // the faces of `b` in `a`, turned
    let mut na = Node::new(pa);
    na.invert();
    polys.extend(na.clip_whole(flip(na.clip_whole(pb))));
    // back to triangles, vertices shared (two a rounding apart may fall in cells side by side)
    let mut pos: Vec<[f32; 3]> = Vec::new();
    let mut idx: std::collections::HashMap<[i64; 3], u32> = Default::default();
    let mut at = |v: V3| -> u32 {
        let k = v.map(|x| (x * 1e6).round() as i64);
        if let Some(i) = idx.get(&k) {
            return *i;
        }
        let near = (0..27).filter(|n| *n != 13).find_map(|n| idx.get(&[k[0] + n / 9 - 1, k[1] + n / 3 % 3 - 1, k[2] + n % 3 - 1])).copied();
        let i = near.unwrap_or_else(|| {
            pos.push(v.map(|x| x as f32));
            (pos.len() - 1) as u32
        });
        idx.insert(k, i);
        i
    };
    let mut tri = Vec::new();
    for p in &polys {
        let ids: Vec<u32> = p.v.iter().map(|v| at(*v)).collect();
        for i in 1..ids.len().saturating_sub(1) {
            let t = [ids[0], ids[i], ids[i + 1]];
            if t[0] != t[1] && t[1] != t[2] && t[0] != t[2] {
                tri.push(t);
            }
        }
    }
    (!tri.is_empty()).then_some((pos, tri))
}

/// The triangles split where another's corner lies inside one of their edges: a cut leaves such
/// corners, and two faces that meet there would not share an edge.
pub fn join(pos: &[[f32; 3]], tri: &mut Vec<[u32; 3]>) {
    let p = |i: u32| pos[i as usize].map(f64::from);
    let mut seen: std::collections::HashMap<(u32, u32), u32> = Default::default();
    let edges = |t: [u32; 3]| [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])];
    for &t in tri.iter() {
        edges(t).iter().for_each(|&(a, b)| *seen.entry((a.min(b), a.max(b))).or_default() += 1);
    }
    let alone = |(a, b): (u32, u32)| seen.get(&(a.min(b), a.max(b))).map_or(true, |n| *n == 1);
    let mut ends: Vec<u32> = seen.iter().filter(|e| *e.1 == 1).flat_map(|e| [e.0 .0, e.0 .1]).collect();
    ends.sort_unstable_by(|&a, &b| pos[a as usize][0].total_cmp(&pos[b as usize][0]).then(a.cmp(&b)));
    ends.dedup();
    const NEAR: f64 = 2e-6;
    let inside = |(a, b): (u32, u32)| -> Option<u32> {
        let (o, d) = (p(a), sub(p(b), p(a)));
        let (l, x0, x1) = (dot(d, d), o[0].min(o[0] + d[0]) - NEAR, o[0].max(o[0] + d[0]) + NEAR);
        let from = ends.partition_point(|&i| p(i)[0] < x0);
        ends[from..].iter().copied().take_while(|&i| p(i)[0] <= x1).find(|&i| {
            let q = sub(p(i), o);
            let (t, c) = (dot(q, d), cross(q, d));
            // (not at an end)
            i != a && i != b && t > NEAR * l.sqrt() && t < l - NEAR * l.sqrt() && dot(c, c) < NEAR * NEAR * l
        })
    };
    // (with the edges to look at: the line that splits a triangle is its two halves' own)
    let mut todo: Vec<([u32; 3], [bool; 3])> = std::mem::take(tri).into_iter().map(|t| (t, edges(t).map(alone))).collect();
    while let Some((t, open)) = todo.pop() {
        match (0..3).filter(|&k| open[k]).find_map(|k| Some((k, inside(edges(t)[k])?))) {
            Some((k, i)) => {
                let ([a, b, c], [ab, bc, ca]) = ([0, 1, 2].map(|n| t[(k + n) % 3]), [0, 1, 2].map(|n| open[(k + n) % 3]));
                if i != c {
                    todo.push(([a, i, c], [ab, false, ca]));
                    todo.push(([i, b, c], [ab, bc, false]));
                }
            }
            None => tri.push(t),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube(lo: [f32; 3], hi: [f32; 3]) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        let p: Vec<[f32; 3]> = (0..8).map(|k| [if k & 1 == 0 { lo[0] } else { hi[0] }, if k & 2 == 0 { lo[1] } else { hi[1] }, if k & 4 == 0 { lo[2] } else { hi[2] }]).collect();
        let t = vec![[0, 2, 3], [0, 3, 1], [4, 5, 7], [4, 7, 6], [0, 1, 5], [0, 5, 4], [2, 6, 7], [2, 7, 3], [0, 4, 6], [0, 6, 2], [1, 3, 7], [1, 7, 5]];
        (p, t)
    }

    fn volume(p: &[[f32; 3]], t: &[[u32; 3]]) -> f64 {
        t.iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| p[i as usize].map(|x| x as f64));
                dot(a, cross(b, c)) / 6.0
            })
            .sum()
    }

    #[test]
    fn cube_minus_corner() {
        let a = cube([0.0; 3], [1.0; 3]);
        let b = cube([0.5; 3], [2.0; 3]);
        let (p, t) = subtract((&a.0, &a.1), (&b.0, &b.1)).unwrap();
        assert!((volume(&p, &t).abs() - 0.875).abs() < 1e-4, "{}", volume(&p, &t));
        // a face the corner does not reach stays whole
        assert_eq!(t.iter().filter(|t| t.iter().all(|&i| p[i as usize][0] == 0.0)).count(), 2);
    }

    #[test]
    fn a_corner_inside_an_edge_splits_its_triangle() {
        // a square: one half whole, the other in two that meet at the middle of the diagonal
        let p = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [1.0, 1.0, 0.0], [0.5, 0.5, 0.0]];
        let mut t = vec![[0, 1, 2], [1, 3, 4], [3, 2, 4]];
        join(&p, &mut t);
        assert_eq!(t.len(), 4);
        assert!(t.iter().filter(|t| t.contains(&0)).all(|t| t.contains(&4)), "{t:?}");
    }
}
