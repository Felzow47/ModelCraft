//! Hidden lines of the views placed on Revit sheets: the faces the view sees are drawn into a
//! depth buffer, then each model edge keeps only the parts that no face hides. View
//! coordinates (u right, v up, w towards the viewer, feet), orthographic projection.

type V3 = [f64; 3];

/// Depth buffer over a rectangle of the view plane.
pub(crate) struct Hlr {
    x0: f64,
    y0: f64,
    /// pixel size (feet)
    px: f64,
    w: usize,
    h: usize,
    /// nearest depth seen at each pixel (larger = closer), -inf where nothing
    z: Vec<f32>,
    /// whose face that is (`u32::MAX`: none, or not told)
    own: Vec<u32>,
    pub(crate) faces: usize,
}

impl Hlr {
    /// Buffer over `r` = [umin, vmin, umax, vmax], at most `max_px` pixels on its longer side.
    pub(crate) fn new(r: [f64; 4], max_px: usize) -> Option<Hlr> {
        let (dw, dh) = (r[2] - r[0], r[3] - r[1]);
        if !(dw > 1e-9 && dh > 1e-9 && dw.is_finite() && dh.is_finite()) {
            return None;
        }
        let px = dw.max(dh) / max_px.max(16) as f64;
        let w = (dw / px).ceil() as usize + 3;
        let h = (dh / px).ceil() as usize + 3;
        Some(Hlr { x0: r[0] - px, y0: r[1] - px, px, w, h, z: vec![f32::NEG_INFINITY; w * h], own: vec![u32::MAX; w * h], faces: 0 })
    }

    pub(crate) fn pixel(&self) -> f64 {
        self.px
    }

    /// Draws a triangle of `owner` (view coordinates).
    pub(crate) fn tri_of(&mut self, a: V3, b: V3, c: V3, owner: u32) {
        let (mut z, mut own) = (std::mem::take(&mut self.z), std::mem::take(&mut self.own));
        let drawn = self.pixels(a, b, c, |i, d| {
            if d > z[i] {
                z[i] = d;
                own[i] = owner;
            }
        });
        (self.z, self.own) = (z, own);
        self.faces += usize::from(drawn);
    }

    /// The pixels a triangle covers and its depth at each; false when it is seen edge-on.
    fn pixels(&self, a: V3, b: V3, c: V3, mut f: impl FnMut(usize, f32)) -> bool {
        let s = |p: V3| [(p[0] - self.x0) / self.px, (p[1] - self.y0) / self.px, p[2]];
        let (a, b, c) = (s(a), s(b), s(c));
        let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
        if area.abs() < 1e-9 || !area.is_finite() {
            return false;
        }
        let xmin = a[0].min(b[0]).min(c[0]).floor().max(0.0) as usize;
        let ymin = a[1].min(b[1]).min(c[1]).floor().max(0.0) as usize;
        let xmax = (a[0].max(b[0]).max(c[0]).ceil() as isize).min(self.w as isize - 1);
        let ymax = (a[1].max(b[1]).max(c[1]).ceil() as isize).min(self.h as isize - 1);
        if xmax < 0 || ymax < 0 {
            return true;
        }
        let inv = 1.0 / area;
        for y in ymin..=ymax as usize {
            let py = y as f64 + 0.5;
            for x in xmin..=xmax as usize {
                let px = x as f64 + 0.5;
                let w0 = ((b[0] - px) * (c[1] - py) - (b[1] - py) * (c[0] - px)) * inv;
                let w1 = ((c[0] - px) * (a[1] - py) - (c[1] - py) * (a[0] - px)) * inv;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-9 || w1 < -1e-9 || w2 < -1e-9 {
                    continue;
                }
                f(y * self.w + x, (w0 * a[2] + w1 * b[2] + w2 * c[2]) as f32);
            }
        }
        true
    }

    /// Nearest face depth around a point: the farthest of the 3×3 pixels about it, so that
    /// an edge on the border of the face in front of it is not hidden by that face.
    fn depth_at(&self, u: f64, v: f64) -> f32 {
        let x = ((u - self.x0) / self.px).floor() as isize;
        let y = ((v - self.y0) / self.px).floor() as isize;
        let mut d = f32::INFINITY;
        for dy in -1..=1 {
            for dx in -1..=1 {
                let (xx, yy) = (x + dx, y + dy);
                if xx < 0 || yy < 0 || xx >= self.w as isize || yy >= self.h as isize {
                    return f32::NEG_INFINITY;
                }
                d = d.min(self.z[yy as usize * self.w + xx as usize]);
            }
        }
        d
    }

    /// Whose face is nearest at a point.
    fn owner_at(&self, u: f64, v: f64) -> u32 {
        let x = ((u - self.x0) / self.px).floor() as isize;
        let y = ((v - self.y0) / self.px).floor() as isize;
        if x < 0 || y < 0 || x >= self.w as isize || y >= self.h as isize {
            return u32::MAX;
        }
        self.own[y as usize * self.w + x as usize]
    }

    /// Whose face hides point `p` (debugging).
    pub(crate) fn hider(&self, p: V3, tol: f64) -> Option<u32> {
        ((p[2] as f32) < self.depth_at(p[0], p[1]) - tol as f32).then(|| self.owner_at(p[0], p[1]))
    }

    /// The parts of segment a-b of `me` that no face hides, and those that faces of others
    /// of a kind (`kind`) hide: (from, to, hidden by those).
    pub(crate) fn parts(&self, a: V3, b: V3, tol: f64, me: u32, kind: &dyn Fn(u32) -> bool) -> Vec<(V3, V3, bool)> {
        let len = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
        let n = ((len / (self.px * 0.5)).ceil() as usize).clamp(1, 20_000);
        let at = |t: f64| -> V3 { std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t) };
        // 0 seen, 1 hidden by another of the kind, 2 hidden
        let state = |t: f64| {
            let p = at(t);
            if p[2] as f32 >= self.depth_at(p[0], p[1]) - tol as f32 {
                return 0u8;
            }
            let o = self.owner_at(p[0], p[1]);
            if o != me && o != u32::MAX && kind(o) {
                1
            } else {
                2
            }
        };
        let mut out = Vec::new();
        let mut run: Option<(u8, f64)> = None;
        for i in 0..=n {
            let t = i as f64 / n as f64;
            let st = state(t);
            match run {
                Some((s0, t0)) if s0 == st => {
                    let _ = t0;
                }
                Some((s0, t0)) => {
                    let t1 = t - 0.5 / n as f64;
                    if s0 < 2 && t1 > t0 {
                        out.push((at(t0), at(t1), s0 == 1));
                    }
                    run = Some((st, t1));
                }
                None => run = Some((st, 0.0)),
            }
        }
        if let Some((s0, t0)) = run {
            if s0 < 2 && t0 < 1.0 {
                out.push((at(t0), b, s0 == 1));
            }
        }
        out
    }

    /// The parts of segment a-b that no face hides (view coordinates).
    pub(crate) fn visible(&self, a: V3, b: V3, tol: f64) -> Vec<(V3, V3)> {
        let len = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
        let n = ((len / (self.px * 0.5)).ceil() as usize).clamp(1, 20_000);
        let at = |t: f64| -> V3 { std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t) };
        let seen = |t: f64| {
            let p = at(t);
            p[2] as f32 >= self.depth_at(p[0], p[1]) - tol as f32
        };
        let mut out = Vec::new();
        let mut start: Option<f64> = None;
        for i in 0..=n {
            let t = i as f64 / n as f64;
            let s = seen(t);
            match (s, start) {
                (true, None) => start = Some(if i == 0 { 0.0 } else { t - 0.5 / n as f64 }),
                (false, Some(t0)) => {
                    let t1 = t - 0.5 / n as f64;
                    if t1 > t0 {
                        out.push((at(t0), at(t1)));
                    }
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(t0) = start {
            out.push((at(t0), b));
        }
        out
    }
}

/// Sutherland-Hodgman: the part of the convex polygon `poly` where `f(p) >= 0` (`f` affine).
pub(crate) fn clip_poly(poly: &[V3], f: impl Fn(V3) -> f64) -> Vec<V3> {
    let mut out = Vec::with_capacity(poly.len() + 2);
    for i in 0..poly.len() {
        let (p, q) = (poly[i], poly[(i + 1) % poly.len()]);
        let (fp, fq) = (f(p), f(q));
        if fp >= 0.0 {
            out.push(p);
        }
        if (fp >= 0.0) != (fq >= 0.0) {
            let t = fp / (fp - fq);
            out.push(std::array::from_fn(|k| p[k] + (q[k] - p[k]) * t));
        }
    }
    out
}

/// The faces seen in the rectangle `r` of the view plane, in the order to paint them: each after
/// those it hides, so that painted whole one over the other they show what the view shows.
/// (faces running through each other can hide each other: the farther one goes first)
pub(crate) fn painted(tris: &[[V3; 3]], r: [f64; 4], max_px: usize) -> Vec<usize> {
    let Some(mut h) = Hlr::new(r, max_px) else { return Vec::new() };
    for (i, t) in tris.iter().enumerate() {
        h.tri_of(t[0], t[1], t[2], i as u32);
    }
    let mut won = vec![false; tris.len()];
    for &o in h.own.iter().filter(|o| **o != u32::MAX) {
        won[o as usize] = true;
    }
    // (one too thin for any pixel's middle: seen when its own middle is)
    let mid = |t: &[V3; 3]| -> V3 { std::array::from_fn(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0) };
    let tol = 0.02 + h.px * 0.25;
    // (nor one under half a pixel in all, which nobody sees and which doubles a dense view)
    let least = h.px * h.px;
    let flat = |t: &[V3; 3]| ((t[1][0] - t[0][0]) * (t[2][1] - t[0][1]) - (t[1][1] - t[0][1]) * (t[2][0] - t[0][0])).abs() < least;
    let mut seen: Vec<usize> = (0..tris.len())
        .filter(|&i| won[i] || {
            let c = mid(&tris[i]);
            !flat(&tris[i]) && c[0] > r[0] && c[1] > r[1] && c[0] < r[2] && c[1] < r[3] && h.hider(c, tol).is_none()
        })
        .collect();
    seen.sort_by(|&a, &b| mid(&tris[a])[2].total_cmp(&mid(&tris[b])[2]));
    let mut rank = vec![u32::MAX; tris.len()];
    for (k, &i) in seen.iter().enumerate() {
        rank[i] = k as u32;
    }
    // (rank painted first, rank painted over it)
    let mut over: Vec<(u32, u32)> = Vec::new();
    for (k, &i) in seen.iter().enumerate() {
        let (t, first) = (&tris[i], over.len());
        h.pixels(t[0], t[1], t[2], |p, _| {
            let o = h.own[p];
            if o != u32::MAX && o as usize != i && over.last() != Some(&(k as u32, rank[o as usize])) {
                over.push((k as u32, rank[o as usize]));
            }
        });
        over[first..].sort_unstable();
        let mut n = first;
        for j in first..over.len() {
            if n == first || over[n - 1] != over[j] {
                over[n] = over[j];
                n += 1;
            }
        }
        over.truncate(n);
    }
    let mut waits = vec![0u32; seen.len()];
    for e in &over {
        waits[e.1 as usize] += 1;
    }
    let mut done = vec![false; seen.len()];
    let mut ready: std::collections::BinaryHeap<std::cmp::Reverse<u32>> = (0..seen.len() as u32).filter(|k| waits[*k as usize] == 0).map(std::cmp::Reverse).collect();
    let (mut out, mut next) = (Vec::with_capacity(seen.len()), 0);
    while out.len() < seen.len() {
        let k = match ready.pop() {
            Some(k) => k.0 as usize,
            None => {
                while done[next] {
                    next += 1;
                }
                next
            }
        };
        if std::mem::replace(&mut done[k], true) {
            continue;
        }
        out.push(seen[k]);
        let from = over.partition_point(|e| (e.0 as usize) < k);
        for e in over[from..].iter().take_while(|e| e.0 as usize == k) {
            let w = &mut waits[e.1 as usize];
            *w -= 1;
            if *w == 0 && !done[e.1 as usize] {
                ready.push(std::cmp::Reverse(e.1));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faces_painted_back_to_front() {
        // a long face sloping down away from a near one, whose middle is nearer than the
        // small face lying on its far end; one under it, unseen
        let slope = [[0.0, 0.0, 0.0], [20.0, 0.0, 20.0], [0.0, 9.0, 0.0]];
        let small = [[1.0, 1.0, 3.0], [3.0, 1.0, 3.5], [1.0, 3.0, 3.0]];
        let under = [[1.0, 1.0, -3.0], [2.0, 1.0, -3.0], [1.0, 2.0, -3.0]];
        assert_eq!(painted(&[small, slope, under], [0.0, 0.0, 20.0, 10.0], 200), vec![1, 0]);
    }

    #[test]
    fn square_hides_line_behind() {
        let mut h = Hlr::new([0.0, 0.0, 10.0, 10.0], 200).unwrap();
        // square at depth 1 covering x 2..6
        h.tri_of([2.0, 0.0, 1.0], [6.0, 0.0, 1.0], [6.0, 10.0, 1.0], 0);
        h.tri_of([2.0, 0.0, 1.0], [6.0, 10.0, 1.0], [2.0, 10.0, 1.0], 0);
        // a line behind it, across
        let v = h.visible([0.0, 5.0, 0.0], [10.0, 5.0, 0.0], 0.01);
        assert_eq!(v.len(), 2);
        assert!((v[0].1[0] - 2.0).abs() < 0.2 && (v[1].0[0] - 6.0).abs() < 0.2);
        // a line in front stays whole
        assert_eq!(h.visible([0.0, 5.0, 2.0], [10.0, 5.0, 2.0], 0.01).len(), 1);
        // the square's own border stays
        assert_eq!(h.visible([2.0, 1.0, 1.0], [2.0, 9.0, 1.0], 0.01).len(), 1);
    }

    #[test]
    fn clip_triangle() {
        let t = [[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]];
        let c = clip_poly(&t, |p| 1.0 - p[0]);
        assert_eq!(c.len(), 4);
    }
}
