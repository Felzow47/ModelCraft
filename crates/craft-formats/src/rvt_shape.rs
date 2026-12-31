//! Revit element shapes rebuilt from the decoded element data (`rvt_geom`): Revit does not
//! store the meshes of walls, floors or family solids in the file, only what drives them, so
//! the solids are rebuilt here the way they are defined:
//!
//! - walls: the elevation profile (`VWallExtrusionHelper` curve loops, in the vertical plane
//!   of the location line) extruded across the wall between its outermost side faces
//!   (`m_pRefFaces` planes), minus the openings of the inserts that cut it (doors, windows,
//!   embedded walls: their boxes projected on the wall);
//! - floors, ceilings, pads: the sketch loops between the bottom and top faces;
//! - family solids (`ExtrusionElem`): the sketch loops extruded along the sketch plane normal
//!   between the start and end parameters, placed by every instance's transform (families
//!   whose document is in the project file: in-place families and the like).
//!
//! Regions are tessellated by a strip (trapezoid) decomposition, which handles holes,
//! several loops and rectangular cut-outs without a general polygon boolean.
//!
//! Clean-room, from byte observations only (see docs/rvt-rea-notes.md).

use crate::rvt_formula::{Expr, Table};
use crate::rvt_browser::Schema;
use crate::rvt_geom::{elements, Obj, Tree, G};
use crate::det::HashMap;

type V3 = [f64; 3];
const FEET: f64 = 0.3048;

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn mul(a: V3, k: f64) -> V3 {
    [a[0] * k, a[1] * k, a[2] * k]
}
fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn norm(a: V3) -> Option<V3> {
    let l = dot(a, a).sqrt();
    (l > 1e-12 && l.is_finite()).then(|| mul(a, 1.0 / l))
}
fn v3(s: Option<&[f64]>) -> Option<V3> {
    let s = s?;
    (s.len() >= 3 && s[..3].iter().all(|x| x.is_finite())).then(|| [s[0], s[1], s[2]])
}

/// The built-in solid fill pattern.
const SOLID_FILL: i64 = 3;

/// A triangle mesh in metres.
#[derive(Debug, Default, Clone)]
pub struct Mesh {
    pub pos: Vec<[f32; 3]>,
    pub tri: Vec<[u32; 3]>,
    /// Material of its triangles from each start index on (empty: none known).
    pub runs: Vec<(u32, Mat)>,
    /// Its triangles of a transparent material that has a surface pattern, from .. to: they hide
    /// nothing (without a pattern Revit's hidden line views draw them opaque).
    pub clear: Vec<(u32, u32)>,
    /// One of its materials has a surface pattern (drawn hatched in plan).
    pub patterned: bool,
    /// One of its materials has a cut pattern: its sections are hatched.
    pub cut_hatched: bool,
    /// The colour its sections are filled with: one of its materials is cut in the solid pattern.
    pub cut_fill: Option<[u8; 3]>,
    /// Family element visibility (`m_famElemVisibility`) of its triangles from each start
    /// index on (empty: shown everywhere).
    pub vis: Vec<(u32, i64)>,
    /// Subcategory of its triangles from each start index on (`rvt_annot::scoped` family
    /// subcategory, -1: its category's).
    pub cats: Vec<(u32, i64)>,
    /// Its round faces: whole cylinders extruded from circles (once the materials are resolved,
    /// those with a surface pattern).
    pub(crate) tubes: Vec<Tube>,
}

/// A cylinder of a solid (feet).
#[derive(Debug, Clone)]
pub(crate) struct Tube {
    /// Its axis, end to end.
    pub ends: [V3; 2],
    /// From the axis to where its two halves meet: its radius is this one's length.
    pub seam: V3,
    mat: Mat,
    /// The surface pattern of its material, and its colour.
    pub pattern: Option<(i64, [u8; 3])>,
}

/// A family's geometry fitted to one of its types (or to an instance with its own sizes): the
/// family document holds the geometry of one type, and each type keeps its reference planes as
/// Revit regenerated them for its sizes (`m_refFaces`). Along each axis of the family, the
/// positions of the reference planes in the document and in the type, sorted: a point between
/// two planes moves in proportion, one beyond the last plane moves with it (feet).
#[derive(Debug, Clone, Default)]
pub struct Stretch(pub [Vec<(f64, f64)>; 3]);

impl Stretch {
    /// Where coordinate `x` (feet) along axis `a` goes.
    pub fn map(&self, a: usize, x: f64) -> f64 {
        let k = &self.0[a];
        let (Some(first), Some(last)) = (k.first(), k.last()) else { return x };
        if x <= first.0 {
            return x + first.1 - first.0;
        }
        if x >= last.0 {
            return x + last.1 - last.0;
        }
        let i = k.partition_point(|p| p.0 <= x).clamp(1, k.len() - 1);
        let (a0, a1) = (k[i - 1], k[i]);
        a0.1 + (x - a0.0) * (a1.1 - a0.1) / (a1.0 - a0.0)
    }

    /// Where point `p` (feet, family frame) goes.
    pub fn apply(&self, p: V3) -> V3 {
        [self.map(0, p[0]), self.map(1, p[1]), self.map(2, p[2])]
    }

    /// A mesh (metres, family frame) moved by the stretch.
    fn mesh(&self, m: &Mesh) -> Mesh {
        let mut m = m.clone();
        for q in m.pos.iter_mut() {
            let r = self.apply([q[0] as f64 / FEET, q[1] as f64 / FEET, q[2] as f64 / FEET]);
            *q = [(r[0] * FEET) as f32, (r[1] * FEET) as f32, (r[2] * FEET) as f32];
        }
        for t in m.tubes.iter_mut() {
            let a = self.apply(t.ends[0]);
            t.seam = sub(self.apply(add(t.ends[0], t.seam)), a);
            t.ends = [a, self.apply(t.ends[1])];
        }
        m
    }

    /// Built from (document, type) positions along each axis: sorted, a position given twice
    /// kept once; None when the planes would cross (not a stretch).
    fn new(mut axes: [Vec<(f64, f64)>; 3]) -> Option<Stretch> {
        for k in axes.iter_mut() {
            k.sort_by(|a, b| a.0.total_cmp(&b.0));
            k.dedup_by(|b, a| (b.0 - a.0).abs() < 1e-6);
            if k.windows(2).any(|w| w[1].1 < w[0].1 - 1e-6) {
                return None;
            }
        }
        Some(Stretch(axes))
    }

    /// This one, through `own` planes (axis, document, type) first: its own that do not cross
    /// them stay. As it is along an axis where they disagree.
    fn with<'a>(&self, own: impl Iterator<Item = &'a (usize, f64, f64)>) -> Stretch {
        let mut ks: [Vec<(f64, f64)>; 3] = Default::default();
        for &(a, x, y) in own {
            ks[a].push((x, y));
        }
        let crosses = |p: &(f64, f64), q: &(f64, f64)| (p.0 < q.0 + 1e-6 && p.1 > q.1 + 1e-6) || (q.0 < p.0 + 1e-6 && q.1 > p.1 + 1e-6);
        Stretch(std::array::from_fn(|a| {
            let k = &mut ks[a];
            if k.is_empty() || k.iter().any(|p| k.iter().any(|q| crosses(p, q))) {
                return self.0[a].clone();
            }
            let n = k.len();
            for p in &self.0[a] {
                if k[..n].iter().all(|q| (p.0 - q.0).abs() > 1e-6 && !crosses(p, q)) {
                    k.push(*p);
                }
            }
            k.sort_by(|a, b| a.0.total_cmp(&b.0));
            k.dedup_by(|b, a| (b.0 - a.0).abs() < 1e-6);
            k.clone()
        }))
    }

    /// Total distance the planes move (feet).
    fn amount(&self) -> f64 {
        self.0.iter().flatten().map(|(d, n)| (d - n).abs()).sum()
    }
}

/// The mirror a family instance's flips (hand, facing) put on its family's x and y. One flip
/// mirrors y, whichever it is (the type of its own that the instance then has shows it: its
/// reference faces are the family's with y reversed): a hand flip is that mirror and a half
/// turn, which the instance's stored placement holds, as it holds that of both flips.
pub(crate) fn flip_signs(hand: bool, facing: bool) -> (f64, f64) {
    (1.0, if hand != facing { -1.0 } else { 1.0 })
}

/// Origin and normal of a `Plane` surface.
fn plane_of(o: &Obj) -> Option<(V3, V3)> {
    let (p, x, y) = (v3(o.fs("m_origin"))?, v3(o.fs("m_xVec"))?, v3(o.fs("m_yVec"))?);
    Some((p, cross(x, y)))
}

/// Material of a family solid: none, a material element, the family parameter giving it, or
/// (once resolved) its colour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mat {
    None,
    Elem(i64),
    Param(i64),
    Color(Paint),
}

/// A material's colour and opacity (%).
pub type Paint = ([u8; 3], u8);

/// The "Material" parameter of family solids.
const MATERIAL_PARAM: i64 = -1002107;

/// `BuiltInParameter`s of a connector: its width, its height, its radius.
const CONNECTOR_WIDTH: i64 = -1133403;
const CONNECTOR_HEIGHT: i64 = -1133404;
const CONNECTOR_RADIUS: i64 = -1133401;

/// `BuiltInParameter` of a takeoff: how far it goes past its connector to the main.
const TAKEOFF_PROJECTION: i64 = -1114214;

/// `BuiltInParameter` of a sweep of straight pieces: the most each turns.
const SEGMENT_ANGLE: i64 = -1001819;

/// The classes of insulation and linings, and of their types.
const INSULATION: [&str; 2] = ["RbsInsulation", "RbsDuctLining"];
const INSULATION_TYPES: [&str; 3] = ["RbsDuctInsulationType", "RbsPipeInsulationType", "RbsDuctLiningType"];

/// A solid's material: its family parameter, else its own value.
fn mat_of(tr: &Tree, s: &Schema) -> Mat {
    let param = tr.objs.iter().filter(|o| s.name(o.tag) == "FamilyParametrizedElemParamsCell").flat_map(|o| o.list("m_paramDrivenData").iter()).find(|d| d.int("m_elemPropId") == Some(MATERIAL_PARAM)).and_then(|d| d.int("m_famParamId"));
    if let Some(p) = param {
        return Mat::Param(p);
    }
    if let Some(m) = tr.root.int("m_materialId").filter(|v| *v > 0) {
        return Mat::Elem(m);
    }
    let own = tr.root.ptr("m_pParamValueSetElementId").and_then(|i| tr.objs.get(i)).and_then(|o| o.list("m_paramSet").iter().find(|p| p.int("m_paramId") == Some(MATERIAL_PARAM)).and_then(|p| p.int("m_value")));
    own.filter(|v| *v > 0).map_or(Mat::None, Mat::Elem)
}

/// The opacity (%) of a material by its transparency (0 to 1).
pub(crate) fn opacity(transparency: f64) -> u8 {
    ((1.0 - transparency) * 100.0).round() as u8
}

/// Element-id values of the family parameters an element holds (`FamilyParams.m_params`).
fn family_elem_values(tr: &Tree, s: &Schema) -> HashMap<i64, i64> {
    tr.objs.iter().filter(|o| s.name(o.tag) == "FamilyParams").flat_map(|o| o.list("m_params").iter()).filter_map(|p| Some((p.int("m_paramId")?, p.int("m_elemId").filter(|v| *v > 0)?))).collect()
}

impl Mesh {
    /// The parts of it in the voids `vs` taken away.
    fn cut<'a>(&mut self, vs: impl Iterator<Item = &'a Mesh>) {
        let mut any = false;
        for v in vs {
            let (Some(a), Some(b)) = (self.bbox(), v.bbox()) else { continue };
            if (0..3).any(|k| a.1[k] < b.0[k] || b.1[k] < a.0[k]) {
                continue;
            }
            let Some((pos, tri)) = crate::rvt_csg::subtract((&self.pos, &self.tri), (&v.pos, &v.tri)) else { continue };
            let runs = self.runs.first().map(|r| vec![(0, r.1)]).unwrap_or_default();
            let vis = self.vis.first().map(|r| vec![(0, r.1)]).unwrap_or_default();
            let cats = self.cats.first().map(|r| vec![(0, r.1)]).unwrap_or_default();
            // shortcut: no pattern on a round face a void cuts, until a printed one shows how
            *self = Mesh { pos, tri, runs, patterned: self.patterned, cut_hatched: self.cut_hatched, cut_fill: self.cut_fill, vis, cats, tubes: Vec::new(), clear: Vec::new() };
            any = true;
        }
        if any {
            crate::rvt_csg::join(&self.pos, &mut self.tri);
        }
    }

    /// The resolved colour of triangle `k`'s material.
    pub fn color_of(&self, k: usize) -> Option<Paint> {
        let i = self.runs.partition_point(|r| r.0 as usize <= k);
        match self.runs.get(i.checked_sub(1)?)?.1 {
            Mat::Color(c) => Some(c),
            _ => None,
        }
    }

    /// Its triangles grouped by what `paint` gives each one, in order.
    pub fn by_paint(&self, paint: impl Fn(usize) -> Option<Paint>) -> Vec<(Option<Paint>, Vec<[u32; 3]>)> {
        let mut out: Vec<(Option<Paint>, Vec<[u32; 3]>)> = Vec::new();
        for (k, t) in self.tri.iter().enumerate() {
            let c = paint(k);
            match out.iter_mut().find(|g| g.0 == c) {
                Some(g) => g.1.push(*t),
                None => out.push((c, vec![*t])),
            }
        }
        out
    }
    pub fn bbox(&self) -> Option<([f32; 3], [f32; 3])> {
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for p in &self.pos {
            for a in 0..3 {
                lo[a] = lo[a].min(p[a]);
                hi[a] = hi[a].max(p[a]);
            }
        }
        (!self.pos.is_empty()).then_some((lo, hi))
    }
}

/// A frame: origin and three axes (feet). Points (u, v, w) map to `o + u·U + v·V + w·N`.
#[derive(Clone, Copy, Debug)]
struct Frame {
    o: V3,
    u: V3,
    v: V3,
    n: V3,
}

impl Frame {
    fn at(&self, u: f64, v: f64, w: f64) -> V3 {
        add(
            add(add(self.o, mul(self.u, u)), mul(self.v, v)),
            mul(self.n, w),
        )
    }
    fn uv(&self, p: V3) -> [f64; 2] {
        let d = sub(p, self.o);
        [dot(d, self.u), dot(d, self.v)]
    }
}

// ------------------------------------------------------------------ curves and loops

/// Points along a curve object (feet), start to end.
pub(crate) fn curve_points(c: &Obj, s: &Schema) -> Vec<V3> {
    curve_points_within(c, s, 0.03)
}

/// `curve_points` with chords within `tol` (feet) on large arcs.
pub(crate) fn curve_points_within(c: &Obj, s: &Schema, tol: f64) -> Vec<V3> {
    let ep = c.fs("m_endParams").unwrap_or(&[]);
    let (t0, t1) = match ep {
        [a, b, ..] if a.is_finite() && b.is_finite() => (*a, *b),
        _ => return vec![],
    };
    match s.name(c.tag) {
        "GLine" => {
            let (Some(o), Some(d)) = (v3(c.fs("m_origin")), v3(c.fs("m_dirVec"))) else {
                return vec![];
            };
            vec![add(o, mul(d, t0)), add(o, mul(d, t1))]
        }
        "GArc" | "GEllipse" => {
            let (Some(ce), Some(x), Some(y)) =
                (v3(c.fs("m_center")), v3(c.fs("m_xVec")), v3(c.fs("m_yVec")))
            else {
                return vec![];
            };
            let (rx, ry) = match s.name(c.tag) {
                "GArc" => {
                    let r = match c.get("m_radius") {
                        Some(G::F(r)) => *r,
                        _ => return vec![],
                    };
                    (r, r)
                }
                _ => match (c.get("m_xLen"), c.get("m_yLen")) {
                    (Some(G::F(a)), Some(G::F(b))) => (*a, *b),
                    _ => return vec![],
                },
            };
            // equal bounds: the whole circle
            let span = if t1 == t0 { std::f64::consts::TAU } else { t1 - t0 };
            if !(span.abs() < 64.0) {
                return vec![];
            }
            // 24 segments a turn, finer on large radii (chord within about 1 cm)
            let r = rx.abs().max(ry.abs());
            let step = if r > tol {
                (std::f64::consts::PI / 12.0).min(2.0 * (1.0 - tol / r).acos())
            } else {
                std::f64::consts::PI / 12.0
            };
            let n = ((span.abs() / step.max(std::f64::consts::PI / 96.0)).ceil() as usize)
                .clamp(2, 192);
            (0..=n)
                .map(|i| {
                    let t = t0 + span * i as f64 / n as f64;
                    add(ce, add(mul(x, rx * t.cos()), mul(y, ry * t.sin())))
                })
                .collect()
        }
        "GNurbSpline" => nurbs_points(c, t0, t1),
        "GHermiteSpline" => hermite_points(c),
        _ => vec![],
    }
}

/// Points along a Hermite spline (`m_NodeArray`: parameter, point and tangent of each node).
pub(crate) fn hermite_points(c: &Obj) -> Vec<V3> {
    let nodes: Vec<(f64, V3, V3)> = c
        .list("m_NodeArray")
        .iter()
        .filter_map(|n| {
            let t = match n.get("m_iParametr")? {
                G::F(t) => *t,
                _ => return None,
            };
            Some((t, v3(n.fs("m_iPoint"))?, v3(n.fs("m_iTangent"))?))
        })
        .collect();
    let mut out = Vec::new();
    for w in nodes.windows(2) {
        let ((t0, p0, m0), (t1, p1, m1)) = (w[0], w[1]);
        let d = t1 - t0;
        for k in 0..16 {
            let t = k as f64 / 16.0;
            let (t2, t3) = (t * t, t * t * t);
            let (h00, h10, h01, h11) = (2.0 * t3 - 3.0 * t2 + 1.0, t3 - 2.0 * t2 + t, -2.0 * t3 + 3.0 * t2, t3 - t2);
            out.push(std::array::from_fn(|a| h00 * p0[a] + h10 * d * m0[a] + h01 * p1[a] + h11 * d * m1[a]));
        }
    }
    if let Some(n) = nodes.last() {
        out.push(n.1);
    }
    out
}

/// Points along a NURBS curve between parameters `t0` and `t1` (de Boor); its control polygon
/// when its knots do not read.
fn nurbs_points(c: &Obj, t0: f64, t1: f64) -> Vec<V3> {
    let ctrl: Vec<(V3, f64)> = c
        .list("m_ctrlPoints")
        .iter()
        .filter_map(|p| Some((v3(p.fs("m_Point"))?, p.fs("m_Weight").and_then(|w| w.first().copied()).or(match p.get("m_Weight") {
            Some(G::F(w)) => Some(*w),
            _ => None,
        }).unwrap_or(1.0))))
        .collect();
    let polygon = || ctrl.iter().map(|c| c.0).collect::<Vec<_>>();
    let p = c.int("m_Degree").unwrap_or(0).max(0) as usize;
    let knots = c.fs("m_Knots").unwrap_or(&[]);
    if p == 0 || ctrl.len() <= p || knots.len() != ctrl.len() + p + 1 || !(t1 > t0) {
        return polygon();
    }
    let n = (ctrl.len() * 8).clamp(16, 192);
    (0..=n)
        .map(|i| {
            let t = (t0 + (t1 - t0) * i as f64 / n as f64).clamp(knots[p], knots[ctrl.len()]);
            // knot span
            let mut k = p;
            while k + 1 < ctrl.len() && t >= knots[k + 1] {
                k += 1;
            }
            let mut d: Vec<[f64; 4]> = (0..=p)
                .map(|j| {
                    let (q, w) = ctrl[j + k - p];
                    [q[0] * w, q[1] * w, q[2] * w, w]
                })
                .collect();
            for r in 1..=p {
                for j in (r..=p).rev() {
                    let (a, b) = (knots[j + k - p], knots[j + 1 + k - r]);
                    let f = if b > a { (t - a) / (b - a) } else { 0.0 };
                    let prev = d[j - 1];
                    for e in 0..4 {
                        d[j][e] = prev[e] * (1.0 - f) + d[j][e] * f;
                    }
                }
            }
            let w = if d[p][3].abs() > 1e-12 { d[p][3] } else { 1.0 };
            [d[p][0] / w, d[p][1] / w, d[p][2] / w]
        })
        .collect()
}

/// The curves of a `CurveLoop` chained into one closed polyline (feet).
fn loop_points(lp: &Obj, tr: &Tree, s: &Schema) -> Vec<V3> {
    let curves: Vec<Vec<V3>> = lp
        .ptrs("m_curves")
        .iter()
        .filter_map(|&i| tr.objs.get(i))
        .map(|c| curve_points(c, s))
        .filter(|p| p.len() >= 2)
        .collect();
    chain(curves)
}

fn chain(mut curves: Vec<Vec<V3>>) -> Vec<V3> {
    if curves.is_empty() {
        return vec![];
    }
    let d2 = |a: V3, b: V3| dot(sub(a, b), sub(a, b));
    let mut out = curves.remove(0);
    // orient the first curve towards the next one
    if let Some(nx) = curves.first() {
        let (a, b) = (out[0], *out.last().unwrap());
        let m = |p: V3| d2(p, nx[0]).min(d2(p, *nx.last().unwrap()));
        if m(a) < m(b) {
            out.reverse();
        }
    }
    while !curves.is_empty() {
        let tail = *out.last().unwrap();
        // nearest next curve (normally the next one in order)
        let (k, rev) = curves
            .iter()
            .enumerate()
            .map(|(k, c)| {
                let (ds, de) = (d2(tail, c[0]), d2(tail, *c.last().unwrap()));
                (k, de < ds, ds.min(de))
            })
            .min_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)))
            .map(|(k, r, _)| (k, r))
            .unwrap();
        let mut c = curves.remove(k);
        if rev {
            c.reverse();
        }
        out.extend(c.into_iter().skip(1));
    }
    if out.len() > 1 && d2(out[0], *out.last().unwrap()) < 1e-8 {
        out.pop();
    }
    out
}

// ------------------------------------------------------------------ region tessellation

/// `y = k·u + m` on a strip.
#[derive(Clone, Copy, Debug)]
struct Lin {
    k: f64,
    m: f64,
}
impl Lin {
    fn at(&self, u: f64) -> f64 {
        self.k * u + self.m
    }
}

const MAX_STRIPS: usize = 20_000;

/// Tessellates the region inside `loops` (even-odd) minus the rectangles `cuts`
/// (`[u0, v0, u1, v1]`), extruded from `w0` to `w1`: returns (u, v, w) points and triangles
/// oriented outwards (for a right-handed frame U, V, N).
fn extrude_region(
    loops: &[Vec<[f64; 2]>],
    cuts: &[[f64; 4]],
    w0: f64,
    w1: f64,
) -> (Vec<V3>, Vec<[u32; 3]>) {
    let (w0, w1) = if w1 < w0 { (w1, w0) } else { (w0, w1) };
    let mut pts: Vec<V3> = Vec::new();
    let mut tri: Vec<[u32; 3]> = Vec::new();
    let mut us: Vec<f64> = loops
        .iter()
        .flatten()
        .map(|p| p[0])
        .filter(|x| x.is_finite())
        .collect();
    for c in cuts {
        us.push(c[0]);
        us.push(c[2]);
    }
    us.sort_by(f64::total_cmp);
    us.dedup_by(|a, b| (*a - *b).abs() < 1e-7);
    if us.len() < 2 || us.len() > MAX_STRIPS {
        return (pts, tri);
    }
    let edges: Vec<([f64; 2], [f64; 2])> = loops
        .iter()
        .filter(|l| l.len() >= 3)
        .flat_map(|l| (0..l.len()).map(move |i| (l[i], l[(i + 1) % l.len()])))
        .filter(|(a, b)| (a[0] - b[0]).abs() > 1e-9)
        .map(|(a, b)| if a[0] < b[0] { (a, b) } else { (b, a) })
        .collect();
    let quad = |p: [V3; 4], pts: &mut Vec<V3>, tri: &mut Vec<[u32; 3]>| {
        let b = pts.len() as u32;
        pts.extend_from_slice(&p);
        tri.push([b, b + 1, b + 2]);
        tri.push([b, b + 2, b + 3]);
    };
    let mut prev: Vec<(Lin, Lin)> = Vec::new();
    let mut prev_u1 = us[0];
    for s in 0..us.len() {
        let (u0, u1) = (us[s], *us.get(s + 1).unwrap_or(&us[s]));
        let mut cur: Vec<(Lin, Lin)> = Vec::new();
        if s + 1 < us.len() {
            let um = (u0 + u1) * 0.5;
            let mut xs: Vec<Lin> = edges
                .iter()
                .filter(|(a, b)| a[0] < um && b[0] > um)
                .map(|(a, b)| {
                    let k = (b[1] - a[1]) / (b[0] - a[0]);
                    Lin {
                        k,
                        m: a[1] - k * a[0],
                    }
                })
                .collect();
            xs.sort_by(|a, b| a.at(um).total_cmp(&b.at(um)));
            let mut iv: Vec<(Lin, Lin)> = xs.chunks_exact(2).map(|c| (c[0], c[1])).collect();
            for c in cuts.iter().filter(|c| c[0] <= um && c[2] >= um) {
                let (lo, hi) = (Lin { k: 0.0, m: c[1] }, Lin { k: 0.0, m: c[3] });
                let mut next = Vec::new();
                for (a, b) in iv {
                    let (ya, yb) = (a.at(um), b.at(um));
                    if c[3] <= ya || c[1] >= yb {
                        next.push((a, b));
                        continue;
                    }
                    if c[1] > ya {
                        next.push((a, lo));
                    }
                    if c[3] < yb {
                        next.push((hi, b));
                    }
                }
                iv = next;
            }
            cur = iv;
        }
        // vertical boundary at u0 between the previous strip and this one
        let ul = u0;
        let left: Vec<(f64, f64)> = if (prev_u1 - ul).abs() < 1e-9 {
            prev.iter().map(|(a, b)| (a.at(ul), b.at(ul))).collect()
        } else {
            vec![]
        };
        let right: Vec<(f64, f64)> = cur.iter().map(|(a, b)| (a.at(ul), b.at(ul))).collect();
        for (a, b) in diff(&left, &right) {
            // covered on the left only: outward +U, edge direction +V
            quad(
                [[ul, a, w0], [ul, b, w0], [ul, b, w1], [ul, a, w1]],
                &mut pts,
                &mut tri,
            );
        }
        for (a, b) in diff(&right, &left) {
            quad(
                [[ul, b, w0], [ul, a, w0], [ul, a, w1], [ul, b, w1]],
                &mut pts,
                &mut tri,
            );
        }
        if s + 1 >= us.len() {
            break;
        }
        for (lo, hi) in &cur {
            let (a0, a1, b0, b1) = (lo.at(u0), lo.at(u1), hi.at(u0), hi.at(u1));
            // caps
            quad(
                [[u0, a0, w1], [u1, a1, w1], [u1, b1, w1], [u0, b0, w1]],
                &mut pts,
                &mut tri,
            );
            quad(
                [[u0, a0, w0], [u0, b0, w0], [u1, b1, w0], [u1, a1, w0]],
                &mut pts,
                &mut tri,
            );
            // bottom edge (outward -V) and top edge (outward +V)
            quad(
                [[u0, a0, w0], [u1, a1, w0], [u1, a1, w1], [u0, a0, w1]],
                &mut pts,
                &mut tri,
            );
            quad(
                [[u1, b1, w0], [u0, b0, w0], [u0, b0, w1], [u1, b1, w1]],
                &mut pts,
                &mut tri,
            );
        }
        prev = cur;
        prev_u1 = u1;
    }
    // drop degenerate triangles (zero-height trapezoid ends)
    tri.retain(|t| {
        let (a, b, c) = (pts[t[0] as usize], pts[t[1] as usize], pts[t[2] as usize]);
        dot(cross(sub(b, a), sub(c, a)), cross(sub(b, a), sub(c, a))) > 1e-18
    });
    (pts, tri)
}

/// Parts of the union of intervals `a` not covered by the union of `b`.
fn diff(a: &[(f64, f64)], b: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for &(lo, hi) in a {
        let mut segs = vec![(lo.min(hi), lo.max(hi))];
        for &(c, d) in b {
            let (c, d) = (c.min(d), c.max(d));
            segs = segs
                .into_iter()
                .flat_map(|(x, y)| {
                    let mut r = Vec::new();
                    if d <= x || c >= y {
                        r.push((x, y));
                    } else {
                        if c > x {
                            r.push((x, c));
                        }
                        if d < y {
                            r.push((d, y));
                        }
                    }
                    r
                })
                .collect();
        }
        out.extend(segs.into_iter().filter(|(x, y)| y - x > 1e-7));
    }
    out
}

/// Region in frame `f` extruded between `w0` and `w1` (feet) as a mesh in metres.
fn solid(
    f: &Frame,
    loops: &[Vec<[f64; 2]>],
    cuts: &[[f64; 4]],
    w0: f64,
    w1: f64,
    trf: Option<&Trf>,
) -> Mesh {
    let (pts, tri) = extrude_region(loops, cuts, w0, w1);
    let mut m = Mesh {
        pos: Vec::with_capacity(pts.len()),
        tri,
        ..Default::default()
    };
    let flip = trf.is_some_and(|t| t.det() < 0.0);
    for p in pts {
        let mut q = f.at(p[0], p[1], p[2]);
        if let Some(t) = trf {
            q = t.apply(q);
        }
        m.pos.push([
            (q[0] * FEET) as f32,
            (q[1] * FEET) as f32,
            (q[2] * FEET) as f32,
        ]);
    }
    if flip {
        for t in &mut m.tri {
            t.swap(1, 2);
        }
    }
    m
}

// ------------------------------------------------------------------ swept solids

/// Closed loops and open chains formed by curves (feet) whose ends meet.
fn loops_from(curves: &[Vec<V3>]) -> (Vec<Vec<V3>>, Vec<Vec<V3>>) {
    let d2 = |a: V3, b: V3| dot(sub(a, b), sub(a, b));
    let tol = 1e-8;
    let mut left: Vec<Vec<V3>> = curves.iter().filter(|c| c.len() >= 2).cloned().collect();
    let (mut closed, mut open) = (Vec::new(), Vec::new());
    while !left.is_empty() {
        let mut cur = left.remove(0);
        loop {
            if cur.len() > 2 && d2(cur[0], *cur.last().unwrap()) < tol {
                break;
            }
            let tail = *cur.last().unwrap();
            let head = cur[0];
            if let Some(k) = left
                .iter()
                .position(|c| d2(c[0], tail) < tol || d2(*c.last().unwrap(), tail) < tol)
            {
                let mut c = left.remove(k);
                if d2(c[0], tail) >= tol {
                    c.reverse();
                }
                cur.extend(c.into_iter().skip(1));
            } else if let Some(k) = left
                .iter()
                .position(|c| d2(c[0], head) < tol || d2(*c.last().unwrap(), head) < tol)
            {
                let mut c = left.remove(k);
                if d2(*c.last().unwrap(), head) >= tol {
                    c.reverse();
                }
                c.pop();
                c.extend(cur);
                cur = c;
            } else {
                break;
            }
        }
        if cur.len() > 3 && d2(cur[0], *cur.last().unwrap()) < tol {
            cur.pop();
            closed.push(cur);
        } else {
            open.push(cur);
        }
    }
    (closed, open)
}

fn area2(l: &[[f64; 2]]) -> f64 {
    (0..l.len())
        .map(|i| {
            let (a, b) = (l[i], l[(i + 1) % l.len()]);
            a[0] * b[1] - b[0] * a[1]
        })
        .sum::<f64>()
        * 0.5
}

fn inside(p: [f64; 2], l: &[[f64; 2]]) -> bool {
    let mut c = false;
    for i in 0..l.len() {
        let (a, b) = (l[i], l[(i + 1) % l.len()]);
        if (a[1] > p[1]) != (b[1] > p[1])
            && p[0] < a[0] + (p[1] - a[1]) / (b[1] - a[1]) * (b[0] - a[0])
        {
            c = !c;
        }
    }
    c
}

/// Orients outer loops counter-clockwise and holes clockwise (even-odd nesting).
fn orient(mut loops: Vec<Vec<[f64; 2]>>) -> Vec<Vec<[f64; 2]>> {
    let depth: Vec<usize> = (0..loops.len())
        .map(|i| {
            (0..loops.len())
                .filter(|&j| j != i && inside(loops[i][0], &loops[j]))
                .count()
        })
        .collect();
    for (l, d) in loops.iter_mut().zip(depth) {
        if (area2(l) > 0.0) != (d % 2 == 0) {
            l.reverse();
        }
    }
    loops
}

/// Region inside `loops` as triangles facing +N (counter-clockwise in u, v).
fn cap2d(loops: &[Vec<[f64; 2]>]) -> (Vec<[f64; 2]>, Vec<[u32; 3]>) {
    let (pts, tri) = extrude_region(loops, &[], 0.0, 1.0);
    let mut out = Vec::new();
    let mut ix: HashMap<usize, u32> = HashMap::default();
    let mut t2 = Vec::new();
    for t in tri {
        if t.iter().all(|&k| (pts[k as usize][2] - 1.0).abs() < 1e-12) {
            let mut q = [0u32; 3];
            for (n, &k) in t.iter().enumerate() {
                q[n] = *ix.entry(k as usize).or_insert_with(|| {
                    out.push([pts[k as usize][0], pts[k as usize][1]]);
                    (out.len() - 1) as u32
                });
            }
            t2.push(q);
        }
    }
    (out, t2)
}

/// Mesh (metres) from rings of loops (feet, one ring per station, loops with matching point
/// counts, counter-clockwise about the advance direction) and the end caps (`cap0` facing
/// backwards, `cap1` forwards). Turned inside out when its signed volume is negative.
fn assemble(
    rings: &[Vec<Vec<V3>>],
    wrap: bool,
    caps: [Option<(Vec<V3>, Vec<[u32; 3]>)>; 2],
) -> Option<Mesh> {
    let mut pts: Vec<V3> = Vec::new();
    let mut tri: Vec<[u32; 3]> = Vec::new();
    let n = rings.len();
    let steps = if wrap { n } else { n.saturating_sub(1) };
    for i in 0..steps {
        let (a, b) = (&rings[i], &rings[(i + 1) % n]);
        for (la, lb) in a.iter().zip(b) {
            let m = la.len();
            if m != lb.len() {
                return None;
            }
            for j in 0..m {
                let k = (j + 1) % m;
                let base = pts.len() as u32;
                pts.extend_from_slice(&[la[j], la[k], lb[k], lb[j]]);
                tri.push([base, base + 1, base + 2]);
                tri.push([base, base + 2, base + 3]);
            }
        }
    }
    for (e, c) in caps.into_iter().enumerate() {
        if let Some((p, t)) = c {
            let base = pts.len() as u32;
            pts.extend(p);
            tri.extend(t.into_iter().map(|t| {
                if e == 0 {
                    [t[0] + base, t[2] + base, t[1] + base]
                } else {
                    [t[0] + base, t[1] + base, t[2] + base]
                }
            }));
        }
    }
    tri.retain(|t| {
        let (a, b, c) = (pts[t[0] as usize], pts[t[1] as usize], pts[t[2] as usize]);
        let x = cross(sub(b, a), sub(c, a));
        dot(x, x) > 1e-18
    });
    if tri.is_empty() || pts.iter().any(|p| !p.iter().all(|x| x.is_finite())) {
        return None;
    }
    let vol: f64 = tri
        .iter()
        .map(|t| {
            dot(
                pts[t[0] as usize],
                cross(pts[t[1] as usize], pts[t[2] as usize]),
            )
        })
        .sum();
    if vol < 0.0 {
        for t in &mut tri {
            t.swap(1, 2);
        }
    }
    Some(Mesh {
        pos: pts
            .iter()
            .map(|q| {
                [
                    (q[0] * FEET) as f32,
                    (q[1] * FEET) as f32,
                    (q[2] * FEET) as f32,
                ]
            })
            .collect(),
        tri,
        ..Default::default()
    })
}

/// Frame of a sketch: its plane, or the plane of its loops.
fn sketch_frame(plane: Option<(V3, V3, V3)>, loops: &[Vec<V3>]) -> Option<Frame> {
    let (o, x, y) = match plane {
        Some(p) => p,
        None => {
            let l = loops.first()?;
            let mut nn = [0.0; 3];
            for i in 0..l.len() {
                nn = add(nn, cross(l[i], l[(i + 1) % l.len()]));
            }
            let nz = norm(nn)?;
            let x = norm(sub(l[1], l[0]))?;
            (l[0], x, cross(nz, x))
        }
    };
    let u = norm(x)?;
    let n = norm(cross(x, y))?;
    let f = Frame {
        o,
        u,
        v: cross(n, u),
        n,
    };
    // the loops must lie in it
    if loops
        .iter()
        .flatten()
        .any(|&p| dot(sub(p, o), n).abs() > 1e-3 * (1.0 + dot(sub(p, o), sub(p, o)).sqrt()))
    {
        return None;
    }
    Some(f)
}

/// Rotation of `p` by `a` radians about the line through `o` along the unit `d`.
fn rotate(p: V3, o: V3, d: V3, a: f64) -> V3 {
    let v = sub(p, o);
    let (c, s) = (a.cos(), a.sin());
    add(
        o,
        add(
            add(mul(v, c), mul(cross(d, v), s)),
            mul(d, dot(d, v) * (1.0 - c)),
        ),
    )
}

/// Vector `v` turned by the rotation taking unit `a` to unit `b`.
fn turn(v: V3, a: V3, b: V3) -> V3 {
    let ax = cross(a, b);
    let s = dot(ax, ax).sqrt();
    let c = dot(a, b);
    if s < 1e-12 {
        return if c > 0.0 { v } else { mul(v, -1.0) };
    }
    rotate(v, [0.0; 3], mul(ax, 1.0 / s), s.atan2(c))
}

fn revolution(sk: &SketchData, a0: f64, a1: f64) -> Option<Mesh> {
    let (mut closed, open) = loops_from(&sk.curves);
    let mut axis = open.iter().find(|c| c.len() == 2).cloned();
    if closed.is_empty() || !open.iter().all(|c| c.len() == 2) {
        // the axis line touches the profile (an edge of the profile along the axis): the
        // axis is the straight curve without which the others close
        let lines: Vec<usize> = (0..sk.curves.len())
            .filter(|&k| sk.curves[k].len() == 2)
            .collect();
        let found = lines.into_iter().find_map(|k| {
            let rest: Vec<Vec<V3>> = sk
                .curves
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != k)
                .map(|(_, c)| c.clone())
                .collect();
            let (c, o) = loops_from(&rest);
            (!c.is_empty() && o.is_empty()).then(|| (c, sk.curves[k].clone()))
        });
        if let Some((c, a)) = found {
            closed = c;
            axis = Some(a);
        }
    }
    if closed.is_empty() {
        return None;
    }
    let axis = axis?;
    let (ao, ad) = (axis[0], norm(sub(axis[1], axis[0]))?);
    let f = sketch_frame(sk.plane, &closed)?;
    let prof = orient(
        closed
            .iter()
            .map(|l| l.iter().map(|&p| f.uv(p)).collect())
            .collect(),
    );
    let span = a1 - a0;
    if !(span.abs() > 1e-4 && span.abs() <= std::f64::consts::TAU + 1e-6) {
        return None;
    }
    let full = span.abs() > std::f64::consts::TAU - 1e-4;
    let n = ((span.abs() / (std::f64::consts::PI / 12.0)).ceil() as usize).clamp(3, 32);
    let at = |i: usize, q: [f64; 2]| {
        rotate(
            f.at(q[0], q[1], 0.0),
            ao,
            ad,
            a0 + span * i as f64 / n as f64,
        )
    };
    let count = if full { n } else { n + 1 };
    let rings: Vec<Vec<Vec<V3>>> = (0..count)
        .map(|i| {
            prof.iter()
                .map(|l| l.iter().map(|&q| at(i, q)).collect())
                .collect()
        })
        .collect();
    let caps = if full {
        [None, None]
    } else {
        let (cp, ct) = cap2d(&prof);
        [
            Some((cp.iter().map(|&q| at(0, q)).collect(), ct.clone())),
            Some((cp.iter().map(|&q| at(n, q)).collect(), ct)),
        ]
    };
    assemble(&rings, full, caps)
}

/// A profile family's loops (its XY plane) set across the start of a sweep path: the
/// profile's X along the horizontal square to the path, its Y up (Revit's default).
/// Direction of a path at its start `p[0]`: its first chord, turned back by half the turn to
/// the next one where the path follows a curve (chords turning by less than 20 degrees).
fn start_tangent(p: &[V3]) -> Option<V3> {
    let s0 = norm(sub(*p.get(1)?, p[0]))?;
    let Some(s1) = p.get(2).and_then(|q| norm(sub(*q, p[1]))) else { return Some(s0) };
    let c = dot(s0, s1);
    if c < 0.94 || c > 1.0 - 1e-12 {
        return Some(s0);
    }
    // the next chord mirrored across the first turns back a whole step: half of it
    let back = sub(mul(s0, 2.0 * c), s1);
    norm(add(s0, back)).or(Some(s0))
}

fn profile_on_path(
    loops: &[Vec<V3>],
    off: [f64; 3],
    flip: bool,
    path: &SketchData,
) -> Option<SketchData> {
    let (pc, po) = loops_from(&path.curves);
    let p = po.first().or(pc.first())?;
    if p.len() < 2 {
        return None;
    }
    // across the path's direction at its start (not its first chord, on an arc)
    profile_at(loops, off, flip, p[0], start_tangent(p)?)
}

/// A profile family's loops placed at `o`, across direction `t` (its x level, its y up),
/// moved by `off` (x, y, angle) and flipped.
fn profile_at(loops: &[Vec<V3>], off: [f64; 3], flip: bool, o: V3, t: V3) -> Option<SketchData> {
    let x = norm(cross([0.0, 0.0, 1.0], t)).or_else(|| norm(cross([0.0, 1.0, 0.0], t)))?;
    let y = cross(t, x);
    let (c, sn) = (off[2].cos(), off[2].sin());
    let curves = loops
        .iter()
        .map(|l| {
            let mut l: Vec<V3> = l
                .iter()
                .map(|q| {
                    let qx = if flip { -q[0] } else { q[0] };
                    let (a, b) = (qx * c - q[1] * sn + off[0], qx * sn + q[1] * c + off[1]);
                    add(o, add(mul(x, a), mul(y, b)))
                })
                .collect();
            l.push(l[0]);
            l
        })
        .collect();
    Some(SketchData {
        user: -1,
        plane: Some((o, x, y)),
        curves,
        exact: Vec::new(),
    })
}

fn sweep(profile: &SketchData, path: &SketchData) -> Option<Mesh> {
    let (closed, _) = loops_from(&profile.curves);
    if closed.is_empty() {
        return None;
    }
    let f = sketch_frame(profile.plane, &closed)?;
    let (pc, po) = loops_from(&path.curves);
    let mut p: Vec<V3> = match (pc.first(), po.first()) {
        (_, Some(o)) if pc.is_empty() && po.len() == 1 => o.clone(),
        (Some(c), _) if po.is_empty() && pc.len() == 1 => {
            let mut c = c.clone();
            c.push(c[0]);
            c
        }
        _ => return None,
    };
    p.dedup_by(|a, b| dot(sub(*a, *b), sub(*a, *b)) < 1e-14);
    if p.len() < 2 || p.len() > 4096 {
        return None;
    }
    let seg: Vec<V3> = p
        .windows(2)
        .map(|w| norm(sub(w[1], w[0])))
        .collect::<Option<_>>()?;
    // where the profile plane meets the path
    let side = |q: V3| dot(sub(q, f.o), f.n);
    let k = (0..seg.len())
        .find(|&k| side(p[k]) * side(p[k + 1]) <= 0.0)
        .or_else(|| {
            (0..seg.len()).min_by(|&a, &b| side(p[a]).abs().total_cmp(&side(p[b]).abs()))
        })?;
    let (sa, sb) = (side(p[k]), side(p[k + 1]));
    let q = if (sa - sb).abs() > 1e-12 {
        add(p[k], mul(sub(p[k + 1], p[k]), sa / (sa - sb)))
    } else {
        p[k]
    };
    if dot(f.n, seg[k]).abs() < 0.9 {
        return None; // the profile is not across the path
    }
    let prof = orient(
        closed
            .iter()
            .map(|l| {
                l.iter()
                    .map(|&x| {
                        let d = sub(x, q);
                        [dot(d, f.u), dot(d, f.v)]
                    })
                    .collect()
            })
            .collect(),
    );
    // profile axes on each segment, carried along by the turns of the path
    let mut ax = vec![(f.u, f.v); seg.len()];
    for j in k + 1..seg.len() {
        ax[j] = (
            turn(ax[j - 1].0, seg[j - 1], seg[j]),
            turn(ax[j - 1].1, seg[j - 1], seg[j]),
        );
    }
    for j in (0..k).rev() {
        ax[j] = (
            turn(ax[j + 1].0, seg[j + 1], seg[j]),
            turn(ax[j + 1].1, seg[j + 1], seg[j]),
        );
    }
    let n = p.len();
    // the ends across the path's direction there (an arc's, not its chord's)
    let rev: Vec<V3> = p.iter().rev().copied().collect();
    let ends = [start_tangent(&p), start_tangent(&rev).map(|t| mul(t, -1.0))];
    let at = |i: usize, c: [f64; 2]| -> V3 {
        let s = if i == 0 { 0 } else { i - 1 };
        let (u, v) = ax[s];
        let x = add(p[i], add(mul(u, c[0]), mul(v, c[1])));
        if i == 0 || i + 1 == n {
            let (Some(t), d) = (ends[usize::from(i != 0)], seg[s]) else { return x };
            let c = dot(d, t);
            return if c > 0.2 { sub(x, mul(d, dot(sub(x, p[i]), t) / c)) } else { x };
        }
        if i > 0 && i + 1 < n {
            // mitre joint: onto the plane halfway between the two segments
            if let Some(t) = norm(add(seg[i - 1], seg[i])) {
                let c = dot(seg[i - 1], t);
                if c > 0.2 {
                    return sub(x, mul(seg[i - 1], dot(sub(x, p[i]), t) / c));
                }
            }
        }
        x
    };
    let rings: Vec<Vec<Vec<V3>>> = (0..n)
        .map(|i| {
            prof.iter()
                .map(|l| l.iter().map(|&c| at(i, c)).collect())
                .collect()
        })
        .collect();
    let (cp, ct) = cap2d(&prof);
    let caps = [
        Some((cp.iter().map(|&c| at(0, c)).collect(), ct.clone())),
        Some((cp.iter().map(|&c| at(n - 1, c)).collect(), ct)),
    ];
    assemble(&rings, false, caps)
}

/// Loop resampled to `n` points evenly along its length.
fn resample(l: &[V3], n: usize) -> Vec<V3> {
    let m = l.len();
    let len: Vec<f64> = (0..m)
        .map(|i| dot(sub(l[(i + 1) % m], l[i]), sub(l[(i + 1) % m], l[i])).sqrt())
        .collect();
    let total: f64 = len.iter().sum();
    let mut out = Vec::with_capacity(n);
    let (mut i, mut acc) = (0usize, 0.0);
    for k in 0..n {
        let t = total * k as f64 / n as f64;
        while i < m - 1 && acc + len[i] < t {
            acc += len[i];
            i += 1;
        }
        let r = if len[i] > 0.0 {
            ((t - acc) / len[i]).clamp(0.0, 1.0)
        } else {
            0.0
        };
        out.push(add(l[i], mul(sub(l[(i + 1) % m], l[i]), r)));
    }
    out
}

/// The corners of a closed loop: its points less the closing one and those on a straight run.
fn corners(l: &[V3]) -> Vec<V3> {
    let mut v: Vec<V3> = l.to_vec();
    v.dedup_by(|a, b| dot(sub(*a, *b), sub(*a, *b)) < 1e-14);
    if v.len() > 1 && dot(sub(v[0], v[v.len() - 1]), sub(v[0], v[v.len() - 1])) < 1e-14 {
        v.pop();
    }
    let m = v.len();
    if m < 3 {
        return v;
    }
    (0..m)
        .filter(|&i| {
            let (p, q, r) = (v[(i + m - 1) % m], v[i], v[(i + 1) % m]);
            match (norm(sub(q, p)), norm(sub(r, q))) {
                (Some(d0), Some(d1)) => dot(d0, d1) < 1.0 - 1e-6,
                _ => false,
            }
        })
        .map(|i| v[i])
        .collect()
}

/// Whether family document `f` and those nested in it have no solid. `empty`: of one document
/// alone.
fn no_solid(f: i64, depth: u32, empty: &dyn Fn(i64) -> bool, nested: &HashMap<i64, Vec<(i64, i64, i64, Trf)>>) -> bool {
    depth < 5 && empty(f) && nested.get(&f).map_or(&[][..], |v| v).iter().all(|n| no_solid(n.2, depth + 1, empty, nested))
}

/// The sides between a convex polygon and a round loop (both turning the same way seen along
/// `f`): each corner holds the part of the round whose tangents it touches, each side of the
/// polygon one point of the round, so that they are smooth. As many points for both.
fn cone(poly: &[V3], round: &[V3], f: &Frame) -> Option<(Vec<V3>, Vec<V3>)> {
    let (p, q): (Vec<[f64; 2]>, Vec<[f64; 2]>) = (poly.iter().map(|&p| f.uv(p)).collect(), round.iter().map(|&p| f.uv(p)).collect());
    let convex = |l: &[[f64; 2]]| {
        let n = l.len();
        (0..n).all(|i| {
            let (a, b, c) = (l[i], l[(i + 1) % n], l[(i + 2) % n]);
            (b[0] - a[0]) * (c[1] - b[1]) - (b[1] - a[1]) * (c[0] - b[0]) > -1e-9
        })
    };
    if !convex(&p) || !convex(&q) {
        return None;
    }
    let n = q.len();
    // the corner that touches the tangent at each point of the round (the first of a side along it)
    let touch = |i: usize| {
        let (a, b) = (q[(i + n - 1) % n], q[(i + 1) % n]);
        let out = |c: &[f64; 2]| (b[1] - a[1]) * c[0] - (b[0] - a[0]) * c[1];
        let k = (0..p.len()).max_by(|&x, &y| out(&p[x]).total_cmp(&out(&p[y])))?;
        let before = (k + p.len() - 1) % p.len();
        Some(if out(&p[k]) - out(&p[before]) < 1e-9 { before } else { k })
    };
    let (mut c, mut r) = (Vec::new(), Vec::new());
    for i in 0..n {
        let (mut k, to) = (touch(i)?, touch((i + 1) % n)?);
        c.push(poly[k]);
        r.push(round[i]);
        while k != to {
            k = (k + 1) % p.len();
            c.push(poly[k]);
            r.push(round[i]);
        }
    }
    (c.len() == n + p.len()).then_some((c, r))
}

fn blend(a: &SketchData, b: &SketchData, first: f64, second: f64) -> Option<Mesh> {
    let (la, _) = loops_from(&a.curves);
    let (lb, _) = loops_from(&b.curves);
    if la.len() != 1 || lb.len() != 1 {
        return None;
    }
    let f = sketch_frame(a.plane, &la)?;
    let fb = sketch_frame(b.plane, &lb)?;
    if dot(f.n, fb.n).abs() < 0.999 {
        return None;
    }
    let ccw = |l: &Vec<V3>| -> Vec<V3> {
        let mut l = l.clone();
        if area2(&l.iter().map(|&p| f.uv(p)).collect::<Vec<_>>()) < 0.0 {
            l.reverse();
        }
        l
    };
    // two polygons of as many corners: corner to corner (flat sides), else both resampled
    let (ca, cb) = (corners(&ccw(&la[0])), corners(&ccw(&lb[0])));
    // a polygon and a round
    let few = |c: &[V3]| (3..=8).contains(&c.len());
    if few(&ca) != few(&cb) && ca.len().max(cb.len()) > 12 {
        let up = |l: &[V3], d: f64| l.iter().map(|&p| add(p, mul(f.n, d))).collect::<Vec<V3>>();
        let (pa, pb) = (up(&ca, first), up(&cb, second));
        let pairs = if few(&ca) { cone(&pa, &pb, &f) } else { cone(&pb, &pa, &f).map(|(c, q)| (q, c)) };
        if let Some((ra, rb)) = pairs {
            let cap = |l: &[V3]| {
                let uv: Vec<[f64; 2]> = l.iter().map(|&p| f.uv(p)).collect();
                let w = dot(sub(l[0], f.o), f.n);
                let (cp, ct) = cap2d(&[uv]);
                (cp.iter().map(|c| f.at(c[0], c[1], w)).collect::<Vec<V3>>(), ct)
            };
            let caps = [Some(cap(&pa)), Some(cap(&pb))];
            return assemble(&[vec![ra], vec![rb]], false, caps);
        }
    }
    let (ra, rb0) = if ca.len() == cb.len() && (3..=96).contains(&ca.len()) {
        (ca, cb)
    } else {
        let n = la[0].len().max(lb[0].len()).clamp(12, 96);
        (resample(&ccw(&la[0]), n), resample(&ccw(&lb[0]), n))
    };
    let n = ra.len();
    let ra: Vec<V3> = ra.into_iter().map(|p| add(p, mul(f.n, first))).collect();
    let rb0: Vec<V3> = rb0.into_iter().map(|p| add(p, mul(f.n, second))).collect();
    // start of the second loop: the rotation closest to the first loop
    let ua: Vec<[f64; 2]> = ra.iter().map(|&p| f.uv(p)).collect();
    let ub: Vec<[f64; 2]> = rb0.iter().map(|&p| f.uv(p)).collect();
    let cost = |k: usize| {
        (0..n)
            .map(|j| {
                let (p, q) = (ua[j], ub[(j + k) % n]);
                (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)
            })
            .sum::<f64>()
    };
    let k = (0..n).min_by(|&x, &y| cost(x).total_cmp(&cost(y)))?;
    let rb: Vec<V3> = (0..n).map(|j| rb0[(j + k) % n]).collect();
    let cap = |l: &[V3]| {
        let uv: Vec<[f64; 2]> = l.iter().map(|&p| f.uv(p)).collect();
        let w = dot(sub(l[0], f.o), f.n);
        let (cp, ct) = cap2d(&[uv]);
        (
            cp.iter().map(|c| f.at(c[0], c[1], w)).collect::<Vec<V3>>(),
            ct,
        )
    };
    let (c0, c1) = (cap(&ra), cap(&rb));
    assemble(&[vec![ra], vec![rb]], false, [Some(c0), Some(c1)])
}

// ------------------------------------------------------------------ transforms

/// Affine transform: `p' = M·p + or`, the columns of M being the images of X, Y, Z.
#[derive(Clone, Copy, Debug)]
pub struct Trf {
    m: [f64; 9],
    or: V3,
}

impl Trf {
    /// Rotation-scale part (columns: images of x, y, z) and origin.
    pub(crate) fn new(m: [f64; 9], or: V3) -> Trf {
        Trf { m, or }
    }
    /// `self` applied after `inner`.
    pub(crate) fn after(&self, inner: &Trf) -> Trf {
        let (x, y, z) = (self.lin(inner.lin([1.0, 0.0, 0.0])), self.lin(inner.lin([0.0, 1.0, 0.0])), self.lin(inner.lin([0.0, 0.0, 1.0])));
        let m = [x[0], x[1], x[2], y[0], y[1], y[2], z[0], z[1], z[2]];
        Trf { m, or: self.apply(inner.apply([0.0; 3])) }
    }
    /// A stored placement (`m_3x3`, `m_or`): the matrix is stored row by row (the image of x
    /// is its first column), as Revit's `GetTransform` gives it.
    pub(crate) fn from(o: &Obj) -> Option<Trf> {
        let m = o.fs("m_3x3")?;
        let or = v3(o.fs("m_or"))?;
        (m.len() == 9 && m.iter().all(|x| x.is_finite())).then(|| Trf {
            m: [m[0], m[3], m[6], m[1], m[4], m[7], m[2], m[5], m[8]],
            or,
        })
    }
    pub(crate) fn apply(&self, p: V3) -> V3 {
        let m = &self.m;
        [
            m[0] * p[0] + m[3] * p[1] + m[6] * p[2] + self.or[0],
            m[1] * p[0] + m[4] * p[1] + m[7] * p[2] + self.or[1],
            m[2] * p[0] + m[5] * p[1] + m[8] * p[2] + self.or[2],
        ]
    }
    pub(crate) fn lin(&self, p: V3) -> V3 {
        let m = &self.m;
        [
            m[0] * p[0] + m[3] * p[1] + m[6] * p[2],
            m[1] * p[0] + m[4] * p[1] + m[7] * p[2],
            m[2] * p[0] + m[5] * p[1] + m[8] * p[2],
        ]
    }
    /// Rotation part made of 0 and ±1 only (axis permutations and flips).
    fn axis_aligned(&self) -> bool {
        self.m
            .iter()
            .all(|x| x.abs() < 1e-6 || (x.abs() - 1.0).abs() < 1e-6)
    }
    fn det(&self) -> f64 {
        let m = &self.m;
        dot(
            [m[0], m[1], m[2]],
            cross([m[3], m[4], m[5]], [m[6], m[7], m[8]]),
        )
    }
}

// ------------------------------------------------------------------ stored BRep

/// Mesh (metres) of the boundary representation an element stores (`Geometry`:
/// `Face` → `EdgeLoop` ring of `Edge`s, each edge holding its end points in the face's
/// surface parameters, per side): the planar faces, triangulated in their plane.
/// Non-planar faces are left out.
pub(crate) fn stored_brep(s: &Schema, tr: &Tree) -> Option<Mesh> {
    brep_faces(s, tr, &mut (0..tr.objs.len()))
}

/// [`stored_brep`] of the faces of one `Geometry` object (tree index `g`).
fn brep_of(s: &Schema, tr: &Tree, g: usize) -> Option<Mesh> {
    brep_faces(s, tr, &mut tr.objs.get(g)?.ptrs("m_pFaces").into_iter())
}

fn brep_faces(s: &Schema, tr: &Tree, faces: &mut dyn Iterator<Item = usize>) -> Option<Mesh> {
    let lid: HashMap<usize, u32> = tr.local.iter().map(|(&l, &i)| (i, l)).collect();
    let by_local = |l: u32| tr.local.get(&l).and_then(|&i| tr.objs.get(i));
    let rref = |o: &Obj, k: &str| match o.get(k) {
        Some(G::R(v)) => Some(*v),
        _ => None,
    };
    let ints = |o: &Obj, k: &str| match o.get(k) {
        Some(G::Is(v)) => v.clone(),
        _ => vec![],
    };
    let mut m = Mesh::default();
    for fi in faces {
        let Some(f) = tr.objs.get(fi) else { continue };
        if s.name(f.tag) != "Face" {
            continue;
        }
        let Some(fl) = lid.get(&fi).copied() else {
            continue;
        };
        let Some(sf) = f.ptr("m_pSurf").and_then(|k| tr.objs.get(k)) else {
            continue;
        };
        if s.name(sf.tag) != "Plane" {
            continue;
        }
        let (Some(o), Some(x), Some(y)) = (
            v3(sf.fs("m_origin")),
            v3(sf.fs("m_xVec")),
            v3(sf.fs("m_yVec")),
        ) else {
            continue;
        };
        let mut loops: Vec<Vec<[f64; 2]>> = Vec::new();
        let mut lp = f.ptr("m_pFirstLoop");
        let mut nl = 0;
        while let Some(li) = lp {
            nl += 1;
            if nl > 256 {
                break;
            }
            let Some(l) = tr.objs.get(li) else { break };
            lp = l.ptr("m_nextLoop");
            let Some(ll) = lid.get(&li).copied() else {
                continue;
            };
            let mut ring: Vec<[f64; 2]> = Vec::new();
            let mut e = rref(l, "m_next");
            let mut n = 0;
            while let Some(el) = e {
                if el == ll || n > 4096 {
                    break;
                }
                n += 1;
                let Some(ed) = by_local(el) else { break };
                if s.name(ed.tag) != "Edge" {
                    break;
                }
                let side = ints(ed, "m_pFace")
                    .iter()
                    .position(|&v| v == fl as i64)
                    .unwrap_or(0);
                let ends = ed.list("m_firstAndLastEdgePnts");
                let uv = |p: &Obj| {
                    p.fs("uv")
                        .filter(|u| u.len() >= 2 * side + 2)
                        .map(|u| [u[2 * side], u[2 * side + 1]])
                };
                if let Some(a) = ends.first().and_then(uv) {
                    ring.push(a);
                }
                for p in ed.list("m_interiorEdgePnts") {
                    if let Some(a) = uv(p) {
                        ring.push(a);
                    }
                }
                e = ints(ed, "m_next").get(side).map(|&v| v as u32);
            }
            ring.dedup_by(|a, b| (a[0] - b[0]).abs() < 1e-9 && (a[1] - b[1]).abs() < 1e-9);
            if ring.len() >= 3 && ring.iter().all(|p| p[0].is_finite() && p[1].is_finite()) {
                loops.push(ring);
            }
        }
        if loops.is_empty() {
            continue;
        }
        let (pts, tri) = cap2d(&orient(loops));
        let base = m.pos.len() as u32;
        for p in &pts {
            let q = add(o, add(mul(x, p[0]), mul(y, p[1])));
            m.pos.push([
                (q[0] * FEET) as f32,
                (q[1] * FEET) as f32,
                (q[2] * FEET) as f32,
            ]);
        }
        m.tri
            .extend(tri.iter().map(|t| [t[0] + base, t[1] + base, t[2] + base]));
    }
    (!m.tri.is_empty()).then_some(m)
}

// ------------------------------------------------------------------ collection

struct Wall {
    id: i64,
    o: V3,
    d: V3,
    /// Location line parameters (along `d` from `o`).
    ends: (f64, f64),
    /// Edited elevation profile (none: a rectangle between the bottom and top faces).
    loops: Vec<Vec<V3>>,
    planes: Vec<(V3, V3, V3, [f64; 4])>,
    cutters: Vec<i64>,
    #[allow(dead_code)]
    curtain: bool,
}

struct Slab {
    id: i64,
    loops: Vec<Vec<V3>>,
    range: Option<(f64, f64)>,
    planes: Vec<(V3, V3, V3, [f64; 4])>,
}

/// `m_famElemVisibility.m_flags` of a family form (-1: none)
fn vis_flags(tr: &Tree) -> i64 {
    tr.root
        .obj("m_famElemVisibility")
        .and_then(|o| o.int("m_flags"))
        .unwrap_or(-1)
}

/// A family form not part of the loaded family: hidden by its `Visible` parameter
/// (-1006205 = 0 for the type stored), or the sample host of a hosted family template
/// (the extrusion that the family's voids cut in the family editor).
/// Whether a family document's form shows: its "Visible" value and the family parameter
/// driving it (-1: none). None: never (the sample host of a hosted family's template).
fn family_shown(tr: &Tree, s: &Schema) -> Option<(bool, i64)> {
    if tr.objs.iter().any(|o| s.name(o.tag) == "AddGeomToHostInFamEnvGStep") {
        return None;
    }
    let hidden = tr
        .root
        .ptr("m_pParamValueSetInt")
        .and_then(|i| tr.objs.get(i))
        .is_some_and(|set| {
            set.list("m_paramSet")
                .iter()
                .any(|p| p.int("m_paramId") == Some(-1006205) && p.int("m_value") == Some(0))
        });
    let param = tr
        .objs
        .iter()
        .filter(|o| s.name(o.tag) == "FamilyParametrizedElemParamsCell")
        .flat_map(|o| o.list("m_paramDrivenData").iter())
        .find(|d| d.int("m_elemPropId") == Some(-1006205))
        .and_then(|d| d.int("m_famParamId"))
        .unwrap_or(-1);
    Some((!hidden, param))
}

/// The parameters of a nested family type or instance that its host family's drive: (host, its
/// own).
fn driven_of(tr: &Tree, s: &Schema) -> Vec<(i64, i64)> {
    tr.objs
        .iter()
        .filter(|o| s.name(o.tag) == "FamilyParametrizedElemParamsCell")
        .flat_map(|o| o.list("m_paramDrivenData").iter())
        .filter_map(|d| Some((d.int("m_famParamId")?, d.int("m_elemPropId")?)))
        .collect()
}

/// The elements of an `ElementIdIndexPairSet` that `o` points to.
fn pair_ids(tr: &Tree, o: &Obj, field: &str) -> Vec<i64> {
    let set = o.ptr(field).and_then(|i| tr.objs.get(i));
    set.map_or(&[][..], |x| x.list("m_data")).iter().filter_map(|d| d.int("m_elementId")).collect()
}

/// Where a family type puts the reference planes of its document: by plane, its axis, its
/// position in the document and in the type (feet).
type Moves = HashMap<i64, (usize, f64, f64)>;

/// A family's solids at a type's sizes: the stretch of all its planes, and where one map cannot
/// hold (planes that cross in the type, or part from one place) those planes, each sketch then
/// following the ones it is aligned to.
#[derive(Default)]
struct Fitted {
    all: Option<Stretch>,
    split: Option<Moves>,
}

/// An elbow's arc at the angle of a type: what follows it (a leg, a flange) goes with its end.
struct Turn {
    /// Its end: the point, the direction it leaves by, the way out of the arc; in the document,
    /// in the type.
    doc: [V3; 3],
    new: [V3; 3],
    /// Along that direction, from the end: the document's position, the type's.
    along: Vec<(f64, f64)>,
}

impl Turn {
    /// How far past the arc's end `p` is, on the line it leaves by.
    fn past(&self, p: V3) -> Option<f64> {
        let d = sub(p, self.doc[0]);
        let s = dot(d, self.doc[1]);
        let off = sub(d, mul(self.doc[1], s));
        (s > -1e-6 && dot(off, off) < 1e-12).then_some(s)
    }

    /// A line past the end, where the type has it.
    fn line(&self, a: V3, b: V3) -> Option<Vec<V3>> {
        let k = Stretch([self.along.clone(), Vec::new(), Vec::new()]);
        let at = |p: V3| Some(add(self.new[0], mul(self.new[1], k.map(0, self.past(p)?))));
        Some(vec![at(a)?, at(b)?])
    }
}

/// A dimension between reference planes of a family document.
struct PlaneDim {
    planes: Vec<i64>,
    /// The parameter that labels it.
    label: Option<i64>,
    /// Its spaces kept equal.
    equal: bool,
    /// Its length locked.
    locked: bool,
}

struct Form {
    id: i64,
    fam: i64,
    /// its subcategory in its family (`m_categoryId`, -1: the family's category)
    cat: i64,
    mat: Mat,
    /// A void: it cuts the family's solids.
    void: bool,
    vis: i64,
    sketch: i64,
    loops: Vec<Vec<V3>>,
    /// Those of its loops that are circles: centre, normal, from the centre to the first arc's
    /// start.
    circles: Vec<(V3, V3, V3)>,
    start: f64,
    end: f64,
}

/// The circles among an extrusion's loops (each two arcs): centre, normal, first arc's start.
fn circles_of(tr: &Tree, s: &Schema) -> Vec<(V3, V3, V3)> {
    let mut out = Vec::new();
    for l in tr.objs.iter().filter(|o| s.name(o.tag) == "CurveLoop") {
        let arcs: Vec<Exact> = l.ptrs("m_curves").iter().filter_map(|&i| Exact::of(tr.objs.get(i)?, s)).collect();
        let Some(&Exact::Arc { c, x, y, r, t0, .. }) = arcs.first() else { continue };
        let mut whole = 0.0;
        let same = arcs.iter().all(|a| match a {
            Exact::Arc { c: c2, r: r2, t0, t1, .. } => {
                whole += (t1 - t0).abs();
                (r2 - r).abs() < 1e-9 && dot(sub(*c2, c), sub(*c2, c)) < 1e-12
            }
            _ => false,
        });
        if same && (whole - std::f64::consts::TAU).abs() < 1e-6 {
            out.push((c, cross(x, y), mul(add(mul(x, t0.cos()), mul(y, t0.sin())), r)));
        }
    }
    out
}

/// The other family solids: their sketches are read from the sketch elements (`m_userId`).
enum Kind {
    /// Profile sketch revolved about the line of the sketch not in a closed loop.
    Revolution { sketch: i64, a0: f64, a1: f64 },
    /// Profile sketch swept along the path sketch.
    Sweep {
        profile: i64,
        path: i64,
        sym: i64,
        off: [f64; 3],
        flip: bool,
    },
    /// Two sketches of one form, offset along their normal, joined by ruled faces.
    Blend { first: f64, second: f64 },
    /// Two profiles at the ends of a path joined by ruled faces: each a sketch or a profile
    /// family (sketch, profile type, offset x y angle, flipped).
    SweptBlend { path: i64, ends: [(i64, i64, [f64; 3], bool); 2] },
}

struct Form2 {
    id: i64,
    fam: i64,
    cat: i64,
    mat: Mat,
    void: bool,
    vis: i64,
    kind: Kind,
}

/// A sketch: its plane and its curves (feet).
struct SketchData {
    user: i64,
    plane: Option<(V3, V3, V3)>,
    curves: Vec<Vec<V3>>,
    /// A sweep path's curves as defined (to rebuild it for other sizes), when all are known.
    exact: Vec<Exact>,
}

/// A path curve as defined: a line (its ends), an arc (centre, axes, radius, angles).
#[derive(Debug, Clone, Copy)]
enum Exact {
    Line(V3, V3),
    Arc { c: V3, x: V3, y: V3, r: f64, t0: f64, t1: f64 },
}

impl Exact {
    fn of(c: &Obj, s: &Schema) -> Option<Exact> {
        let ep = c.fs("m_endParams")?;
        let (t0, t1) = (*ep.first()?, *ep.get(1)?);
        match s.name(c.tag) {
            "GLine" => {
                let (o, d) = (v3(c.fs("m_origin"))?, v3(c.fs("m_dirVec"))?);
                Some(Exact::Line(add(o, mul(d, t0)), add(o, mul(d, t1))))
            }
            "GArc" => {
                let r = match c.get("m_radius") {
                    Some(G::F(r)) => *r,
                    _ => return None,
                };
                let span = if t1 == t0 { std::f64::consts::TAU } else { t1 - t0 };
                Some(Exact::Arc { c: v3(c.fs("m_center"))?, x: v3(c.fs("m_xVec"))?, y: v3(c.fs("m_yVec"))?, r, t0, t1: t0 + span })
            }
            _ => None,
        }
    }

    /// The curve moved by `st`: a line by its ends, an arc by its centre and ends (it keeps
    /// its plane and angle, its radius from the centre to its ends); as points, fine.
    /// `angle`: an arc's angle for its own (one an angle parameter drives), if it changes:
    /// it then keeps its start, its radius from the centre to it, unless `radius` gives it (of
    /// an arc's centre and radius).
    fn stretched(&self, st: &Stretch, angle: &dyn Fn(f64) -> Option<f64>, radius: &dyn Fn(V3, f64) -> Option<f64>) -> Vec<V3> {
        match *self {
            Exact::Line(a, b) => vec![st.apply(a), st.apply(b)],
            Exact::Arc { c, x, y, r, t0, t1 } => {
                let at = |t: f64| add(c, add(mul(x, r * t.cos()), mul(y, r * t.sin())));
                let (c2, mut a2, b2) = (st.apply(c), st.apply(at(t0)), st.apply(at(t1)));
                let len = |v: V3| dot(v, v).sqrt();
                let turned = angle((t1 - t0).abs()).filter(|a| *a > 1e-6 && *a <= std::f64::consts::TAU + 1e-9);
                if let (Some(_), Some(r2)) = (turned, radius(c, r)) {
                    a2 = add(c2, mul(sub(at(t0), c), r2 / r));
                }
                let r2 = match turned {
                    Some(_) => len(sub(a2, c2)),
                    None => 0.5 * (len(sub(a2, c2)) + len(sub(b2, c2))),
                };
                let Some(u) = norm(sub(a2, c2)) else { return vec![a2, b2] };
                let v = cross(cross(x, y), u);
                let span = turned.map_or(t1 - t0, |a| a.copysign(t1 - t0));
                let n = ((span.abs() / (std::f64::consts::PI / 72.0)).ceil() as usize).clamp(2, 288);
                (0..=n)
                    .map(|i| {
                        let t = span * i as f64 / n as f64;
                        add(c2, add(mul(u, r2 * t.cos()), mul(v, r2 * t.sin())))
                    })
                    .collect()
            }
        }
    }
}

/// Collects the data of the elements with a rebuilt shape, partition by partition.
#[derive(Default)]
pub struct Shapes {
    walls: Vec<Wall>,
    slabs: Vec<Slab>,
    forms: Vec<Form>,
    sketch_planes: HashMap<i64, (V3, V3, V3)>,
    sketches: HashMap<i64, SketchData>,
    forms2: Vec<Form2>,
    /// project or nested `Family` element → content document GUID (`m_oFamDoc`)
    fam_guid: HashMap<i64, [u8; 16]>,
    /// content document GUID → id of its root element (the `m_famId` of its elements)
    content: HashMap<[u8; 16], i64>,
    /// project `Family` element → ids of its family document's elements (`m_big2SmallMap2`)
    fam_small: HashMap<i64, Vec<i64>>,
    /// instance id → (symbol id, own family doc id if nested, transform)
    instances: Vec<(i64, i64, i64, Trf)>,
    /// Flexible ducts and pipes: id, points along the axis, radius.
    flex: Vec<(i64, Vec<V3>, f64)>,
    insulations: Vec<Insulation>,
    /// What each connector (element, index) of ducts, pipes, their fittings and insulation is
    /// joined to.
    joints: HashMap<(i64, i64), Vec<(i64, i64)>>,
    /// The connectors of each family document (by root).
    fam_connectors: HashMap<i64, Vec<FamConnector>>,
    /// How far each takeoff goes past its connector to the main (feet).
    takeoffs: HashMap<i64, f64>,
    /// Sweep along arcs made of straight pieces → the most each turns.
    segmented: HashMap<i64, f64>,
    /// Insulation type -> its material.
    insulation_mats: HashMap<i64, i64>,
    /// symbol id → (m_famId, m_familyId)
    symbols: HashMap<i64, (i64, i64)>,
    /// material element -> its colour; element -> its family parameter element values
    mat_colors: HashMap<i64, Paint>,
    /// material element -> its surface pattern, that one's colour
    mat_patterned: HashMap<i64, (i64, [u8; 3])>,
    /// Transparent materials with a surface pattern.
    mat_clear: crate::det::HashSet<i64>,
    mat_cut: crate::det::HashSet<i64>,
    mat_cut_solid: HashMap<i64, [u8; 3]>,
    /// family parameter -> its name
    param_names: HashMap<i64, String>,
    elem_values: HashMap<i64, HashMap<i64, i64>>,
    /// Type width and height (feet) of the family symbols that have them (doors, windows).
    sym_size: HashMap<i64, (f64, f64)>,
    /// The linear arrays of each family document (by root) whose step is kept when their count
    /// changes: the parameter that counts them, how many the document holds, their groups in
    /// order.
    arrays: HashMap<i64, Vec<(i64, i64, Vec<i64>)>>,
    /// A form's group (an array repeats groups).
    group_of: HashMap<i64, i64>,
    /// What a family's elements are aligned to (locked), both ways: a sketch's curves and a form's
    /// ends to reference planes.
    aligned: HashMap<i64, Vec<i64>>,
    /// The curve elements of a sketch or path, a path's curve -> the sketch's curve it was picked
    /// on, a sketch -> its sketch plane, that -> the plane it lies on.
    sketch_curves: HashMap<i64, Vec<i64>>,
    curve_src: HashMap<i64, i64>,
    /// Lines whose length a parameter labels: that parameter.
    labelled_lines: HashMap<i64, i64>,
    /// Arcs of sketches whose radius a parameter labels: that parameter, its value there.
    labelled_arcs: HashMap<i64, (i64, f64)>,
    sketch_plane_id: HashMap<i64, i64>,
    plane_host: HashMap<i64, i64>,
    /// The reference planes of each family document (by root): id, kind (`m_refName`: 0-8
    /// left, centre, right, front, centre, back, bottom, centre, top), origin, normal (feet).
    ref_planes: HashMap<i64, Vec<(i64, i64, V3, V3)>>,
    /// The reference faces of each family type as Revit regenerated them for its sizes
    /// (`m_refFaces`): first its left … top references (kinds 0-8: such a plane, else its
    /// extents), then its other reference planes by id (origin, normal, feet).
    sym_faces: HashMap<i64, Vec<Option<(V3, V3)>>>,
    /// The dimensions between reference planes of each family document (by root).
    plane_dims: HashMap<i64, Vec<PlaneDim>>,
    /// The extrusions that stand for the host in the documents of face-based families: never
    /// part of the family.
    sample_hosts: crate::det::HashSet<i64>,
    /// The levels of family documents (a dimension may hold to one): the height.
    fam_levels: HashMap<i64, f64>,
    /// The formulas of each family type's parameters, the size tables of each family.
    formulas: HashMap<i64, Vec<(i64, Expr)>>,
    size_tables: HashMap<i64, std::collections::HashMap<String, Table>>,
    /// The type a nested instance takes in a type of its host, where the file has none of those
    /// sizes: (host type, instance) -> a type made for it (a negative id).
    nested_type: HashMap<(i64, i64), i64>,
    /// Flipped instances having their own type (sizes of their own): its faces are flipped
    /// with it (the signs of the family axes).
    inst_signs: HashMap<i64, [f64; 3]>,
    /// Length values of each family type's parameters (feet).
    sym_lengths: HashMap<i64, HashMap<i64, f64>>,
    /// A nested family type's or instance's parameters driven by its host family's: (host, its
    /// own).
    sym_driven: HashMap<i64, Vec<(i64, i64)>>,
    /// Integer values (yes/no…) of each family type's parameters.
    sym_ints: HashMap<i64, HashMap<i64, i64>>,
    /// The angles of each family document that a parameter labels: (parameter, value).
    labelled_angles: HashMap<i64, Vec<(i64, f64)>>,
    /// The radius and diameter dimensions of family documents a parameter labels: (parameter,
    /// value, the circle's centre, its radius)
    labelled_radii: HashMap<i64, Vec<(i64, f64, V3, f64)>>,
    /// Family forms whose visibility a family parameter drives: (shown by default, parameter).
    form_shown: HashMap<i64, (bool, i64)>,
    /// Meshes of the boundary representations stored by stairs, landings, parts and roofs.
    breps: Vec<(i64, Mesh)>,
    /// Rebar: id, bar type, bars (centre lines, feet).
    rebar: Vec<(i64, i64, Vec<Vec<V3>>)>,
    /// Bars of rebar systems: (system id, layer, index) → (bar type, centre line).
    system_bars: HashMap<(i64, i64, i64), (i64, Vec<Vec<V3>>)>,
    /// Rebar sets with no cached centre lines (older files): id, bar type, bar count, spacing (feet).
    rebar_sets: Vec<(i64, i64, i64, f64)>,
    /// The same for the bar sets of rebar systems: (system id, layer, index) → (bar type, count, spacing).
    system_sets: HashMap<(i64, i64, i64), (i64, i64, f64)>,
    /// Filled regions of family documents: id, family document, sketch.
    regions: Vec<(i64, i64, i64)>,
    /// Stair stringers and carriages rebuilt from their path curves: id, mesh (metres).
    stringers: Vec<(i64, Mesh)>,
    /// Bars in systems: id, system id, layer, index.
    bars_in_system: Vec<(i64, i64, i64, i64)>,
    /// Wall footing segments: id, profile loop and straight path (feet).
    footings: Vec<(i64, Vec<V3>, Vec<V3>)>,
    /// Isolated footing types: the outline (feet, family frame) of a rectangular footing.
    footing_outline: HashMap<i64, (V3, V3)>,
    /// Instances' own stored geometry (masses, in-place copies), by instance id.
    own_geom: Vec<(i64, Mesh)>,
    /// Bar diameters (feet) by bar type.
    bar_diam: HashMap<i64, f64>,
    /// Stair runs and landings: id, id of their stairs.
    stair_parts: Vec<(i64, i64)>,
    /// Curved walls: id, location curve points (feet), half thickness, reference planes.
    /// Rails (top rails, handrails): id, `Path3d` id of their top line.
    rails: Vec<(i64, i64)>,
    /// Railings: id, path sketch id, ids of their continuous rails.
    railings: Vec<(i64, i64, Vec<i64>)>,
    curved_walls: Vec<(i64, Vec<V3>, f64, Vec<(V3, V3, V3, [f64; 4])>)>,
    mep: Vec<Mep>,
    /// curve-driven instance (beam, brace) → its location line (start, end), feet
    framing: Vec<(i64, V3, V3)>,
    /// curtain mullions and panels → their placement, for a box in their own axes
    curtain: Vec<(i64, Trf)>,
    /// System mullion types (one per mullion): centre line (feet, symbol frame), depth
    /// direction, widths on either side of the line and depth (feet), rectangular or round.
    mullion_syms: HashMap<i64, MullionSym>,
    /// Profile family symbols: their profile loops (feet, profile family XY plane).
    sym_profile: HashMap<i64, Vec<Vec<V3>>>,
}

/// A system mullion type: its centre line and section.
#[derive(Clone)]
struct MullionSym {
    line: Vec<V3>,
    depth_dir: V3,
    w1: f64,
    w2: f64,
    depth: f64,
    offset: f64,
    round: bool,
}

/// A straight pipe, duct, cable tray or conduit: a section swept along its centre line.
struct Mep {
    id: i64,
    a: V3,
    b: V3,
    /// Width (or diameter) and height, feet.
    w: f64,
    h: f64,
    /// Direction of the height.
    up: V3,
    round: bool,
}

/// The insulation of a duct, a pipe or a fitting, or a duct's lining.
struct Insulation {
    id: i64,
    /// The type.
    ty: i64,
    /// Its thickness (feet), negative inside its host (a lining).
    grow: f64,
    /// From its first end to its second one (feet): its stored curve stays where its host was
    /// when it was made, not turned.
    chord: V3,
}

fn planes_of(tr: &Tree, field: &str) -> Vec<(V3, V3, V3, [f64; 4])> {
    tr.root
        .ptrs(field)
        .iter()
        .filter_map(|&i| tr.objs.get(i))
        .filter_map(|f| f.ptr("m_pSurf").and_then(|i| tr.objs.get(i)))
        .filter_map(|p| {
            let env = p
                .obj("m_Envelope")
                .and_then(|e| e.fs("m_corners"))
                .unwrap_or(&[]);
            let env: [f64; 4] = if env.len() == 4 {
                env.try_into().unwrap()
            } else {
                [f64::NAN; 4]
            };
            Some((
                v3(p.fs("m_origin"))?,
                v3(p.fs("m_xVec"))?,
                v3(p.fs("m_yVec"))?,
                env,
            ))
        })
        .collect()
}

fn helper_loops(tr: &Tree, s: &Schema, helper: &str) -> Vec<Vec<V3>> {
    let Some(h) = tr.objs.iter().find(|o| s.name(o.tag).ends_with(helper)) else {
        return vec![];
    };
    h.ptrs("m_pCurveLoops")
        .iter()
        .filter_map(|&i| tr.objs.get(i))
        .map(|lp| loop_points(lp, tr, s))
        .filter(|l| l.len() >= 3)
        .collect()
}

/// Pipe or duct solid: its section (a circle of 16 sides, or a rectangle) along the centre line.
fn mep(m: &Mep) -> Option<Mesh> {
    let d = sub(m.b, m.a);
    let len = dot(d, d).sqrt();
    let n = norm(d)?;
    if len < 1e-4 {
        return None;
    }
    // height direction square to the line
    let up = norm(sub(
        m.up,
        [
            n[0] * dot(m.up, n),
            n[1] * dot(m.up, n),
            n[2] * dot(m.up, n),
        ],
    ))
    .or_else(|| {
        norm(cross(
            n,
            if n[2].abs() < 0.9 {
                [0.0, 0.0, 1.0]
            } else {
                [1.0, 0.0, 0.0]
            },
        ))
    })?;
    let side = norm(cross(up, n))?;
    let f = Frame {
        o: m.a,
        u: side,
        v: up,
        n,
    };
    let sec: Vec<[f64; 2]> = if m.round {
        (0..16)
            .map(|k| {
                let a = k as f64 * std::f64::consts::TAU / 16.0;
                [m.w * 0.5 * a.cos(), m.w * 0.5 * a.sin()]
            })
            .collect()
    } else {
        let (a, b) = (m.w * 0.5, m.h * 0.5);
        vec![[-a, -b], [a, -b], [a, b], [-a, b]]
    };
    let out = solid(&f, &[sec], &[], 0.0, len, None);
    (!out.tri.is_empty()).then_some(out)
}

/// A connector of a family document.
struct FamConnector {
    index: i64,
    /// The form it sits on.
    form: i64,
    /// A rectangular one: the direction of its width, its width and height (the parameter that
    /// gives each, the document's value).
    rect: Option<(V3, [(Option<i64>, f64); 2])>,
    /// The parameter that gives the radius of a round one.
    radius: Option<i64>,
    /// Its direction out of the family.
    out: V3,
}

/// A connector of a fitting: where it is, its direction out of the fitting (none: not known), the
/// points of the form it sits on (none: on no form), that form's id.
struct Seat {
    at: V3,
    out: Option<V3>,
    pts: Vec<V3>,
    form: i64,
    /// A rectangular one: the direction of its width, its width and height.
    rect: Option<(V3, f64, f64)>,
    /// The radius of a round one.
    radius: Option<f64>,
    /// How far the fitting goes straight from it before it turns.
    lead: f64,
    /// The most each piece turns of an elbow made of straight ones.
    segment: Option<f64>,
    /// How far the fitting goes past it: a takeoff, into its main.
    past: f64,
    /// It sits on a nested family (a flange).
    nested: bool,
}

impl Seat {
    /// What the insulation starts from there, across `n`: the connector's own section (a flange
    /// round it is not insulated), else its form's.
    fn section(&self, n: V3, grow: f64) -> Option<(Vec<V3>, Option<(V3, f64)>)> {
        let Some((u, w, h)) = self.rect else {
            let Some(r) = self.radius else { return grown_section(&self.pts, self.at, n, grow) };
            let u = norm(cross(n, if n[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [1.0, 0.0, 0.0] }))?;
            return Some((ring(self.at, u, cross(n, u), r + grow), Some((self.at, r + grow))));
        };
        let u = norm(sub(u, mul(n, dot(u, n))))?;
        let (u, v) = (mul(u, w * 0.5 + grow), mul(cross(n, u), h * 0.5 + grow));
        Some(([(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)].map(|(a, b)| add(self.at, add(mul(u, a), mul(v, b)))).to_vec(), None))
    }
}

/// The outline (convex) of `pts` in the plane through `o` across `n`, grown by `grow`, and its
/// centre and radius when it is round (a pipe's: the circle round it).
fn grown_section(pts: &[V3], o: V3, n: V3, grow: f64) -> Option<(Vec<V3>, Option<(V3, f64)>)> {
    let u = norm(cross(n, if n[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [1.0, 0.0, 0.0] }))?;
    let v = cross(n, u);
    let at = |q: [f64; 2]| add(o, add(mul(u, q[0]), mul(v, q[1])));
    let mut p: Vec<[f64; 2]> = pts.iter().map(|&q| sub(q, o)).filter(|&d| dot(d, n).abs() < 3e-3).map(|d| [dot(d, u), dot(d, v)]).collect();
    p.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    p.dedup_by(|a, b| (a[0] - b[0]).abs() < 1e-4 && (a[1] - b[1]).abs() < 1e-4);
    // its convex hull, counter-clockwise, without the points along its sides
    let half = |it: &mut dyn Iterator<Item = [f64; 2]>| {
        let mut h: Vec<[f64; 2]> = Vec::new();
        for q in it {
            while let [.., a, b] = h[..] {
                let (d, e) = ([b[0] - a[0], b[1] - a[1]], [q[0] - b[0], q[1] - b[1]]);
                if d[0] * e[1] - d[1] * e[0] > 1e-3 * d[0].hypot(d[1]) * e[0].hypot(e[1]) {
                    break;
                }
                h.pop();
            }
            h.push(q);
        }
        h.pop();
        h
    };
    let mut h = half(&mut p.iter().copied());
    h.extend(half(&mut p.iter().rev().copied()));
    if h.len() < 3 {
        return None;
    }
    let ext = |a: usize| h.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(l, m), q| (l.min(q[a]), m.max(q[a])));
    let c = [0, 1].map(|a| (ext(a).0 + ext(a).1) * 0.5);
    let far = |q: &[f64; 2]| (q[0] - c[0]).hypot(q[1] - c[1]);
    let (r0, r) = h.iter().map(far).fold((f64::INFINITY, 0.0_f64), |(l, m), r| (l.min(r), m.max(r)));
    if h.len() >= 6 && r0 > 0.97 * r {
        let r = r + grow;
        return (r > 1e-3).then(|| (ring(at(c), u, v, r), Some((at(c), r))));
    }
    let k = h.len();
    let out = |i: usize| {
        let (a, b) = (h[i % k], h[(i + 1) % k]);
        let l = (b[0] - a[0]).hypot(b[1] - a[1]);
        [(b[1] - a[1]) / l, (a[0] - b[0]) / l]
    };
    let grown = (0..k).map(|i| {
        let (a, b) = (out(i + k - 1), out(i));
        let f = grow / (1.0 + a[0] * b[0] + a[1] * b[1]);
        at([h[i][0] + (a[0] + b[0]) * f, h[i][1] + (a[1] + b[1]) * f])
    });
    Some((grown.collect(), None))
}

/// A circle.
fn ring(c: V3, u: V3, v: V3, r: f64) -> Vec<V3> {
    (0..32).map(|k| (k as f64 * std::f64::consts::TAU / 32.0).sin_cos()).map(|(s, k)| add(c, add(mul(u, r * k), mul(v, r * s)))).collect()
}

/// The insulation of a fitting, `grow` thick, as Revit builds it: the forms its connectors sit
/// on grown on every side but at the connectors, where it stops. Straight between two connectors
/// that face away, round the turn between others, past the end of a cap or of a takeoff (whose
/// other connector sits on no form).
fn insulate(seats: &[Seat], grow: f64) -> Option<Mesh> {
    let (near, d, first) = seats.iter().filter(|s| !s.pts.is_empty()).find_map(|s| {
        let d = mul(s.out?, -1.0);
        Some((s, d, s.section(d, grow)?))
    })?;
    let mut others = seats.iter().filter(|s| !std::ptr::eq(*s, near));
    let (a, other) = (near.at, others.next());
    if others.next().is_some() {
        return branch(seats, grow);
    }
    if let Some((o, e)) = other.and_then(|o| Some((o, o.out?))).filter(|(_, e)| dot(*e, d) < 0.9999) {
        return bend(outline(first.0, d), (a, d), (o.at, e), [near.lead, o.lead], near.segment);
    }
    // its far end: the other connector, or the end of the form
    let (len, end) = match other {
        Some(o) => {
            o.out?;
            // (a round connector amid its form, where its outline is not round: as the first)
            let end = o.section(d, grow).filter(|s| s.1.is_some() || first.1.is_none() || o.rect.is_some());
            (dot(sub(o.at, a), d) + if o.pts.is_empty() { o.past + grow } else if o.form == near.form { o.past } else { 0.0 }, end)
        }
        None => (near.pts.iter().map(|&p| dot(sub(p, a), d)).fold(0.0, f64::max) + grow, None),
    };
    if len < 1e-3 {
        return None;
    }
    let (mut l0, c0) = first;
    let (l1, c1) = end.unwrap_or_else(|| (l0.clone(), c0));
    let mut l1: Vec<V3> = l1.iter().map(|&p| add(p, mul(d, len - dot(sub(p, a), d)))).collect();
    // a flange: round all along at its widest
    if let (true, Some((c0, r0)), Some((c1, r1))) = (near.nested, c0, c1) {
        let across = |p: V3| sub(p, mul(d, dot(p, d)));
        let span = dot(sub(c1, c0), d).max(1e-9);
        let wide = near.pts.iter().chain(other.map_or(&[][..], |o| &o.pts)).filter_map(|&p| {
            let s = (dot(sub(p, a), d) / span).clamp(0.0, 1.0);
            let q = across(sub(p, add(c0, mul(sub(c1, c0), s))));
            let r = dot(q, q).sqrt() + grow;
            (r > (r0 + (r1 - r0) * s) * 1.03).then_some(r)
        });
        let wide = wide.fold(0.0, f64::max);
        if wide > 0.0 {
            for (l, c, r) in [(&mut l0, c0, r0), (&mut l1, c1, r1)] {
                l.iter_mut().for_each(|p| *p = add(*p, mul(across(sub(*p, c)), wide / r - 1.0)));
            }
        }
    }
    blend(&outline(l0, d), &outline(l1, d), 0.0, 0.0)
}

/// The insulation of a tee: its run, and its branch down to the run's axis outside it.
fn branch(seats: &[Seat], grow: f64) -> Option<Mesh> {
    let [a, b, c] = seats else { return None };
    let (a, b, c) = [(a, b, c), (a, c, b), (b, c, a)].into_iter().find(|(a, b, _)| a.out.zip(b.out).is_some_and(|(a, b)| dot(a, b) < -0.999))?;
    let seat = |s: &Seat| Seat { pts: s.pts.clone(), ..*s };
    let run = insulate(&[seat(a), seat(b)], grow)?;
    let d = mul(c.out?, -1.0);
    let l = c.section(d, grow)?.0;
    let deep = mul(d, dot(sub(a.at, c.at), d));
    let mut m = blend(&outline(l.clone(), d), &outline(l.iter().map(|&p| add(p, deep)).collect(), d), 0.0, 0.0)?;
    m.cut([&run].into_iter());
    append(&mut m, &run, &Trf::new([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0], [0.0; 3]));
    Some(m)
}

/// A closed outline across `d`, as a sketch.
fn outline(l: Vec<V3>, d: V3) -> SketchData {
    let x = sub(l[1], l[0]);
    SketchData { user: -1, plane: Some((l[0], x, cross(d, x))), curves: vec![l.iter().chain(&l[..1]).copied().collect()], exact: Vec::new() }
}

/// An outline swept from `a` along `d` round to `b` along `e`: `legs` straight at both ends, an
/// arc between them, or straight pieces, each turning `segment` at most. What would pass the
/// line it turns about stops there.
fn bend(outline: SketchData, (a, d): (V3, V3), (b, e): (V3, V3), legs: [f64; 2], segment: Option<f64>) -> Option<Mesh> {
    let cos = dot(d, e).clamp(-1.0, 1.0);
    let side = norm(sub(e, mul(d, cos)))?;
    // where their lines meet: how far from each
    let w = sub(b, a);
    let sin2 = 1.0 - cos * cos;
    let (s, t) = ((dot(w, d) - dot(w, e) * cos) / sin2, (dot(w, e) - dot(w, d) * cos) / sin2);
    let tan = (s - legs[0]).min(t - legs[1]);
    if cos < -0.999 || tan < 1e-3 {
        return None;
    }
    let x = add(a, mul(d, s));
    let half = cos.acos() * 0.5;
    let r = tan / half.tan();
    let start = add(x, mul(d, -tan));
    let c = add(start, mul(side, r));
    let axis = norm(cross(d, side))?;
    // (its ends are the connectors themselves, where it turns from there)
    let (n, i0, i1) = match segment {
        Some(max) => {
            let n = (half * 2.0 / max - 1e-6).ceil();
            (n, 0, n as usize)
        }
        None => {
            let n = (half * 2.0 / std::f64::consts::FRAC_PI_2 * 12.0).ceil().max(3.0);
            (n, usize::from(s - tan < 1e-2), n as usize + usize::from(t - tan >= 1e-2))
        }
    };
    let at = |i: usize| match segment {
        // (the corners of a line round the arc, half a step from it at both ends)
        Some(_) => add(c, mul(sub(rotate(start, c, axis, half * (2.0 * i as f64 + 1.0) / n), c), 1.0 / (half / n).cos())),
        None => rotate(start, c, axis, half * 2.0 * i as f64 / n),
    };
    let turns: Vec<V3> = (i0..i1).map(at).collect();
    let mut path = vec![a];
    if i0 == 0 {
        // (twice along the leg: else its end is taken for that of an arc)
        path.push(mul(add(a, *turns.first()?), 0.5));
    }
    path.extend(turns);
    path.push(b);
    let mut m = sweep(&outline, &SketchData { user: -1, plane: None, curves: vec![path], exact: Vec::new() })?;
    let (mid, last) = (sub(rotate(start, c, axis, half), c), sub(rotate(start, c, axis, half * 2.0), c));
    for p in &mut m.pos {
        let q = sub(p.map(|x| x as f64 / FEET), c);
        let on = mul(axis, dot(q, axis));
        let leg = (legs[0] > 1e-3 && dot(q, d) < 0.0 && dot(q, side) < 0.0) || (legs[1] > 1e-3 && dot(q, e) > 0.0 && dot(q, last) > 0.0);
        if !leg && dot(sub(q, on), mid) < 0.0 {
            *p = add(c, on).map(|x| (x * FEET) as f32);
        }
    }
    Some(m)
}

/// A box along a beam's location line `a`→`b` (feet), its section solved from the element's
/// world box (`lo`, `hi`, metres): each world extent is the sum of the box edges projected on it.
fn framing_box(a: V3, b: V3, lo: [f64; 3], hi: [f64; 3]) -> Option<Mesh> {
    let lo = mul(lo, 1.0 / FEET);
    let hi = mul(hi, 1.0 / FEET);
    let d = sub(b, a);
    let len = dot(d, d).sqrt();
    let n = norm(d)?;
    let y = norm(cross([0.0, 0.0, 1.0], n)).unwrap_or([1.0, 0.0, 0.0]);
    let z = norm(cross(n, y))?;
    let e = sub(hi, lo);
    // least squares for (w, h): e_i - len |n_i| = w |y_i| + h |z_i|
    let r: Vec<f64> = (0..3).map(|i| e[i] - len * n[i].abs()).collect();
    let (ya, za) = (
        [y[0].abs(), y[1].abs(), y[2].abs()],
        [z[0].abs(), z[1].abs(), z[2].abs()],
    );
    let (s11, s12, s22) = (dot(ya, ya), dot(ya, za), dot(za, za));
    let (b1, b2) = (
        (0..3).map(|i| ya[i] * r[i]).sum::<f64>(),
        (0..3).map(|i| za[i] * r[i]).sum::<f64>(),
    );
    let det = s11 * s22 - s12 * s12;
    if det.abs() < 1e-9 {
        return None;
    }
    let w = (b1 * s22 - b2 * s12) / det;
    let h = (s11 * b2 - s12 * b1) / det;
    if !(w > 0.01 && h > 0.01) || w > 10.0 || h > 10.0 {
        return None;
    }
    // the section is centred on the world box (justification offsets), the length on the line
    let c = mul(add(lo, hi), 0.5);
    let mid = mul(add(a, b), 0.5);
    let off = sub(c, mid);
    let off = sub(off, mul(n, dot(off, n)));
    let m = Mep {
        id: 0,
        a: add(a, off),
        b: add(b, off),
        w,
        h,
        up: z,
        round: false,
    };
    mep(&m)
}

/// A system mullion (metres, its type's frame): its section swept along its centre line,
/// the depth along the type's path normal (shifted by the offset), the widths either side.
fn mullion(ms: &MullionSym) -> Option<Mesh> {
    let mut out = Mesh::default();
    for w in ms.line.windows(2) {
        let n = norm(sub(w[1], w[0]))?;
        let up = norm(sub(ms.depth_dir, mul(n, dot(ms.depth_dir, n))))?;
        let side = norm(cross(up, n))?;
        let shift = add(mul(side, (ms.w2 - ms.w1) * 0.5), mul(up, ms.offset));
        let m = Mep {
            id: 0,
            a: add(w[0], shift),
            b: add(w[1], shift),
            w: ms.w1 + ms.w2,
            h: ms.depth,
            up,
            round: ms.round,
        };
        let m = mep(&m)?;
        let b = out.pos.len() as u32;
        out.pos.extend(m.pos);
        out.tri
            .extend(m.tri.iter().map(|t| [t[0] + b, t[1] + b, t[2] + b]));
    }
    (!out.tri.is_empty()).then_some(out)
}

/// A box in the axes of the placement `t` whose world box is (`lo`, `hi`, metres): its edges
/// solve `e_i = sum_j |u_j[i]| l_j`. For mullions and curtain panels, whose solids are boxes.
fn oriented_box(t: &Trf, lo: [f64; 3], hi: [f64; 3]) -> Option<Mesh> {
    let e = mul(sub(hi, lo), 1.0 / FEET);
    let u = [
        norm(t.lin([1.0, 0.0, 0.0]))?,
        norm(t.lin([0.0, 1.0, 0.0]))?,
        norm(t.lin([0.0, 0.0, 1.0]))?,
    ];
    let a = |i: usize, j: usize| u[j][i].abs();
    let det3 = |c: [V3; 3]| dot(c[0], cross(c[1], c[2]));
    let cols = [
        [a(0, 0), a(1, 0), a(2, 0)],
        [a(0, 1), a(1, 1), a(2, 1)],
        [a(0, 2), a(1, 2), a(2, 2)],
    ];
    let d = det3(cols);
    if d.abs() < 1e-3 {
        return None;
    }
    let mut l = [0.0; 3];
    for j in 0..3 {
        let mut c = cols;
        c[j] = e;
        l[j] = det3(c) / d;
        if !(l[j] > 1e-3) {
            return None;
        }
    }
    let c = mul(add(lo, hi), 0.5 / FEET);
    let m = Mep {
        id: 0,
        a: sub(c, mul(u[0], l[0] * 0.5)),
        b: add(c, mul(u[0], l[0] * 0.5)),
        w: l[1],
        h: l[2],
        up: u[2],
        round: false,
    };
    mep(&m)
}

/// Appends `m` (metres, family frame) placed by `t` (feet).
fn append(out: &mut Mesh, m: &Mesh, t: &Trf) {
    if m.tri.is_empty() {
        return;
    }
    let flip = t.det() < 0.0;
    let base = out.pos.len() as u32;
    let first = out.tri.len() as u32;
    if !m.runs.is_empty() || !out.runs.is_empty() {
        if m.runs.first().map_or(true, |r| r.0 > 0) {
            out.runs.push((first, Mat::None));
        }
        out.runs.extend(m.runs.iter().map(|&(k, mat)| (k + first, mat)));
    }
    if !m.vis.is_empty() || !out.vis.is_empty() {
        if m.vis.first().map_or(true, |r| r.0 > 0) {
            out.vis.push((first, -1));
        }
        out.vis.extend(m.vis.iter().map(|&(k, v)| (k + first, v)));
    }
    if !m.cats.is_empty() || !out.cats.is_empty() {
        if m.cats.first().map_or(true, |r| r.0 > 0) {
            out.cats.push((first, -1));
        }
        out.cats.extend(m.cats.iter().map(|&(k, c)| (k + first, c)));
    }
    for p in &m.pos {
        let q = t.apply([p[0] as f64 / FEET, p[1] as f64 / FEET, p[2] as f64 / FEET]);
        out.pos.push([
            (q[0] * FEET) as f32,
            (q[1] * FEET) as f32,
            (q[2] * FEET) as f32,
        ]);
    }
    out.tubes.extend(m.tubes.iter().map(|w| Tube { ends: w.ends.map(|p| t.apply(p)), seam: t.lin(w.seam), ..w.clone() }));
    out.tri.extend(m.tri.iter().map(|tr| {
        if flip {
            [tr[0] + base, tr[2] + base, tr[1] + base]
        } else {
            [tr[0] + base, tr[1] + base, tr[2] + base]
        }
    }));
}

/// A horizontal sheet made a slab down to `z0`: a copy at `z0` and the walls along the
/// sheet's boundary (the edges of a single triangle).
fn thicken_down(m: &mut Mesh, z0: f32) {
    let n = m.pos.len() as u32;
    let mut count: HashMap<(u32, u32), i32> = HashMap::default();
    for t in &m.tri {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            *count.entry((a.min(b), a.max(b))).or_default() += 1;
        }
    }
    let tris = m.tri.clone();
    for i in 0..n as usize {
        let p = m.pos[i];
        m.pos.push([p[0], p[1], z0]);
    }
    for t in &tris {
        m.tri.push([t[0] + n, t[2] + n, t[1] + n]);
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            if count[&(a.min(b), a.max(b))] == 1 {
                m.tri.push([a, b + n, b]);
                m.tri.push([a, a + n, b + n]);
            }
        }
    }
}

/// Closed planar profile (feet) swept along a straight path: a prism (metres).
fn prism(prof: &[V3], path: &[V3]) -> Option<Mesh> {
    let [a, b] = path else { return None };
    let d = sub(*b, *a);
    let mut prof = prof.to_vec();
    if prof.len() > 3 && dot(sub(prof[0], *prof.last()?), sub(prof[0], *prof.last()?)) < 1e-10 {
        prof.pop();
    }
    if prof.len() < 3 {
        return None;
    }
    let f = sketch_frame(None, std::slice::from_ref(&prof))?;
    if dot(f.n, d).abs() < 1e-6 {
        return None;
    }
    let mut l2: Vec<[f64; 2]> = prof.iter().map(|&p| f.uv(p)).collect();
    if (area2(&l2) > 0.0) != (dot(f.n, d) > 0.0) {
        prof.reverse();
        l2.reverse();
    }
    let (c2, mut ct) = cap2d(&[l2]);
    // caps counter-clockwise about the advance direction
    let ccw = |t: &[u32; 3]| {
        let (a, b, c) = (c2[t[0] as usize], c2[t[1] as usize], c2[t[2] as usize]);
        (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]) > 0.0
    };
    let fwd = dot(f.n, d) > 0.0;
    for t in &mut ct {
        if ccw(t) != fwd {
            t.swap(1, 2);
        }
    }
    let c0: Vec<V3> = c2.iter().map(|q| f.at(q[0], q[1], 0.0)).collect();
    let c1: Vec<V3> = c0.iter().map(|&p| add(p, d)).collect();
    let far: Vec<V3> = prof.iter().map(|&p| add(p, d)).collect();
    assemble(
        &[vec![prof], vec![far]],
        false,
        [Some((c0, ct.clone())), Some((c1, ct))],
    )
}

/// A stair stringer or carriage with no stored solid, rebuilt from the curves of its path
/// step: the longest line is its top edge, the shortest horizontal one its width, and the
/// largest face envelope shorter than the path its vertical depth.
fn stringer(s: &Schema, tr: &Tree) -> Option<Mesh> {
    let lines: Vec<(V3, V3)> = tr
        .objs
        .iter()
        .filter(|o| s.name(o.tag) == "GLine")
        .filter_map(|o| {
            let p = curve_points(o, s);
            (p.len() == 2).then(|| (p[0], p[1]))
        })
        .collect();
    let len = |l: &(V3, V3)| dot(sub(l.1, l.0), sub(l.1, l.0)).sqrt();
    let path = *lines
        .iter()
        .max_by(|a, b| len(a).partial_cmp(&len(b)).unwrap())?;
    let pl = len(&path);
    let d = sub(path.1, path.0);
    let w = lines
        .iter()
        .filter(|l| {
            let v = sub(l.1, l.0);
            v[2].abs() < 1e-6
                && len(l) > 1e-3
                && len(l) < pl * 0.5
                && dot(v, d).abs() < 1e-6 * len(l) * pl + 1e-9
        })
        .min_by(|a, b| len(a).partial_cmp(&len(b)).unwrap())?;
    let mut wv = sub(w.1, w.0);
    // the width on the side where the other edge lines start
    let pts: Vec<V3> = lines.iter().flat_map(|l| [l.0, l.1]).collect();
    let near = |q: V3| pts.iter().any(|&p| dot(sub(p, q), sub(p, q)) < 1e-6);
    if !near(add(path.0, wv)) && near(sub(path.0, wv)) {
        wv = mul(wv, -1.0);
    }
    let h = tr
        .objs
        .iter()
        .filter(|o| s.name(o.tag) == "Plane")
        .filter_map(|o| {
            o.obj("m_Envelope")
                .map(|e| e.fs("m_corners").map(|v| v.to_vec()))
                .flatten()
        })
        .flatten()
        .map(f64::abs)
        .filter(|&v| v < pl * 0.95 && v > len(w) * 1.5)
        .fold(0.0f64, f64::max);
    let h = if h > 0.0 { h } else { 1.0 };
    let z = [0.0, 0.0, h];
    let p0 = path.0;
    let prof = [p0, add(p0, wv), sub(add(p0, wv), z), sub(p0, z)];
    prism(&prof, &[path.0, path.1])
}

/// Axis-aligned cuboid (metres) between `lo` and `hi` (feet).
fn cuboid(lo: V3, hi: V3) -> Mesh {
    let mut pos = Vec::new();
    for k in 0..8 {
        let p = [
            if k & 1 == 0 { lo[0] } else { hi[0] },
            if k & 2 == 0 { lo[1] } else { hi[1] },
            if k & 4 == 0 { lo[2] } else { hi[2] },
        ];
        pos.push([
            (p[0] * FEET) as f32,
            (p[1] * FEET) as f32,
            (p[2] * FEET) as f32,
        ]);
    }
    let q = |a: u32, b: u32, c: u32, d: u32| [[a, b, c], [a, c, d]];
    let tri = [
        q(0, 2, 3, 1),
        q(4, 5, 7, 6),
        q(0, 1, 5, 4),
        q(2, 6, 7, 3),
        q(0, 4, 6, 2),
        q(1, 3, 7, 5),
    ]
    .concat();
    Mesh { pos, tri, ..Default::default() }
}

/// Whether the box of `m` is within `tol` metres of `b`.
fn near_box(m: &Mesh, b: Option<&([f64; 3], [f64; 3])>, tol: f64) -> bool {
    let (Some((lo, hi)), Some((blo, bhi))) = (m.bbox(), b) else {
        return b.is_none();
    };
    (0..3).all(|k| (lo[k] as f64 - blo[k]).abs() <= tol && (hi[k] as f64 - bhi[k]).abs() <= tol)
}

/// Appends the points of a curve to a polyline, skipping the shared end point and
/// reversing the curve when its far end is the one that touches.
fn chain_onto(line: &mut Vec<V3>, mut pts: Vec<V3>) {
    let d2 = |a: V3, b: V3| dot(sub(a, b), sub(a, b));
    if let (Some(&last), Some(&first), Some(&end)) = (line.last(), pts.first(), pts.last()) {
        if d2(last, end) < d2(last, first) {
            pts.reverse();
        }
        if d2(last, pts[0]) < 1e-8 {
            pts.remove(0);
        }
    }
    line.extend(pts);
}

/// Centre lines (feet) of a rebar set of `n` bars at spacing `sp` filling the box `lo`..`hi`
/// (feet) of bars of radius `r`: one straight bar for a line-like box, parallel straight bars
/// for a flat box, closed rectangular ties along the distribution axis for a solid box.
fn box_bars(lo: V3, hi: V3, n: i64, sp: f64, r: f64) -> Vec<Vec<V3>> {
    let e = sub(hi, lo);
    if e.iter().any(|x| !x.is_finite() || *x < 0.0) || e.iter().all(|&x| x < 1e-6) {
        return vec![];
    }
    let thin_t = (4.0 * r).max(0.08);
    let thin: Vec<usize> = (0..3).filter(|&i| e[i] <= thin_t).collect();
    let c = mul(add(lo, hi), 0.5);
    let n = n.clamp(1, 400) as usize;
    let axis = |a: usize, t: f64| -> V3 {
        let mut p = c;
        p[a] = t;
        p
    };
    // the axis whose extent best matches the set's span of (n - 1) spacings
    let pick = |cands: &[usize]| -> usize {
        let want = if sp > 0.0 && n > 1 {
            (n - 1) as f64 * sp + 2.0 * r
        } else {
            0.0
        };
        if want > 0.0 {
            *cands
                .iter()
                .min_by(|&&a, &&b| {
                    (e[a] - want)
                        .abs()
                        .partial_cmp(&(e[b] - want).abs())
                        .unwrap()
                })
                .unwrap()
        } else {
            *cands
                .iter()
                .min_by(|&&a, &&b| e[a].partial_cmp(&e[b]).unwrap())
                .unwrap()
        }
    };
    let at = |d: usize, k: usize, n: usize| -> f64 {
        let (a, b) = (lo[d] + r.min(e[d] / 2.0), hi[d] - r.min(e[d] / 2.0));
        if n <= 1 {
            (a + b) / 2.0
        } else {
            a + (b - a) * k as f64 / (n - 1) as f64
        }
    };
    match thin.len() {
        3 => vec![],
        2 => {
            let a = (0..3).find(|i| !thin.contains(i)).unwrap();
            vec![vec![axis(a, lo[a]), axis(a, hi[a])]]
        }
        1 => {
            let plane: Vec<usize> = (0..3).filter(|i| !thin.contains(i)).collect();
            let (d, a) = if n <= 1 {
                let a = if e[plane[0]] >= e[plane[1]] {
                    plane[0]
                } else {
                    plane[1]
                };
                (if a == plane[0] { plane[1] } else { plane[0] }, a)
            } else {
                let d = pick(&plane);
                (d, if d == plane[0] { plane[1] } else { plane[0] })
            };
            (0..n)
                .map(|k| {
                    let mut p = axis(a, lo[a]);
                    let mut q = axis(a, hi[a]);
                    p[d] = at(d, k, n);
                    q[d] = p[d];
                    vec![p, q]
                })
                .collect()
        }
        _ => {
            let d = pick(&[0, 1, 2]);
            let o: Vec<usize> = (0..3).filter(|&i| i != d).collect();
            let (u, v) = (o[0], o[1]);
            let (u0, u1, v0, v1) = (lo[u] + r, hi[u] - r, lo[v] + r, hi[v] - r);
            (0..n)
                .map(|k| {
                    let t = at(d, k, n);
                    [(u0, v0), (u1, v0), (u1, v1), (u0, v1), (u0, v0)]
                        .iter()
                        .map(|&(a, b)| {
                            let mut p = c;
                            p[d] = t;
                            p[u] = a;
                            p[v] = b;
                            p
                        })
                        .collect()
                })
                .collect()
        }
    }
}

/// Appends a hexagonal tube of radius `r` along the polyline `line` (feet) to `m` (metres).
fn tube(m: &mut Mesh, line: &[V3], r: f64) {
    tube_of(m, line, r, 6);
}

/// The same with `sides` sides.
fn tube_of(m: &mut Mesh, line: &[V3], r: f64, sides: usize) {
    let line: Vec<V3> = line
        .iter()
        .copied()
        .filter(|p| p.iter().all(|x| x.is_finite()))
        .collect();
    if line.len() < 2 {
        return;
    }
    let mut prev_u: Option<V3> = None;
    let base = m.pos.len() as u32;
    let mut rings = 0u32;
    for i in 0..line.len() {
        let a = line[i.saturating_sub(1)];
        let b = line[(i + 1).min(line.len() - 1)];
        let Some(t) = norm(sub(b, a)) else { continue };
        // a frame carried along the line (no twist)
        let u = prev_u
            .and_then(|u| norm(sub(u, mul(t, dot(u, t)))))
            .or_else(|| norm(cross(t, [0.0, 0.0, 1.0])))
            .or_else(|| norm(cross(t, [1.0, 0.0, 0.0])));
        let Some(u) = u else { continue };
        let v = cross(t, u);
        prev_u = Some(u);
        for k in 0..sides {
            let ang = std::f64::consts::TAU * k as f64 / sides as f64;
            let q = add(line[i], add(mul(u, r * ang.cos()), mul(v, r * ang.sin())));
            m.pos.push([
                (q[0] * FEET) as f32,
                (q[1] * FEET) as f32,
                (q[2] * FEET) as f32,
            ]);
        }
        rings += 1;
    }
    for i in 0..rings.saturating_sub(1) {
        let n = sides as u32;
        for k in 0..n {
            let (a, b) = (base + i * n + k, base + i * n + (k + 1) % n);
            let (c, d) = (a + n, b + n);
            m.tri.push([a, b, d]);
            m.tri.push([a, d, c]);
        }
    }
}

/// Terrain: the Delaunay triangulation (in plan) of surveyed points (feet), kept within
/// the boundary polygon (indices into `pts`) when there is one. Mesh in metres.
fn terrain(pts: &[V3], bnd: &[usize]) -> Option<Mesh> {
    if pts.len() < 3 || pts.len() > 20000 {
        return None;
    }
    let p2: Vec<[f64; 2]> = pts.iter().map(|p| [p[0], p[1]]).collect();
    let tri = delaunay(&p2);
    let poly: Vec<[f64; 2]> = bnd.iter().filter_map(|&k| p2.get(k).copied()).collect();
    let mut m = Mesh::default();
    m.pos = pts
        .iter()
        .map(|p| {
            [
                (p[0] * FEET) as f32,
                (p[1] * FEET) as f32,
                (p[2] * FEET) as f32,
            ]
        })
        .collect();
    for t in tri {
        let c = [
            (p2[t[0]][0] + p2[t[1]][0] + p2[t[2]][0]) / 3.0,
            (p2[t[0]][1] + p2[t[1]][1] + p2[t[2]][1]) / 3.0,
        ];
        if poly.len() >= 3 && !inside(c, &poly) {
            continue;
        }
        m.tri.push([t[0] as u32, t[1] as u32, t[2] as u32]);
    }
    (!m.tri.is_empty()).then_some(m)
}

/// Delaunay triangulation (Bowyer-Watson) of points in the plane: triangles of indices,
/// counter-clockwise. Duplicate points are skipped.
fn delaunay(p: &[[f64; 2]]) -> Vec<[usize; 3]> {
    let n = p.len();
    let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
    for q in p {
        for a in 0..2 {
            lo[a] = lo[a].min(q[a]);
            hi[a] = hi[a].max(q[a]);
        }
    }
    let span = (hi[0] - lo[0]).max(hi[1] - lo[1]).max(1e-9);
    let c = [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5];
    let mut v: Vec<[f64; 2]> = p.to_vec();
    v.push([c[0] - 20.0 * span, c[1] - 10.0 * span]);
    v.push([c[0] + 20.0 * span, c[1] - 10.0 * span]);
    v.push([c[0], c[1] + 20.0 * span]);
    let ccw = |a: [f64; 2], b: [f64; 2], c: [f64; 2]| {
        (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
    };
    // triangles with their circumcircle (centre, squared radius)
    let circ = |t: [usize; 3], v: &[[f64; 2]]| {
        let (a, b, c) = (v[t[0]], v[t[1]], v[t[2]]);
        let d = 2.0 * (a[0] * (b[1] - c[1]) + b[0] * (c[1] - a[1]) + c[0] * (a[1] - b[1]));
        let (a2, b2, c2) = (
            a[0] * a[0] + a[1] * a[1],
            b[0] * b[0] + b[1] * b[1],
            c[0] * c[0] + c[1] * c[1],
        );
        let ux = (a2 * (b[1] - c[1]) + b2 * (c[1] - a[1]) + c2 * (a[1] - b[1])) / d;
        let uy = (a2 * (c[0] - b[0]) + b2 * (a[0] - c[0]) + c2 * (b[0] - a[0])) / d;
        ([ux, uy], (a[0] - ux).powi(2) + (a[1] - uy).powi(2))
    };
    let mut tris: Vec<([usize; 3], [f64; 2], f64)> = Vec::new();
    let st = [n, n + 1, n + 2];
    let (cc, r2) = circ(st, &v);
    tris.push((st, cc, r2));
    let eps = 1e-12 * span * span;
    let mut seen: crate::det::HashSet<(i64, i64)> = crate::det::HashSet::default();
    for i in 0..n {
        let q = v[i];
        let key = (
            (q[0] / (span * 1e-9)).round() as i64,
            (q[1] / (span * 1e-9)).round() as i64,
        );
        if !seen.insert(key) {
            continue;
        }
        let mut edges: Vec<[usize; 2]> = Vec::new();
        tris.retain(|(t, c, r2)| {
            if (q[0] - c[0]).powi(2) + (q[1] - c[1]).powi(2) < r2 - eps {
                edges.extend([[t[0], t[1]], [t[1], t[2]], [t[2], t[0]]]);
                false
            } else {
                true
            }
        });
        // the boundary of the cavity: the edges of a single removed triangle
        let mut count: HashMap<(usize, usize), i32> = HashMap::default();
        for e in &edges {
            *count.entry((e[0].min(e[1]), e[0].max(e[1]))).or_default() += 1;
        }
        for e in edges {
            if count[&(e[0].min(e[1]), e[0].max(e[1]))] == 1 {
                let mut t = [e[0], e[1], i];
                if ccw(v[t[0]], v[t[1]], v[t[2]]) < 0.0 {
                    t.swap(0, 1);
                }
                let (cc, r2) = circ(t, &v);
                if r2.is_finite() {
                    tris.push((t, cc, r2));
                }
            }
        }
    }
    tris.into_iter()
        .map(|(t, ..)| t)
        .filter(|t| t.iter().all(|&k| k < n))
        .collect()
}

/// Roof slabs from their layer faces: the faces sharing a plane direction and an extent
/// (the envelope, in plane coordinates) are the layers of one slope; the slope is the
/// envelope's rectangle between the outermost layers. Mesh in metres.
fn layer_slabs(planes: &[(V3, V3, V3, [f64; 4])]) -> Option<Mesh> {
    let mut used = vec![false; planes.len()];
    let mut m = Mesh::default();
    for i in 0..planes.len() {
        if used[i] {
            continue;
        }
        let (o, x, y, env) = planes[i];
        if !env.iter().all(|v| v.is_finite())
            || (env[2] - env[0]).abs() < 1e-3
            || (env[3] - env[1]).abs() < 1e-3
            || (env[2] - env[0]).abs() > 3e3
            || (env[3] - env[1]).abs() > 3e3
        {
            continue;
        }
        let Some(n) = norm(cross(x, y)) else { continue };
        let (mut d0, mut d1) = (0.0f64, 0.0f64);
        for j in i..planes.len() {
            let (oj, xj, yj, ej) = planes[j];
            if used[j]
                || dot(xj, x) < 0.999
                || dot(yj, y) < 0.999
                || (0..4).any(|k| (ej[k] - env[k]).abs() > 1e-3)
            {
                continue;
            }
            let dd = sub(oj, o);
            if dot(dd, x).abs() > 1e-3 || dot(dd, y).abs() > 1e-3 {
                continue;
            }
            used[j] = true;
            let d = dot(dd, n);
            d0 = d0.min(d);
            d1 = d1.max(d);
        }
        if d1 - d0 < 1e-3 {
            continue; // a single face: no thickness known
        }
        let c = |u: f64, v: f64, d: f64| {
            let p = add(add(o, add(mul(x, u), mul(y, v))), mul(n, d));
            [
                (p[0] * FEET) as f32,
                (p[1] * FEET) as f32,
                (p[2] * FEET) as f32,
            ]
        };
        let base = m.pos.len() as u32;
        for k in 0..8 {
            m.pos.push(c(
                if k & 1 == 0 { env[0] } else { env[2] },
                if k & 2 == 0 { env[1] } else { env[3] },
                if k & 4 == 0 { d0 } else { d1 },
            ));
        }
        for q in [
            [0, 1, 3, 2],
            [4, 6, 7, 5],
            [0, 4, 5, 1],
            [2, 3, 7, 6],
            [0, 2, 6, 4],
            [1, 5, 7, 3],
        ] {
            m.tri.push([base + q[0], base + q[1], base + q[2]]);
            m.tri.push([base + q[0], base + q[2], base + q[3]]);
        }
    }
    (!m.tri.is_empty()).then_some(m)
}

/// A wall along the polyline `path` (feet, its z ignored): the band `±half` about it in
/// plan, from `z0` to `z1` (feet). Mesh in metres.
fn swept_wall(path: &[V3], half: f64, z0: f64, z1: f64) -> Option<Mesh> {
    let flat: Vec<V3> = path.iter().map(|p| [p[0], p[1], 0.0]).collect();
    swept_band(&flat, half, z0, z1)
}

/// The band `±half` about the polyline `path` in plan, from `z + dz0` to `z + dz1` at each
/// point (feet). Mesh in metres.
fn swept_band(path: &[V3], half: f64, dz0: f64, dz1: f64) -> Option<Mesh> {
    let n = path.len();
    if n < 2 || !(dz1 > dz0) {
        return None;
    }
    // offset directions at the vertices (mitred)
    let mut sides: Vec<([f64; 2], [f64; 2])> = Vec::with_capacity(n);
    for i in 0..n {
        let a = path[i.saturating_sub(1)];
        let b = path[(i + 1).min(n - 1)];
        let Some(t) = norm([b[0] - a[0], b[1] - a[1], 0.0]) else {
            return None;
        };
        let nn = [-t[1], t[0]];
        let p = [path[i][0], path[i][1]];
        sides.push((
            [p[0] - nn[0] * half, p[1] - nn[1] * half],
            [p[0] + nn[0] * half, p[1] + nn[1] * half],
        ));
    }
    let mut m = Mesh::default();
    let mut push = |q: [f64; 2], z: f64| -> u32 {
        m.pos.push([
            (q[0] * FEET) as f32,
            (q[1] * FEET) as f32,
            (z * FEET) as f32,
        ]);
        (m.pos.len() - 1) as u32
    };
    // per vertex: inner bottom, inner top, outer bottom, outer top
    let ids: Vec<[u32; 4]> = sides
        .iter()
        .zip(path)
        .map(|(&(a, b), p)| {
            [
                push(a, p[2] + dz0),
                push(a, p[2] + dz1),
                push(b, p[2] + dz0),
                push(b, p[2] + dz1),
            ]
        })
        .collect();
    for i in 0..n - 1 {
        let (p, q) = (ids[i], ids[i + 1]);
        for (a, b) in [(0, 1), (2, 3), (0, 2), (1, 3)] {
            m.tri.push([p[a], q[a], q[b]]);
            m.tri.push([p[a], q[b], p[b]]);
        }
    }
    for e in [ids[0], ids[n - 1]] {
        m.tri.push([e[0], e[1], e[3]]);
        m.tri.push([e[0], e[3], e[2]]);
    }
    Some(m)
}

/// The family solids stretched along the family x (about the middle of the solids) to
/// width `w` and along z (from their bottom) to height `h` (metres), placed by `t`, when
/// the result lies within the instance box `b` (± `tol`).
fn sized(
    parts: &[Mesh],
    pb: &[Option<([f32; 3], [f32; 3])>],
    w: f64,
    h: f64,
    t: &Trf,
    b: ([f64; 3], [f64; 3]),
    tol: f64,
) -> Option<Mesh> {
    let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
    for (l, u) in pb.iter().flatten() {
        for a in 0..3 {
            lo[a] = lo[a].min(l[a]);
            hi[a] = hi[a].max(u[a]);
        }
    }
    let (ex, ez) = ((hi[0] - lo[0]) as f64, (hi[2] - lo[2]) as f64);
    if ex < 0.05 || ez < 0.05 {
        return None;
    }
    let (sx, sz) = (w / ex, h / ez);
    if !(0.25..=4.0).contains(&sx) || !(0.25..=4.0).contains(&sz) {
        return None;
    }
    let cx = (lo[0] + hi[0]) * 0.5;
    let mut m = Mesh::default();
    for p in parts {
        let mut q = p.clone();
        for v in &mut q.pos {
            v[0] = cx + (v[0] - cx) * sx as f32;
            v[2] = lo[2] + (v[2] - lo[2]) * sz as f32;
        }
        append(&mut m, &q, t);
    }
    let (ml, mh) = m.bbox()?;
    let inside = (0..3).all(|a| ml[a] as f64 >= b.0[a] - tol && mh[a] as f64 <= b.1[a] + tol);
    inside.then_some(m)
}

/// Whether a profile's loops are circles about its origin.
fn is_round(loops: &[Vec<V3>]) -> bool {
    !loops.is_empty()
        && loops.iter().all(|l| {
            let r = l.iter().map(|p| p[0].hypot(p[1]));
            let (lo, hi) = r.fold((f64::INFINITY, 0.0f64), |(lo, hi), r| (lo.min(r), hi.max(r)));
            l.len() > 8 && hi - lo < 1e-4 * hi
        })
}

fn param(tr: &Tree, id: i64) -> Option<f64> {
    let set = tr.objs.get(tr.root.ptr("m_pParamValueSetDouble")?)?;
    set.list("m_paramSet")
        .iter()
        .find(|p| p.int("m_paramId") == Some(id))
        .and_then(|p| match p.get("m_value") {
            Some(G::F(v)) if v.is_finite() => Some(*v),
            _ => None,
        })
}

/// A family instance's solids in its family's frame: they, their boxes, how the family's were
/// stretched to its type.
type Sized = std::rc::Rc<(Vec<Mesh>, Vec<Option<([f32; 3], [f32; 3])>>, Option<Stretch>)>;

/// Gives the families' solids the sizes of their instances' types, nested families included.
struct Sizer<'a> {
    shapes: &'a Shapes,
    /// each family's own solids at its document's sizes, and the forms they come from
    by_fam: &'a HashMap<i64, Vec<Mesh>>,
    src_of: &'a HashMap<i64, Vec<i64>>,
    /// its solids hidden by default that a parameter shows for some types
    extra: &'a HashMap<i64, Vec<(i64, Mesh)>>,
    voids: &'a HashMap<i64, Vec<(i64, Mesh)>>,
    forms2: HashMap<i64, &'a Form2>,
    /// The blends whose ends have a labelled radius.
    labelled_ends: crate::det::HashSet<i64>,
    /// the sketch of each extrusion, the sketch of each curve
    sketch_of: &'a HashMap<i64, i64>,
    curve_sketch: &'a HashMap<i64, i64>,
    /// the instances nested in a family: id, type, the type's family, place
    nested: &'a HashMap<i64, Vec<(i64, i64, i64, Trf)>>,
    /// families drawn only as plan symbols
    plan_only: &'a crate::det::HashSet<i64>,
    types_of: &'a HashMap<i64, Vec<i64>>,
    doc_ext: HashMap<i64, Option<Vec<Option<f64>>>>,
    /// by type, by instance when it is flipped, by what its host gives it
    done: HashMap<(i64, i64, Vec<(i64, i64)>), Sized>,
}

impl Sizer<'_> {
    /// The solids of instance `id` of type `sym` of family document `f`: the family's own at
    /// the type's sizes, those its parameters hide left empty, then those of its nested
    /// families, each at the sizes of the type its host gives it. `given`: see `Shapes::given`.
    fn parts(&mut self, id: i64, f: i64, sym: i64, given: Vec<(i64, i64)>, depth: u32) -> Sized {
        // (the size is capped against runaway nesting)
        const CAP: usize = 400_000;
        let sh = self.shapes;
        let key = (sym, if sh.inst_signs.contains_key(&id) { id } else { 0 }, given);
        let given = &key.2[..];
        if let Some(r) = self.done.get(&key) {
            return r.clone();
        }
        let own = self.by_fam.get(&f).map_or(&[][..], |v| v);
        let src = self.src_of.get(&f).map_or(&[][..], |v| v);
        let mut inner: Vec<Mesh> = Vec::new();
        // those of them already at this type's sizes: where they are placed
        let mut sized: HashMap<usize, V3> = HashMap::default();
        let mut size: usize = own.iter().map(|m| m.pos.len()).sum();
        for (n, nsym, nf, t) in self.nested.get(&f).map_or(&[][..], |v| v) {
            // a 2D symbol nested in a family (flow arrows…) has no volume: Revit shows it only
            // in the views and states its parameters select
            if depth >= 4 || *nf == f || size > CAP || self.plan_only.contains(nf) || !sh.form_shows(*n, sym, given) {
                continue;
            }
            let made = sh.nested_type.get(&(sym, *n)).copied();
            let nsym = &made.unwrap_or(*nsym);
            for m in &self.parts(*n, *nf, *nsym, sh.given(sym, given, *n, *nsym), depth + 1).0 {
                let mut q = Mesh::default();
                append(&mut q, m, t);
                q.runs.iter_mut().for_each(|r| r.1 = sh.hosted(r.1, *n, *nsym));
                size += q.pos.len();
                if made.is_some() {
                    sized.insert(inner.len(), t.or);
                }
                inner.push(q);
            }
        }
        let solid = own.iter().chain(&inner).filter_map(|m| m.bbox()).fold(None, |acc: Option<(V3, V3)>, (lo, hi)| {
            let (lo, hi) = (lo.map(|x| x as f64 / FEET), hi.map(|x| x as f64 / FEET));
            Some(match acc {
                Some((a, b)) => ([a[0].min(lo[0]), a[1].min(lo[1]), a[2].min(lo[2])], [b[0].max(hi[0]), b[1].max(hi[1]), b[2].max(hi[2])]),
                None => (lo, hi),
            })
        });
        let types_of = self.types_of;
        let Fitted { all: stretch, split } = sh.stretch_for(id, f, sym, solid, own, &mut self.doc_ext, &|r| types_of.get(&r).cloned().unwrap_or_default());
        // where the planes part, a sketch of a form follows those it and the form are aligned to
        let at = |form: i64, sk: i64| -> Stretch {
            let base = stretch.clone().unwrap_or_default();
            let Some(mv) = &split else { return base };
            let mut ids = sh.aligned.get(&form).cloned().unwrap_or_default();
            sh.planes_of_sketch(sk, self.curve_sketch, &mut ids);
            base.with(ids.iter().filter_map(|p| mv.get(p)))
        };
        let forms: Vec<&Form2> = src.iter().filter_map(|i| self.forms2.get(i).copied()).collect();
        let turns = sh.turns(&forms, sym, &at);
        // its sweeps rebuilt for the sizes (arcs kept round, profiles resized), cut again by the
        // family's voids rebuilt too; its other solids stretched
        let swept = |fid: Option<&i64>| -> Option<Mesh> {
            let g = self.forms2.get(fid?).filter(|g| split.is_some() || !matches!(g.kind, Kind::Blend { .. }) || self.labelled_ends.contains(&g.id))?;
            sh.resweep(g, sym, &|sk| at(g.id, sk), &turns)
        };
        let stretched = |fid: Option<&i64>, m: &Mesh| -> Mesh {
            let sk = match fid.and_then(|i| self.forms2.get(i)).map(|g| &g.kind) {
                Some(Kind::Revolution { sketch, .. }) => Some(*sketch),
                Some(_) => None,
                None => fid.and_then(|i| self.sketch_of.get(i)).copied(),
            };
            fid.zip(sk).map_or_else(|| stretch.clone().unwrap_or_default(), |(i, sk)| at(*i, sk)).mesh(m)
        };
        let resized = stretch.is_some() || split.is_some() || !turns.is_empty();
        // (None: one only stretches, it would no longer meet the solids rebuilt)
        let voids: Option<Vec<Mesh>> = self.voids.get(&f).filter(|_| resized).map_or(&[][..], |v| v).iter().map(|(i, _)| swept(Some(i))).collect();
        let at_size = |fid: Option<&i64>, m: &Mesh| -> Mesh {
            let mut r = if !resized {
                m.clone()
            } else if let Some((voids, mut r)) = voids.as_ref().zip(swept(fid)) {
                r.cut(voids.iter());
                r
            } else {
                stretched(fid, m)
            };
            if m.pos.len() == r.pos.len() {
                sh.round(f, sym, m, &mut r);
            }
            r
        };
        let mut parts: Vec<Mesh> = own
            .iter()
            .enumerate()
            .map(|(k, m)| match src.get(k) {
                // hidden by a family parameter for this type
                Some(&fid) if !sh.form_shows(fid, sym, given) => Mesh::default(),
                fid => at_size(fid, m),
            })
            .collect();
        // its arrays at the type's count: the first member where the type puts it, the others
        // each a step from the last
        for (label, num, groups) in sh.arrays.get(&f).map_or(&[][..], |v| v) {
            let Some(n) = sh.int_of(sym, given, *label).filter(|n| n != num && (1..=1000).contains(n)) else { continue };
            let of = |g: &i64| -> Vec<usize> { (0..src.len().min(own.len())).filter(|&k| sh.group_of.get(&src[k]) == Some(g)).collect() };
            let mid = |ks: &[usize]| -> Option<V3> {
                let (lo, hi) = own[*ks.first()?].bbox()?;
                Some(std::array::from_fn(|a| (lo[a] as f64 + hi[a] as f64) * 0.5 / FEET))
            };
            let members: Vec<Vec<usize>> = groups.iter().map(of).collect();
            let Some((first, step)) = members.first().and_then(|m| mid(m)).zip(members.get(1).and_then(|m| mid(m))).map(|(p, q)| (p, sub(q, p))) else { continue };
            // (along an axis of the family)
            let Some(a) = (0..3).find(|&a| step[a].abs() > 1e-6 && (0..3).all(|b| b == a || step[b].abs() < 1e-6)) else { continue };
            let size = members[0].iter().map(|&k| own[k].pos.len()).sum::<usize>();
            if size * n as usize > CAP {
                continue;
            }
            let base = stretch.clone().unwrap_or_default();
            for &k in &members[0] {
                let mut all = Mesh::default();
                for i in 0..n {
                    let mut st = base.clone();
                    st.0[a] = vec![(first[a], base.map(a, first[a]) + step[a] * i as f64)];
                    append(&mut all, &st.mesh(&own[k]), &Trf::new([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0], [0.0; 3]));
                }
                parts[k] = if parts[k].tri.is_empty() { Mesh::default() } else { all };
            }
            for &k in members[1..].iter().flatten() {
                parts[k] = Mesh::default();
            }
        }
        for (fid, m) in self.extra.get(&f).map_or(&[][..], |v| v) {
            if sh.form_shows(*fid, sym, given) {
                parts.push(at_size(Some(fid), m));
            }
        }
        parts.extend(inner.iter().enumerate().map(|(k, m)| match (&stretch, sized.get(&k)) {
            (None, _) => m.clone(),
            (Some(st), None) => st.mesh(m),
            (Some(st), Some(&o)) => {
                let mut q = Mesh::default();
                append(&mut q, m, &Trf::new([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0], sub(st.apply(o), o)));
                q
            }
        }));
        let boxes = parts.iter().map(|m| m.bbox()).collect();
        let r = Sized::new((parts, boxes, stretch));
        // (a flipped instance's own type serves it alone)
        if depth > 0 || key.1 == 0 {
            self.done.insert(key, r.clone());
        }
        r
    }
}

impl Shapes {
    /// Element classes read.
    const CLASSES: [&'static str; 47] = [
        "ConnectorElem",
        "ParamElemFamily",
        "MaterialElem",
        "ContFooting",
        "Rebar",
        "RebarInSystem",
        "RebarSystem",
        "RebarBarType",
        "SiteSurface",
        "Roof",
        "TopRail",
        "HandRail",
        "BaseRailing",
        "StairsRun",
        "StairsLanding",
        "PartMaker",
        "ProfileRoof",
        "SWall",
        "Floor",
        "Ceiling",
        "BuildingPad",
        "RoofSoffit",
        "Toposolid",
        "ExtrusionElem",
        "RevolutionElem",
        "SweepElem",
        "BlendElem",
        "SweptBlendElem",
        "AngularDim",
        "RadialDim",
        "Family",
        "FamilyInstance",
        "FamilySymbol",
        "VarSketch",
        "Sketch",
        "SketchPlane",
        "Path3d",
        "SysMullionFamSym",
        "StairsSupport",
        "FilledRegion",
        "FormElem",
        "RefPlane",
        "Pattern",
        "Alignment",
        "CurveElem",
        "LinearDimString",
        "Level",
    ];

    /// Element classes read, by tag.
    pub fn wants(s: &Schema) -> Vec<bool> {
        let mut want = vec![false; 65536];
        for c in Self::CLASSES {
            if let Some(t) = s.tag_of(c) {
                want[t as usize] = true;
            }
        }
        for &t in s.classes.keys() {
            if s.isa(t, "RbsSingleCurve") || s.name(t).starts_with("RbsFlex") || INSULATION.iter().any(|c| s.isa(t, c)) || INSULATION_TYPES.contains(&s.name(t)) {
                want[t as usize] = true;
            }
        }
        want
    }

    /// One decoded element (of a class in [`Self::wants`]).
    pub fn take(&mut self, s: &Schema, t: u16, tr: &Tree) {
        // a member of a group type not placed: not drawn
        if tr.root.int("m_unplacedOwnerId").unwrap_or(-1) != -1 {
            return;
        }
        let placed = tr.root.int("m_famId").is_none_or(|f| f <= 0);
        for c in tr.objs.iter().filter(|o| placed && s.name(o.tag) == "Connector") {
            let to: Vec<(i64, i64)> = c.list("m_arrRefs").iter().filter_map(|r| Some((r.int("m_id")?, r.int("m_nIndex")?))).collect();
            if let (false, Some(i)) = (to.is_empty(), c.int("m_nIndex")) {
                self.joints.insert((tr.id, i), to);
            }
        }
        if let Some(c) = INSULATION.iter().find(|c| s.isa(t, c)) {
            self.insulation(tr, *c == "RbsDuctLining");
        } else if INSULATION_TYPES.contains(&s.name(t)) {
            self.insulation_mats.extend(tr.root.int("m_renderStyleId").filter(|m| *m > 0).map(|m| (tr.id, m)));
        } else if s.isa(t, "RbsSingleCurve") || s.name(t).starts_with("RbsFlex") {
            self.mep_curve(s, s.name(t), tr);
        } else {
            self.element(s, s.name(t), tr)
        }
    }

    pub fn partition(&mut self, s: &Schema, d: &[u8], w: usize) {
        let want = Self::wants(s);
        elements(s, d, w, &|t| want[t as usize], |_, t, _, tr| {
            self.take(s, t, &tr)
        });
    }

    /// `/Global/ContentDocuments`: one segment per family document stored in the project
    /// (`ContentMarker`, `ContentKey` GUID, size), whose root element id (the `m_famId` of the
    /// document's elements) follows the `NOBLE_SecondaryDataStorage` tag:
    /// `[tag] [root id] [-1] 01 00 00 00`.
    pub fn content_docs(&mut self, s: &Schema, d: &[u8]) {
        let (Some(cm), Some(ck), Some(ns)) = (
            s.tag_of("ContentMarker"),
            s.tag_of("ContentKey"),
            s.tag_of("NOBLE_SecondaryDataStorage"),
        ) else {
            return;
        };
        let mut head = cm.to_le_bytes().to_vec();
        head.extend([0xff; 4]);
        head.extend(ck.to_le_bytes());
        head.extend([0xff; 4]);
        let starts: Vec<usize> = d
            .windows(head.len())
            .enumerate()
            .filter(|(_, w)| *w == &head[..])
            .map(|(i, _)| i)
            .collect();
        let tag = ns.to_le_bytes();
        for (n, &p) in starts.iter().enumerate() {
            let end = starts.get(n + 1).copied().unwrap_or(d.len());
            if p + 28 > end {
                continue;
            }
            let guid: [u8; 16] = d[p + 12..p + 28].try_into().unwrap();
            let seg = &d[p + 28..end];
            let root = seg
                .windows(2)
                .enumerate()
                .filter(|(_, w)| *w == tag)
                .find_map(|(k, _)| {
                    [8usize, 4].into_iter().find_map(|w| {
                        let a = k + 2;
                        let b = seg.get(a..a + 2 * w + 4)?;
                        if !b[w..2 * w].iter().all(|&x| x == 0xff) || b[2 * w..] != [1, 0, 0, 0] {
                            return None;
                        }
                        let mut v = [0u8; 8];
                        v[..w].copy_from_slice(&b[..w]);
                        let id = i64::from_le_bytes(v);
                        (id > 0 && id < 1 << 40).then_some(id)
                    })
                });
            if let Some(r) = root {
                self.content.insert(guid, r);
            }
        }
    }

    /// How the geometry of family document `root` fits type `sym` of instance `inst` (see
    /// `Stretch`). `solid`: the box of the family's solids (feet, family frame): the extents
    /// of the type (its left … top references held by no plane) count where the solids reach
    /// them. `doc_ext`: by family document, the extents of a type of the document's own sizes,
    /// once looked for among `types` (the family's types: id, faces).
    fn stretch_for(
        &self,
        inst: i64,
        root: i64,
        sym: i64,
        solid: Option<(V3, V3)>,
        own: &[Mesh],
        doc_ext: &mut HashMap<i64, Option<Vec<Option<f64>>>>,
        types: &dyn Fn(i64) -> Vec<i64>,
    ) -> Fitted {
        let (Some(faces), Some(planes)) = (self.sym_faces.get(&sym), self.ref_planes.get(&root)) else { return Fitted::default() };
        let axis = |(o, n): (V3, V3)| -> Option<(usize, f64)> {
            (0..3).find(|&a| n[a].abs() > 0.999).map(|a| (a, o[a]))
        };
        let named = |k: i64| (0..=8).contains(&k);
        if faces.len() != 9 + planes.iter().filter(|p| !named(p.1)).count() {
            return Fitted::default();
        }
        let mut by_kind: [Option<(V3, V3)>; 9] = [None; 9];
        for p in planes.iter().filter(|p| named(p.1)) {
            by_kind[p.1 as usize] = Some((p.2, p.3));
        }
        // each plane of the document and its face in a type
        let pairs = |faces: &[Option<(V3, V3)>]| -> Vec<((V3, V3), (V3, V3))> {
            let named_pairs = by_kind.iter().zip(faces).filter_map(|(d, t)| Some(((*d)?, (*t)?)));
            let rest = planes.iter().filter(|p| !named(p.1)).zip(&faces[9..]).filter_map(|(p, t)| Some(((p.2, p.3), (*t)?)));
            named_pairs.chain(rest).collect()
        };
        let mine = pairs(faces);
        // the extents of a type of the document's sizes (all its planes where the document's are)
        let ext = doc_ext.entry(root).or_insert_with(|| {
            types(root).into_iter().filter_map(|t| self.sym_faces.get(&t)).filter(|f| f.len() == faces.len()).find(|f| {
                pairs(f).iter().all(|(d, t)| match (axis(*d), axis(*t)) {
                    (Some((a, x)), Some((b, y))) => a == b && (x - y).abs() < 1e-5,
                    _ => true,
                })
            }).map(|f| f[..9].iter().map(|t| t.and_then(axis).map(|(_, x)| x)).collect())
        });
        // whether a plane of the document holds a solid, by a side or its middle
        let holds = |(o, n): (V3, V3)| {
            axis((o, n)).is_none_or(|(a, x)| {
                own.iter().filter_map(|m| m.bbox()).any(|(lo, hi)| {
                    let (lo, hi) = (lo[a] as f64 / FEET, hi[a] as f64 / FEET);
                    [lo, hi, (lo + hi) * 0.5].iter().any(|v| (v - x).abs() < 1e-3)
                })
            })
        };
        let build = |sg: [f64; 3], only: bool| -> Option<Stretch> {
            let mut axes: [Vec<(f64, f64)>; 3] = Default::default();
            for (d, t) in &mine {
                if only && !holds(*d) {
                    continue;
                }
                if let (Some((a, x)), Some((b, y))) = (axis(*d), axis(*t)) {
                    if a == b {
                        axes[a].push((x, y * sg[a]));
                    }
                }
            }
            // the sides of the solids no plane holds: as the type's extents
            if let (Some(ext), Some((lo, hi))) = (ext.as_ref(), solid) {
                for k in [0, 2, 3, 5, 6, 8] {
                    let a = k / 3;
                    let side = if k % 3 == 0 { lo[a] } else { hi[a] };
                    let (Some(Some(d)), Some(Some(t))) = (ext.get(k), faces.get(k)) else { continue };
                    if by_kind[k].is_some() || (d - side).abs() > 1e-3 || axes[a].iter().any(|(x, _)| (x - d).abs() < 1e-6) {
                        continue;
                    }
                    if let Some((b, y)) = axis(*t) {
                        if b == a {
                            axes[a].push((*d, y * sg[a]));
                        }
                    }
                }
            }
            Stretch::new(axes)
        };
        // a flipped instance's own type is flipped with it: its faces unflipped (taking the
        // reading whose planes move least)
        // (planes that cross in the type, a grating's clips set from both ends: those that hold
        // a solid of the family)
        let mut best = build([1.0; 3], false).or_else(|| build([1.0; 3], true));
        if let Some(sg) = self.inst_signs.get(&inst) {
            if let Some(b) = build(*sg, false).or_else(|| build(*sg, true)) {
                if best.as_ref().is_none_or(|a| b.amount() < a.amount()) {
                    best = Some(b);
                }
            }
        }
        let moves = |sg: [f64; 3]| -> Moves {
            let to = |p: &(i64, i64, V3, V3), k: usize| {
                let ((a, x), (b, y)) = (axis((p.2, p.3))?, axis((*faces.get(k)?)?)?);
                (a == b).then_some((p.0, (a, x, y * sg[a])))
            };
            let named_planes = planes.iter().filter(|p| named(p.1)).filter_map(|p| to(p, p.1 as usize));
            named_planes.chain(planes.iter().filter(|p| !named(p.1)).enumerate().filter_map(|(i, p)| to(p, 9 + i))).collect()
        };
        let far = |m: &Moves| m.values().map(|(_, x, y)| (x - y).abs()).sum::<f64>();
        let mut mv = moves([1.0; 3]);
        if let Some(m) = self.inst_signs.get(&inst).map(|sg| moves(*sg)).filter(|m| far(m) < far(&mv)) {
            mv = m;
        }
        // (or a side of the solids crosses them)
        let split = build([1.0; 3], false).is_none() || mv.values().any(|p| mv.values().any(|q| p.0 == q.0 && (p.1 < q.1 + 1e-6 && p.2 > q.2 + 1e-6)));
        Fitted { all: best.filter(|s| s.amount() > 1e-6), split: split.then_some(mv) }
    }

    /// The reference planes sketch or path `sk` follows: those its curves are aligned to (a
    /// path's: also those of the sketch's curves it was picked on) and the one it lies on.
    fn planes_of_sketch(&self, sk: i64, on: &HashMap<i64, i64>, out: &mut Vec<i64>) {
        let host = |sk: i64| self.plane_host.get(self.sketch_plane_id.get(&sk)?).copied();
        out.extend(host(sk));
        for c in self.sketch_curves.get(&sk).map_or(&[][..], |v| v) {
            let src = self.curve_src.get(c);
            out.extend(src.and_then(|c| host(*on.get(c)?)));
            for c in [Some(c), src].into_iter().flatten() {
                out.extend(self.aligned.get(c).map_or(&[][..], |v| v));
            }
        }
    }

    /// Makes the types nested families take in their hosts' types where the file has none of
    /// those sizes: each formula worked out from the lengths the host gives, the planes moved to
    /// their dimensions. `fams`: the family document of each type.
    fn size_nested(&mut self, fams: &HashMap<i64, i64>, nested: &HashMap<i64, Vec<(i64, i64, i64, Trf)>>) {
        let mut hosts: Vec<(i64, i64, u32)> = self.instances.iter().filter(|i| i.2 <= 0).filter_map(|i| Some((i.1, *fams.get(&i.1)?, 0))).collect();
        let mut seen: crate::det::HashSet<i64> = Default::default();
        let mut made: HashMap<(i64, Vec<(i64, i64)>), i64> = HashMap::default();
        while let Some((sym, f, depth)) = hosts.pop() {
            if depth >= 4 || !seen.insert(sym) {
                continue;
            }
            for (n, nsym, nf, _) in nested.get(&f).map_or(&[][..], |v| v) {
                let Some(own) = self.sym_lengths.get(nsym) else { continue };
                // (its own parameters, and its type's)
                let given: Vec<(i64, f64)> = [n, nsym].into_iter().filter_map(|i| self.sym_driven.get(i)).flatten().filter_map(|&(p, q)| Some((q, self.length_of(sym, p)?))).filter(|(q, v)| *v != 0.0 && own.get(q).is_some_and(|o| *o != 0.0 && (o - v).abs() > 1e-6)).collect();
                if given.is_empty() {
                    hosts.push((*nsym, *nf, depth + 1));
                    continue;
                }
                let key = (*nsym, given.iter().map(|(q, v)| (*q, (v * 1e6).round() as i64)).collect());
                let new = made.len() as i64;
                let v = *made.entry(key).or_insert(-1000 - new);
                if !self.sym_lengths.contains_key(&v) {
                    self.make_type(v, *nsym, *nf, &given);
                }
                self.nested_type.insert((sym, *n), v);
                hosts.push((v, *nf, depth + 1));
            }
        }
    }

    /// Type `v` of family document `root`: type `sym` given other lengths.
    fn make_type(&mut self, v: i64, sym: i64, root: i64, given: &[(i64, f64)]) {
        let mut lengths = self.sym_lengths.get(&sym).cloned().unwrap_or_default();
        let mut ints = self.sym_ints.get(&sym).cloned().unwrap_or_default();
        lengths.extend(given.iter().copied());
        let none = Default::default();
        let tables = self.symbols.get(&sym).and_then(|s| self.size_tables.get(&s.1)).unwrap_or(&none);
        let formulas = self.formulas.get(&sym).map_or(&[][..], |f| f);
        // (a formula may use another's result: until nothing changes)
        for _ in 0..12 {
            let mut same = true;
            for (p, e) in formulas {
                // (a yes/no or a whole number is kept apart from the lengths)
                let of = |q: i64| lengths.get(&q).copied().filter(|x| *x != 0.0).or_else(|| ints.get(&q).map(|i| *i as f64)).or_else(|| lengths.get(&q).copied());
                let Some(x) = e.value(&of, tables) else { continue };
                let whole = ints.get(p).is_some_and(|i| *i != 0) || (lengths.get(p) == Some(&0.0) && matches!(e, Expr::Binary(6..=8, _) | Expr::Call(11..=13, _)));
                if of(*p).is_some_and(|o| (o - x).abs() < 1e-9) {
                    continue;
                }
                same = false;
                if whole {
                    ints.insert(*p, x.round() as i64);
                } else {
                    lengths.insert(*p, x);
                }
            }
            if same {
                break;
            }
        }
        if let Some(faces) = self.sym_faces.get(&sym).and_then(|f| self.place_planes(root, f, &lengths)) {
            self.sym_faces.insert(v, faces);
        }
        if let Some(s) = self.symbols.get(&sym).copied() {
            self.symbols.insert(v, s);
        }
        self.sym_lengths.insert(v, lengths);
        self.sym_ints.insert(v, ints);
    }

    /// The reference faces `faces` of a type of family document `root`, moved to the lengths
    /// `lengths` of another: from the planes through the family's origin on, each plane as its
    /// dimensions to those placed put it; those no dimension reaches stay.
    fn place_planes(&self, root: i64, faces: &[Option<(V3, V3)>], lengths: &HashMap<i64, f64>) -> Option<Vec<Option<(V3, V3)>>> {
        let planes = self.ref_planes.get(&root)?;
        let named = |k: i64| (0..=8).contains(&k);
        if faces.len() != 9 + planes.iter().filter(|p| !named(p.1)).count() {
            return None;
        }
        let axis = |n: V3| (0..3).find(|&a| n[a].abs() > 0.999);
        // each plane: its face, its axis, its place in the document, its new one once known
        let mut rest = 8;
        let mut at: HashMap<i64, (usize, usize, f64, Option<f64>)> = HashMap::default();
        for p in planes {
            let k = if named(p.1) { p.1 as usize } else { rest += 1; rest };
            let (Some(a), Some(Some((o, n)))) = (axis(p.3), faces.get(k)) else { continue };
            if axis(*n) == Some(a) {
                at.insert(p.0, (k, a, p.2[a], (p.2[a].abs() < 1e-6 && o[a].abs() < 1e-6).then_some(0.0)));
            }
        }
        // (a family's level stays)
        for d in self.plane_dims.get(&root)?.iter().flat_map(|d| &d.planes) {
            if let Some(z) = self.fam_levels.get(d) {
                at.insert(*d, (usize::MAX, 2, *z, Some(*z)));
            }
        }
        let value = |p: i64| -> Option<f64> {
            let name = self.param_names.get(&p)?;
            lengths.iter().find(|(q, _)| self.param_names.get(q) == Some(name)).map(|(_, v)| *v)
        };
        let dims: Vec<&PlaneDim> = self.plane_dims.get(&root)?.iter().filter(|d| d.planes.len() > 1 && d.planes.iter().all(|p| at.contains_key(p))).collect();
        // the length between two planes a parameter labels
        let span = |a: i64, b: i64| dims.iter().find(|d| d.label.is_some() && (d.planes == [a, b] || d.planes == [b, a])).and_then(|d| value(d.label?));
        loop {
            let mut found: Vec<(i64, f64)> = Vec::new();
            for d in &dims {
                let ps: Vec<(i64, f64, Option<f64>)> = d.planes.iter().map(|p| (*p, at[p].2, at[p].3)).collect();
                let (first, last) = (ps[0], ps[ps.len() - 1]);
                let Some(&(_, x0, Some(y0))) = ps.iter().find(|p| p.2.is_some()) else { continue };
                if ps.iter().all(|p| p.2.is_some()) {
                    continue;
                }
                // how far each goes for a step of the document's
                let scale = if d.equal && ps.len() > 2 {
                    let two = ps.iter().find_map(|p| p.2.filter(|_| (p.1 - x0).abs() > 1e-6).map(|y| (y - y0) / (p.1 - x0)));
                    two.or_else(|| span(first.0, last.0).map(|v| v / (last.1 - first.1).abs()))
                } else if let (Some(v), 2) = (d.label.and_then(value), ps.len()) {
                    Some(v / (last.1 - first.1).abs())
                } else if d.locked && d.label.is_none() {
                    Some(1.0)
                } else {
                    None
                };
                // (planes at one place in the document: which side is not known)
                let Some(k) = scale.filter(|k| k.is_finite()) else { continue };
                found.extend(ps.iter().filter(|p| p.2.is_none()).map(|p| (p.0, y0 + (p.1 - x0) * k)));
            }
            if found.is_empty() {
                break;
            }
            for (p, y) in found {
                let e = at.get_mut(&p)?;
                e.3 = e.3.or(Some(y));
            }
        }
        // (the extents no plane holds are not known)
        let mut out = faces.to_vec();
        for k in 0..9 {
            if !planes.iter().any(|p| p.1 == k as i64) {
                out[k] = None;
            }
        }
        for (k, a, _, y) in at.into_values() {
            if let (Some(Some(f)), Some(y)) = (out.get_mut(k), y) {
                f.0[a] = y;
            }
        }
        Some(out)
    }

    /// Whether family form `id` is read: shown, or hidden by default but shown by a family
    /// parameter for some types (kept with that parameter, see `form_shown`).
    fn keep_form(&mut self, id: i64, tr: &Tree, s: &Schema) -> bool {
        let Some(shown) = family_shown(tr, s) else { return false };
        if shown.1 != -1 {
            self.form_shown.insert(id, shown);
        }
        shown.0 || shown.1 != -1
    }

    /// Whether family form (or nested instance) `fid` shows in a family instance of type `sym`:
    /// the value of the family parameter driving its visibility, else its own.
    fn form_shows(&self, fid: i64, sym: i64, given: &[(i64, i64)]) -> bool {
        let Some(&(def, p)) = self.form_shown.get(&fid) else { return true };
        self.int_of(sym, given, p).map_or(def, |v| v != 0)
    }

    /// The integer value (yes/no…) of family parameter `p` in type `sym` (matched by name):
    /// the one its host gives it (`given`), else the type's.
    fn int_of(&self, sym: i64, given: &[(i64, i64)], p: i64) -> Option<i64> {
        let name = self.param_names.get(&p)?;
        let named = |q: &i64| self.param_names.get(q) == Some(name);
        given.iter().find(|(q, _)| named(q)).map(|(_, v)| *v).or_else(|| self.sym_ints.get(&sym)?.iter().find(|(q, _)| named(q)).map(|(_, v)| *v))
    }

    /// The integer values that a host of type `sym` gives the parameters of its nested instance
    /// `n` of type `nsym`, where they are not that type's.
    fn given(&self, sym: i64, given: &[(i64, i64)], n: i64, nsym: i64) -> Vec<(i64, i64)> {
        let own = self.sym_ints.get(&nsym);
        let l = self.sym_driven.get(&n).map_or(&[][..], |v| v);
        l.iter().filter_map(|&(p, q)| Some((q, self.int_of(sym, given, p)?))).filter(|(q, v)| own.and_then(|o| o.get(q)).is_some_and(|o| o != v)).collect()
    }

    /// The material of a solid of nested instance `n` of type `nsym`, as its host sees it: the
    /// host's parameter driving the nested one's (matched by name), else the instance's own
    /// value, else its type's.
    fn hosted(&self, m: Mat, n: i64, nsym: i64) -> Mat {
        let Mat::Param(p) = m else { return m };
        let name = self.param_names.get(&p);
        let same = |q: i64| q == p || (name.is_some() && self.param_names.get(&q) == name);
        let driven = [n, nsym].iter().filter_map(|i| self.sym_driven.get(i)).flatten().find(|d| same(d.1)).map(|d| Mat::Param(d.0));
        driven.or_else(|| [n, nsym].iter().filter_map(|i| self.elem_values.get(i)).flatten().find(|v| same(*v.0)).map(|v| Mat::Elem(*v.1))).unwrap_or(m)
    }

    /// The arcs of family document `fam`'s sweep paths whose angle type `sym` changes, their
    /// sketches moved by `at` (path sketch).
    fn turns(&self, forms: &[&Form2], sym: i64, at: &dyn Fn(i64, i64) -> Stretch) -> Vec<Turn> {
        let lines = |path: i64| {
            let ids = self.sketch_curves.get(&path).map_or(&[][..], |v| v).iter().filter_map(|c| self.curve_src.get(c));
            self.sketches.get(&path).map_or(&[][..], |k| &k.exact[..]).iter().zip(ids)
        };
        let mut out: Vec<Turn> = Vec::new();
        let paths = || forms.iter().filter_map(|f| match f.kind {
            Kind::Sweep { path, .. } | Kind::SweptBlend { path, .. } => Some((*f, path)),
            _ => None,
        });
        for (f, path) in paths() {
            for e in self.sketches.get(&path).map_or(&[][..], |k| &k.exact[..]) {
                let Exact::Arc { c, x, y, r, t0, t1 } = *e else { continue };
                if self.arc_angle(f.fam, sym, (t1 - t0).abs()).is_none() {
                    continue;
                }
                let st = at(f.id, path);
                let axis = cross(x, y);
                let frame = |c: V3, p: V3| -> Option<[V3; 3]> {
                    let u = norm(sub(p, c))?;
                    Some([p, mul(cross(axis, u), (t1 - t0).signum()), u])
                };
                let end = add(c, add(mul(x, r * t1.cos()), mul(y, r * t1.sin())));
                let Some(&p) = e.stretched(&st, &|a| self.arc_angle(f.fam, sym, a), &|c, r| self.arc_radius(f.fam, sym, c, r)).last() else { continue };
                let (Some(doc), Some(new)) = (frame(c, end), frame(st.apply(c), p)) else { continue };
                if out.iter().any(|t| dot(sub(t.doc[0], end), sub(t.doc[0], end)) < 1e-12) {
                    continue;
                }
                out.push(Turn { doc, new, along: Vec::new() });
            }
        }
        for t in &mut out {
            // the lines past it, end to end, at their labelled lengths
            let mut on: Vec<(f64, f64, f64)> = paths()
                .flat_map(|(_, p)| lines(p))
                .filter_map(|(e, id)| {
                    let Exact::Line(a, b) = *e else { return None };
                    let (a, b) = (t.past(a)?, t.past(b)?);
                    let l = self.labelled_lines.get(id).and_then(|p| self.length_of(sym, *p));
                    Some((a.min(b), a.max(b), l.unwrap_or((a - b).abs())))
                })
                .collect();
            on.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
            t.along.push((0.0, 0.0));
            for (a, b, l) in on {
                let &(s, n) = t.along.last().unwrap();
                if (a - s).abs() < 1e-6 && b > a + 1e-6 {
                    t.along.push((b, n + l));
                }
            }
        }
        out
    }

    /// Sweep `f` rebuilt for type `sym`'s sizes: its path moved by `st` (its arcs kept round,
    /// their radius from their moved centre and ends), its profile family's sizes as the
    /// parameters of `sym` drive them (a profile sketch moved by `st`). None when its path is
    /// not made of lines and arcs.
    fn resweep(&self, f: &Form2, sym: i64, at: &dyn Fn(i64) -> Stretch, turns: &[Turn]) -> Option<Mesh> {
        let moved = |e: &Exact, st: &Stretch| match *e {
            Exact::Line(a, b) => turns.iter().find_map(|t| t.line(a, b)),
            _ => None,
        }
        .unwrap_or_else(|| e.stretched(st, &|a| self.arc_angle(f.fam, sym, a), &|c, r| self.arc_radius(f.fam, sym, c, r)));
        if let Kind::Blend { first, second } = f.kind {
            let mut sk: Vec<(&i64, &SketchData)> = self.sketches.iter().filter(|(_, d)| d.user == f.id).collect();
            sk.sort_by_key(|(id, _)| **id);
            let [(ia, a), (ib, b)] = sk[..] else { return None };
            let n = sketch_frame(a.plane, &loops_from(&a.curves).0)?.n;
            // each end raised to its place, then moved with the planes its sketch follows
            let end = |i: i64, d: &SketchData, up: f64| {
                let (st, up) = (at(i), mul(n, up));
                SketchData {
                    user: d.user,
                    plane: d.plane.map(|(o, x, y)| (st.apply(add(o, up)), x, y)),
                    curves: self.profile_curves((f.fam, i), sym, d, &st, up),
                    exact: Vec::new(),
                }
            };
            let mut m = blend(&end(*ia, a, first), &end(*ib, b, second), 0.0, 0.0)?;
            m.runs = vec![(0, f.mat)];
            m.vis = vec![(0, f.vis)];
            m.cats = vec![(0, if f.cat > 0 { crate::rvt_annot::scoped(f.fam, f.cat) } else { -1 })];
            return Some(m);
        }
        if let Kind::Revolution { sketch, a0, a1 } = f.kind {
            // (its profile moved, then turned: the circles stay round)
            let (d, st) = (self.sketches.get(&sketch)?, at(sketch));
            let d = SketchData {
                user: d.user,
                plane: d.plane.map(|(o, x, y)| (st.apply(o), x, y)),
                curves: d.curves.iter().map(|c| c.iter().map(|p| st.apply(*p)).collect()).collect(),
                exact: Vec::new(),
            };
            let mut m = revolution(&d, a0, a1)?;
            m.runs = vec![(0, f.mat)];
            m.vis = vec![(0, f.vis)];
            m.cats = vec![(0, if f.cat > 0 { crate::rvt_annot::scoped(f.fam, f.cat) } else { -1 })];
            return Some(m);
        }
        if let Kind::SweptBlend { path, mut ends } = f.kind {
            let b = self.sketches.get(&path)?;
            if b.exact.is_empty() {
                return None;
            }
            // its profiles' offsets the family's parameters drive (x, y of the first, the second)
            for &(p, prop) in self.sym_driven.get(&f.id).map_or(&[][..], |v| v) {
                let k = match prop { -1001822 => (0, 0), -1001823 => (0, 1), -1001827 => (1, 0), -1001828 => (1, 1), _ => continue };
                if let Some(v) = self.length_of(sym, p) {
                    ends[k.0].2[k.1] = v;
                }
            }
            let st = &at(path);
            let path2 = SketchData { user: b.user, plane: None, curves: b.exact.iter().map(|e| moved(e, st)).collect(), exact: Vec::new() };
            let mut m = self.swept_blend(&path2, ends, Some(sym), Some(at))?;
            m.runs = vec![(0, f.mat)];
            m.vis = vec![(0, f.vis)];
            m.cats = vec![(0, if f.cat > 0 { crate::rvt_annot::scoped(f.fam, f.cat) } else { -1 })];
            return Some(m);
        }
        let Kind::Sweep { profile, path, sym: psym, off, flip } = f.kind else { return None };
        let b = self.sketches.get(&path)?;
        if b.exact.is_empty() {
            return None;
        }
        let st = &at(path);
        let path2 = SketchData { user: b.user, plane: None, curves: b.exact.iter().map(|e| moved(e, st)).collect(), exact: Vec::new() };
        let a = match self.sketches.get(&profile) {
            Some(a) => self.carried(f.fam, sym, (profile, a), b, st).unwrap_or_else(|| {
                let st = at(profile);
                SketchData {
                    user: a.user,
                    plane: a.plane.map(|(o, x, y)| (st.apply(o), x, y)),
                    curves: self.profile_curves((f.fam, profile), sym, a, &st, [0.0; 3]),
                    exact: Vec::new(),
                }
            }),
            None => {
                let loops = self.sym_profile.get(&psym)?;
                let [sx, sy] = self.profile_scale(psym, sym, loops);
                let loops: Vec<Vec<V3>> = loops.iter().map(|l| l.iter().map(|q| [q[0] * sx, q[1] * sy, q[2]]).collect()).collect();
                profile_on_path(&loops, off, flip, &path2)?
            }
        };
        let mut m = sweep(&a, &path2)?;
        m.runs = vec![(0, f.mat)];
        m.vis = vec![(0, f.vis)];
        m.cats = vec![(0, if f.cat > 0 { crate::rvt_annot::scoped(f.fam, f.cat) } else { -1 })];
        Some(m)
    }

    /// Profile `a` drawn inside an arc of path `path` whose angle type `sym` changes: taken
    /// along to as far on the new arc, at its labelled radius.
    fn carried(&self, fam: i64, sym: i64, (id, a): (i64, &SketchData), path: &SketchData, st: &Stretch) -> Option<SketchData> {
        let (o, x, y) = a.plane?;
        let n = norm(cross(x, y))?;
        for e in &path.exact {
            let Exact::Arc { c, x: u, y: v, r, t0, t1 } = *e else { continue };
            let Some(angle) = self.arc_angle(fam, sym, (t1 - t0).abs()).filter(|a| (a - (t1 - t0).abs()).abs() > 1e-6) else { continue };
            let axis = cross(u, v);
            // where the arc crosses the profile's plane at a right angle, between its ends
            for s in [1.0, -1.0] {
                let Some(e0) = norm(mul(cross(n, axis), s)) else { continue };
                let p = add(c, mul(e0, r));
                let t = (dot(e0, v).atan2(dot(e0, u)) - t0) * (t1 - t0).signum();
                let part = t.rem_euclid(std::f64::consts::TAU) / (t1 - t0).abs();
                if dot(sub(p, o), n).abs() > 1e-6 || !(1e-6..1.0 - 1e-6).contains(&part) {
                    continue;
                }
                let new = e.stretched(st, &|a| self.arc_angle(fam, sym, a), &|c, r| self.arc_radius(fam, sym, c, r));
                let c2 = st.apply(c);
                let d = sub(*new.first()?, c2);
                let (sin, cos) = (part * angle * (t1 - t0).signum()).sin_cos();
                let p2 = add(c2, add(mul(d, cos), mul(cross(axis, d), sin)));
                let e2 = norm(sub(p2, c2))?;
                let turned = |q: V3| add(mul(e2, dot(q, e0)), add(mul(cross(axis, e2), dot(q, cross(axis, e0))), mul(axis, dot(q, axis))));
                let to = |q: V3| add(p2, turned(sub(q, p)));
                let curves = self.profile_curves((fam, id), sym, a, &Stretch::default(), [0.0; 3]);
                return Some(SketchData {
                    user: a.user,
                    plane: Some((to(o), turned(x), turned(y))),
                    curves: curves.iter().map(|l| l.iter().map(|q| to(*q)).collect()).collect(),
                    exact: Vec::new(),
                });
            }
        }
        None
    }

    /// The curves of profile `d`, sketch `id` of family document `fam`, raised by `up`, moved by `st`: its
    /// arcs about one centre (circles) at the radius a labelled dimension gives them in `sym`.
    fn profile_curves(&self, (fam, id): (i64, i64), sym: i64, d: &SketchData, st: &Stretch, up: V3) -> Vec<Vec<V3>> {
        let alone = |c: V3| d.exact.iter().all(|e| matches!(e, Exact::Arc { c: o, .. } if dot(sub(*o, c), sub(*o, c)) < 1e-12));
        let ids = self.sketch_curves.get(&id).map_or(&[][..], |v| v);
        // (the dimension is on one of a circle's arcs; an unplaced profile's is measured elsewhere)
        let on_curve = |r: f64| {
            let same = d.exact.iter().zip(ids).filter(|(e, _)| matches!(e, Exact::Arc { r: q, .. } if (q - r).abs() < 1e-6));
            let &(p, v) = same.map(|(_, id)| id).find_map(|id| self.labelled_arcs.get(id))?;
            Some(self.length_of(sym, p)? / v).filter(|k| *k > 1e-6 && k.is_finite())
        };
        let size = |i: usize| match *d.exact.get(i)? {
            Exact::Arc { c, r, .. } if d.exact.len() == d.curves.len() && alone(c) => Some((c, on_curve(r).or_else(|| Some(self.arc_radius(fam, sym, c, r)? / r))?)),
            _ => None,
        };
        let curve = |(i, l): (usize, &Vec<V3>)| match size(i) {
            Some((c, k)) => {
                let c2 = st.apply(add(c, up));
                l.iter().map(|p| add(c2, mul(sub(*p, c), k))).collect()
            }
            None => l.iter().map(|p| st.apply(add(*p, up))).collect(),
        };
        d.curves.iter().enumerate().map(curve).collect()
    }

    /// The length parameter `p` of a family document in type `sym` (matched by name).
    fn length_of(&self, sym: i64, p: i64) -> Option<f64> {
        let name = self.param_names.get(&p)?;
        self.sym_lengths.get(&sym)?.iter().find(|(q, _)| self.param_names.get(q) == Some(name)).map(|(_, v)| *v)
    }

    /// The angle type `sym` gives an arc of family document `fam` of angle `span` (radians)
    /// when an angle dimension of that angle is labelled by a parameter: that parameter's
    /// value in `sym` (matched by name).
    fn arc_angle(&self, fam: i64, sym: i64, span: f64) -> Option<f64> {
        if std::env::var_os("RVT_ANGLE_DEBUG").is_some() {
            eprintln!("ANGLE fam {fam} sym {sym} span {span} dims {:?}", self.labelled_angles.get(&fam));
        }
        let (p, _) = self.labelled_angles.get(&fam)?.iter().find(|(_, v)| (v.abs() - span).abs() < 1e-6)?;
        self.length_of(sym, *p)
    }

    /// The radius type `sym` gives an arc of family document `fam` of centre `c` and radius `r`
    /// when a labelled dimension measures it.
    fn arc_radius(&self, fam: i64, sym: i64, c: V3, r: f64) -> Option<f64> {
        let near = |d: &&(i64, f64, V3, f64)| (d.3 - r).abs() < 1e-6 && dot(sub(d.2, c), sub(d.2, c)) < 1e-12 && d.1 > 1e-6;
        let d = self.labelled_radii.get(&fam)?.iter().find(near)?;
        Some(r * self.length_of(sym, d.0)? / d.1).filter(|r| *r > 1e-6)
    }

    /// The circles of family document `fam`'s solid `m` that a labelled dimension sizes given
    /// type `sym`'s radius in `out`, the same solid moved to the type's planes (which leaves
    /// them ovals).
    fn round(&self, fam: i64, sym: i64, m: &Mesh, out: &mut Mesh) {
        let (Some(dims), Some(vals)) = (self.labelled_radii.get(&fam), self.sym_lengths.get(&sym)) else { return };
        let len = |v: V3| dot(v, v).sqrt();
        for k in 0..m.tubes.len() {
            let t = &m.tubes[k];
            let Some(n) = norm(sub(t.ends[1], t.ends[0])) else { continue };
            let off = |p: V3| {
                let q = sub(p, t.ends[0]);
                sub(q, mul(n, dot(q, n)))
            };
            let r = len(t.seam);
            let Some(d) = dims.iter().find(|d| (d.3 - r).abs() < 1e-6 && len(off(d.2)) < 1e-6) else { continue };
            let named = || {
                let name = self.param_names.get(&d.0)?;
                vals.iter().find(|(q, _)| self.param_names.get(q) == Some(name)).map(|(_, v)| *v)
            };
            let Some(v) = vals.get(&d.0).copied().or_else(named).filter(|v| *v > 1e-6 && d.1 > 1e-6) else { continue };
            let r2 = r * v / d.1;
            let (a, b) = (out.tubes[k].ends[0], out.tubes[k].ends[1]);
            let l = dot(sub(t.ends[1], t.ends[0]), n);
            for (p, q) in m.pos.iter().zip(out.pos.iter_mut()) {
                let p = p.map(|x| x as f64 / FEET);
                let o = off(p);
                if (len(o) - r).abs() < 1e-4 {
                    let at = add(a, mul(sub(b, a), dot(sub(p, t.ends[0]), n) / l));
                    *q = add(at, mul(o, r2 / len(o))).map(|x| (x * FEET) as f32);
                }
            }
            out.tubes[k].seam = mul(t.seam, r2 / r);
        }
    }

    /// A swept blend: its two profiles across the ends of `path` (a straight one), joined.
    /// `sym`: the host type giving the profile families' sizes; `st`: the stretch moving its
    /// profile sketches.
    fn swept_blend(&self, path: &SketchData, ends: [(i64, i64, [f64; 3], bool); 2], sym: Option<i64>, at: Option<&dyn Fn(i64) -> Stretch>) -> Option<Mesh> {
        let (pc, po) = loops_from(&path.curves);
        let p = po.first().or(pc.first())?;
        let t = norm(sub(*p.last()?, p[0]))?;
        let place = |(sk, psym, off, flip): (i64, i64, [f64; 3], bool), o: V3| -> Option<SketchData> {
            if let Some(a) = self.sketches.get(&sk) {
                return Some(match at.map(|at| at(sk)) {
                    Some(st) => SketchData {
                        user: a.user,
                        plane: a.plane.map(|(o, x, y)| (st.apply(o), x, y)),
                        curves: a.curves.iter().map(|c| c.iter().map(|q| st.apply(*q)).collect()).collect(),
                        exact: Vec::new(),
                    },
                    None => SketchData { user: a.user, plane: a.plane, curves: a.curves.clone(), exact: Vec::new() },
                });
            }
            let loops = self.sym_profile.get(&psym)?;
            let [sx, sy] = sym.map_or([1.0; 2], |s| self.profile_scale(psym, s, loops));
            let loops: Vec<Vec<V3>> = loops.iter().map(|l| l.iter().map(|q| [q[0] * sx, q[1] * sy, q[2]]).collect()).collect();
            profile_at(&loops, off, flip, o, t)
        };
        let a = place(ends[0], p[0])?;
        let b = place(ends[1], *p.last()?)?;
        blend(&a, &b, 0.0, 0.0)
    }

    /// How a profile family's loops grow for type `sym` of its host: along its x and y, the
    /// ratio of the value `sym` gives each parameter of the host driving one of the profile's
    /// to the profile's own (the side it sizes: the one of its length, else by its name).
    fn profile_scale(&self, psym: i64, sym: i64, loops: &[Vec<V3>]) -> [f64; 2] {
        let mut sc = [1.0; 2];
        let (Some(driven), Some(own), Some(mine)) = (self.sym_driven.get(&psym), self.sym_lengths.get(&psym), self.sym_lengths.get(&sym)) else {
            return sc;
        };
        let ext = |a: usize| {
            let hi = loops.iter().flatten().map(|p| p[a]).fold(f64::NEG_INFINITY, f64::max);
            let lo = loops.iter().flatten().map(|p| p[a]).fold(f64::INFINITY, f64::min);
            hi - lo
        };
        let (ex, ey) = (ext(0), ext(1));
        let round = is_round(loops);
        for (i, (host, p)) in driven.iter().enumerate() {
            let (Some(&v0), Some(name)) = (own.get(p), self.param_names.get(host)) else { continue };
            let Some(v) = mine.iter().find(|(q, _)| self.param_names.get(q) == Some(name)).map(|(_, v)| *v) else { continue };
            if v0 <= 1e-9 || v <= 1e-9 {
                continue;
            }
            // a round profile grows both ways with its diameter or its radius
            if round && [ex, ex / 2.0].iter().any(|e| (v0 - e).abs() < 1e-6) {
                return [v / v0; 2];
            }
            let near = |e: f64| (v0 - e).abs() < 1e-6;
            let a = match (near(ex), near(ey)) {
                (true, false) => 0,
                (false, true) => 1,
                _ => {
                    let n = self.param_names.get(p).map(|s| s.to_lowercase()).unwrap_or_default();
                    if ["haut", "height", "höhe", "alt", "h"].iter().any(|k| n.starts_with(k)) {
                        1
                    } else if ["larg", "width", "breit", "anch", "b", "w"].iter().any(|k| n.starts_with(k)) {
                        0
                    } else {
                        i.min(1)
                    }
                }
            };
            sc[a] = v / v0;
        }
        sc
    }

    /// `Family` element -> root of its family document (after `content_docs`).
    pub fn family_roots(&self) -> HashMap<i64, i64> {
        self.fam_guid.iter().filter_map(|(f, g)| Some((*f, *self.content.get(g)?))).collect()
    }

    fn insulation(&mut self, tr: &Tree, inside: bool) {
        let r = &tr.root;
        let Some(G::F(th)) = r.get("m_thickness") else { return };
        let curve = r.ptr("m_pCurveDriver").and_then(|i| tr.objs.get(i)).and_then(|d| d.ptr("m_pCrv")).and_then(|i| tr.objs.get(i));
        let chord = curve.and_then(|c| Some(mul(v3(c.fs("m_dirVec"))?, c.fs("m_endParams").and_then(|p| Some(p.get(1)? - p[0]))?)));
        self.insulations.push(Insulation { id: tr.id, ty: r.int("m_idType").unwrap_or(-1), grow: if inside { -th } else { *th }, chord: chord.unwrap_or_default() });
    }

    /// Where the connectors of fittings are, and their directions out of them: at the end of the
    /// duct or pipe joined there, else from the fitting's other end by its insulation. `dirs`:
    /// those directions as the family has them.
    fn connectors(&self, insulations: &[Insulation], dirs: &HashMap<(i64, i64), V3>) -> HashMap<(i64, i64), (V3, V3)> {
        let mut at: HashMap<(i64, i64), (V3, V3)> = HashMap::default();
        for m in &self.mep {
            if let Some(d) = norm(sub(m.b, m.a)) {
                at.insert((m.id, 0), (m.a, mul(d, -1.0)));
                at.insert((m.id, 1), (m.b, d));
            }
        }
        for (id, p, _) in &self.flex {
            let back: Vec<V3> = p.iter().rev().copied().collect();
            for (i, l) in [p, &back].into_iter().enumerate() {
                at.extend(start_tangent(l).map(|t| ((*id, i as i64), (l[0], mul(t, -1.0)))));
            }
        }
        let own: crate::det::HashSet<i64> = insulations.iter().map(|i| i.id).collect();
        // (from one fitting to the next)
        loop {
            let known = at.len();
            let mut more: Vec<((i64, i64), (V3, V3))> = Vec::new();
            for (k, to) in self.joints.iter().filter(|(k, _)| !at.contains_key(k) && !own.contains(&k.0)) {
                more.extend(to.iter().find_map(|t| at.get(t)).map(|&(p, d)| (*k, (p, mul(d, -1.0)))));
            }
            at.extend(more);
            for i in insulations {
                let ends = [0, 1].map(|e| self.joints.get(&(i.id, e)).and_then(|t| t.first()).copied());
                let ([Some(a), Some(b)], Some(n)) = (ends, norm(i.chord)) else { continue };
                let (from, to, c) = if at.contains_key(&a) { (a, b, i.chord) } else { (b, a, mul(i.chord, -1.0)) };
                if let (Some(&(p, d)), false) = (at.get(&from), at.contains_key(&to)) {
                    // (round its turn, whatever its angle; a straight one's face away, a tee's
                    // branch is as in the family)
                    let turned = sub(d, mul(n, 2.0 * dot(d, n)));
                    let e = match (dirs.get(&from), dirs.get(&to)) {
                        (Some(&f), Some(&e)) if dot(f, d) > 0.999 && (dot(f, e) < -0.999 || dirs.contains_key(&(a.0, 3))) => e,
                        _ => turned,
                    };
                    at.insert(to, (add(p, c), e));
                }
            }
            if at.len() == known {
                return at;
            }
        }
    }

    fn mep_curve(&mut self, s: &Schema, cls: &str, tr: &Tree) {
        let r = &tr.root;
        let num = |k: &str| match r.get(k) {
            Some(G::F(v)) if v.is_finite() && *v > 1e-4 && *v < 100.0 => Some(*v),
            _ => None,
        };
        let Some(w) = num("m_dWidthOrDiameter") else {
            return;
        };
        // (a pipe's outside diameter, when known: its nominal one is only its name)
        let w = tr.objs.iter().find_map(|o| match o.get("m_dOuterDiameter") {
            Some(G::F(v)) if v.is_finite() && *v > 1e-4 && *v < 100.0 => Some(*v),
            _ => None,
        }).unwrap_or(w);
        let h = num("m_dHeight").unwrap_or(w);
        let Some(c) = r
            .ptr("m_pCurveDriver")
            .and_then(|i| tr.objs.get(i))
            .and_then(|d| d.ptr("m_pCrv"))
            .and_then(|i| tr.objs.get(i))
        else {
            return;
        };
        // a flexible duct or pipe: round, along its spline
        if s.name(c.tag) == "GHermiteSpline" {
            self.flex.push((tr.id, hermite_points(c), w * 0.5));
            return;
        }
        if s.name(c.tag) != "GLine" {
            return;
        }
        let (Some(o), Some(d)) = (v3(c.fs("m_origin")), v3(c.fs("m_dirVec"))) else {
            return;
        };
        let Some([t0, t1, ..]) = c.fs("m_endParams") else {
            return;
        };
        let Some(d) = norm(d) else { return };
        let up = v3(r.fs("m_vNormal"))
            .and_then(norm)
            .unwrap_or([0.0, 0.0, 1.0]);
        // round: pipes and conduits; ducts when their size reads as a diameter
        let size = tr
            .objs
            .iter()
            .find(|o| s.name(o.tag).ends_with("DesignPropertyManager"))
            .and_then(|o| match o.get("m_sOverallSize") {
                Some(G::S(t)) => Some(t.clone()),
                _ => None,
            });
        let round = cls.contains("Pipe")
            || (cls.contains("Conduit") && !cls.contains("CableTray"))
            || size.is_some_and(|t| t.contains(['ø', 'Ø', '⌀']));
        let at = |t: f64| [o[0] + d[0] * t, o[1] + d[1] * t, o[2] + d[2] * t];
        self.mep.push(Mep {
            id: tr.id,
            a: at(*t0),
            b: at(*t1),
            w,
            h,
            up,
            round,
        });
    }

    fn element(&mut self, s: &Schema, cls: &str, tr: &Tree) {
        let id = tr.id;
        let fam_doc = tr.root.int("m_famId").is_some_and(|f| f > 0);
        match cls {
            "ConnectorElem" => {
                let form = tr.root.ptr("m_oPlaneRef").and_then(|i| tr.objs.get(i)).and_then(|p| p.obj("m_geomRef")).and_then(|g| g.int("m_elemId"));
                if let (Some(f), Some(i)) = (tr.root.int("m_famId"), tr.root.int("m_index")) {
                    let driven = driven_of(tr, s);
                    let size = |field: &str, prop: i64, d: &Obj| match d.get(field) {
                        Some(G::F(v)) => Some((driven.iter().find(|p| p.1 == prop).map(|p| p.0), *v)),
                        _ => None,
                    };
                    let face = tr.root.ptr("m_pFaceU").and_then(|i| tr.objs.get(i)).and_then(|f| f.ptr("m_pSurf")).and_then(|i| tr.objs.get(i));
                    let out = face.and_then(|f| v3(f.fs("m_yVec"))).unwrap_or_default();
                    let rect = tr.root.ptr("m_pDomain").and_then(|i| tr.objs.get(i)).filter(|d| d.int("m_eConnProfType") == Some(1)).and_then(|d| {
                        let across = cross(v3(face?.fs("m_xVec"))?, v3(face?.fs("m_yVec"))?);
                        Some((across, [size("m_dConnWidth", CONNECTOR_WIDTH, d)?, size("m_dConnHeight", CONNECTOR_HEIGHT, d)?]))
                    });
                    self.fam_connectors.entry(f).or_default().push(FamConnector { index: i, form: form.unwrap_or(-1), rect, radius: driven.iter().find(|p| p.1 == CONNECTOR_RADIUS).map(|p| p.0), out });
                }
            }
            "ContFooting" => {
                // each segment: its profile loop swept along its straight driver line
                for seg in tr
                    .objs
                    .iter()
                    .filter(|o| s.name(o.tag) == "ContFootingSegment")
                {
                    let (Some(pl), Some(dc)) = (
                        seg.ptr("m_pProfile").and_then(|k| tr.objs.get(k)),
                        seg.ptr("m_pDriverCurve").and_then(|k| tr.objs.get(k)),
                    ) else {
                        continue;
                    };
                    let path = curve_points(dc, s);
                    let prof = loop_points(pl, tr, s);
                    if path.len() == 2 && prof.len() >= 3 {
                        self.footings.push((id, prof, path));
                    }
                }
            }
            "RebarBarType" => {
                if let Some(G::F(d)) = tr.root.get("m_barModelDiameter") {
                    if d.is_finite() && *d > 0.0 {
                        self.bar_diam.insert(id, *d);
                    }
                }
            }
            "Rebar" => {
                // the first bar's centre line, repeated at each included bar position
                let Some(ri) = tr.objs.iter().find(|o| s.name(o.tag) == "RebarInstance") else {
                    return;
                };
                let Some(cache) = ri.ptr("m_oCacheData").and_then(|k| tr.objs.get(k)) else {
                    // no cached centre lines (older files): the set rebuilt from its box later
                    let n = ri.int("m_numberOfBarPositions").unwrap_or(1).max(1);
                    let sp = ri.float("m_maxSpacing").unwrap_or(0.0);
                    self.rebar_sets
                        .push((id, ri.int("m_barTypeId").unwrap_or(-1), n, sp));
                    return;
                };
                let one = [
                    "m_noSelfIntersectingCenterlineCurves",
                    "m_selfIntersectingCenterlineCurves",
                ]
                .iter()
                .find_map(|f| cache.ptrs(f).first().and_then(|&k| tr.objs.get(k)));
                let Some(one) = one else { return };
                let mut line: Vec<V3> = Vec::new();
                for c in one
                    .ptrs("m_centerlineCurves")
                    .iter()
                    .filter_map(|&k| tr.objs.get(k))
                {
                    chain_onto(&mut line, curve_points(c, s));
                }
                if line.len() < 2 {
                    return;
                }
                let inc = match ri.get("m_includedBars") {
                    Some(G::Is(v)) => v.clone(),
                    _ => vec![],
                };
                let pos: Vec<Option<Trf>> = ri
                    .list("m_barPositionsRelativeToFirstBarArr")
                    .iter()
                    .map(Trf::from)
                    .collect();
                let ind: Vec<Option<Trf>> = ri
                    .list("m_individualBarsTrf")
                    .iter()
                    .map(Trf::from)
                    .collect();
                let mut bars = Vec::new();
                for k in 0..pos.len().max(1) {
                    if inc.get(k).is_some_and(|&v| v == 0) {
                        continue;
                    }
                    let b: Vec<V3> = line
                        .iter()
                        .map(|&p| {
                            let p = ind
                                .get(k)
                                .and_then(|t| t.as_ref())
                                .map_or(p, |t| t.apply(p));
                            pos.get(k)
                                .and_then(|t| t.as_ref())
                                .map_or(p, |t| t.apply(p))
                        })
                        .collect();
                    bars.push(b);
                }
                self.rebar
                    .push((id, ri.int("m_barTypeId").unwrap_or(-1), bars));
            }
            "RebarSystem" => {
                for (li, l) in tr.root.list("m_layers").iter().enumerate() {
                    let bt = l.int("m_barType").unwrap_or(-1);
                    let trf: Vec<Option<Trf>> = l
                        .list("m_individualLineTrf")
                        .iter()
                        .map(Trf::from)
                        .collect();
                    let curves = match l.get("m_uncutCurves") {
                        Some(G::Ps(v)) => v.clone(),
                        _ => vec![],
                    };
                    let inc = match l.get("m_includedUncutBars") {
                        Some(G::Is(v)) => v.clone(),
                        _ => vec![],
                    };
                    let lines: Vec<Option<Vec<V3>>> = curves
                        .iter()
                        .enumerate()
                        .map(|(k, c)| {
                            let c = c.and_then(|c| tr.objs.get(c))?;
                            if inc.get(k).is_some_and(|&v| v == 0) {
                                return None;
                            }
                            let mut pts = curve_points(c, s);
                            if let Some(Some(t)) = trf.get(k) {
                                pts = pts.into_iter().map(|p| t.apply(p)).collect();
                            }
                            (pts.len() >= 2).then_some(pts)
                        })
                        .collect();
                    // each uncut rebar instance (one RebarInSystem element) takes the
                    // next run of lines, as many as its bar positions
                    let insts = match l.get("m_uncutRebarInstances") {
                        Some(G::Ps(v)) => v.clone(),
                        _ => vec![],
                    };
                    if insts.is_empty() && lines.is_empty() {
                        let n = l.int("m_numberOfLines").unwrap_or(1).max(1);
                        self.system_sets.insert(
                            (id, li as i64, 0),
                            (bt, n, l.float("m_spacing").unwrap_or(0.0)),
                        );
                    }
                    let mut at = 0usize;
                    for (k, inst) in insts.iter().enumerate() {
                        let n = if insts.len() == 1 {
                            lines.len()
                        } else {
                            inst.and_then(|i| tr.objs.get(i))
                                .and_then(|o| o.int("m_numberOfBarPositions"))
                                .unwrap_or(0)
                                .max(0) as usize
                        };
                        if lines.is_empty() {
                            // no stored bar lines (older files): the set rebuilt from its box later
                            let o = inst.and_then(|i| tr.objs.get(i));
                            let n = o
                                .and_then(|o| o.int("m_numberOfBarPositions"))
                                .or_else(|| l.int("m_numberOfLines"))
                                .unwrap_or(1)
                                .max(1);
                            let sp = l
                                .float("m_spacing")
                                .or_else(|| o.and_then(|o| o.float("m_maxSpacing")))
                                .unwrap_or(0.0);
                            self.system_sets
                                .insert((id, li as i64, k as i64), (bt, n, sp));
                            continue;
                        }
                        let end = (at + n).min(lines.len());
                        let group: Vec<Vec<V3>> =
                            lines[at..end].iter().flatten().cloned().collect();
                        at = end;
                        if !group.is_empty() {
                            self.system_bars
                                .insert((id, li as i64, k as i64), (bt, group));
                        }
                    }
                }
            }
            "RebarInSystem" => {
                if let (Some(sys), Some(key)) = (tr.root.int("m_systemId"), tr.root.obj("m_key")) {
                    self.bars_in_system.push((
                        id,
                        sys,
                        key.int("m_layer").unwrap_or(0),
                        key.int("m_index").unwrap_or(0),
                    ));
                }
            }
            "SiteSurface" => {
                // the surveyed points of the latest triangulation of each driver
                let mut m = Mesh::default();
                for d in tr
                    .root
                    .ptrs("m_drivers")
                    .iter()
                    .filter_map(|&i| tr.objs.get(i))
                {
                    let Some(mm) = d.ptrs("m_pMementos").last().and_then(|&i| tr.objs.get(i))
                    else {
                        continue;
                    };
                    let pts: Vec<V3> = mm
                        .list("m_fixedVerts")
                        .iter()
                        .filter_map(|v| {
                            v3(v.fs("m_loc"))
                                .or_else(|| v.obj("m_locXYZ").and_then(|o| v3(o.fs("m_xyz"))))
                        })
                        .collect();
                    let bnd: Vec<usize> = mm
                        .list("m_boundary")
                        .first()
                        .map(|b| match b.get("m_boundary") {
                            Some(G::Is(v)) => {
                                v.iter().filter_map(|&k| usize::try_from(k).ok()).collect()
                            }
                            _ => vec![],
                        })
                        .unwrap_or_default();
                    if let Some(t) = terrain(&pts, &bnd) {
                        let base = m.pos.len() as u32;
                        m.pos.extend(t.pos);
                        m.tri.extend(
                            t.tri
                                .iter()
                                .map(|x| [x[0] + base, x[1] + base, x[2] + base]),
                        );
                    }
                }
                if m.tri.is_empty() {
                    // the triangulation not read (a faceted topology of another layout): the
                    // surface rebuilt from its cached contour lines (they run to its edge)
                    let mut pts: Vec<V3> = tr
                        .objs
                        .iter()
                        .filter(|o| s.name(o.tag) == "SurfaceContourData")
                        .flat_map(|o| o.list("m_arr"))
                        .flat_map(|c| c.list("m_arrXYZ"))
                        .filter_map(|q| v3(q.fs("m_xyz")))
                        .collect();
                    if pts.len() > 20000 {
                        let k = pts.len().div_ceil(20000);
                        pts = pts.into_iter().step_by(k).collect();
                    }
                    if let Some(t) = terrain(&pts, &[]) {
                        m = t;
                    }
                }
                if m.tri.is_empty() && std::env::var_os("RVT_FORM_DEBUG").is_some() {
                    eprintln!(
                        "SITE FAIL {id} failed {:?} objs {:?}",
                        tr.failed.map(|x| s.name(x)),
                        tr.objs.iter().map(|o| s.name(o.tag)).collect::<Vec<_>>()
                    );
                }
                if !m.tri.is_empty() {
                    self.breps.push((id, m));
                }
            }
            "Roof" => {
                if let Some(m) = layer_slabs(&planes_of(tr, "m_pRefLayerFaces")) {
                    self.breps.push((id, m));
                }
            }
            "TopRail" | "HandRail" => {
                if let Some(p) = tr
                    .objs
                    .iter()
                    .find(|o| s.name(o.tag) == "Path3dRailPathProvider")
                    .and_then(|o| o.int("m_path3dId"))
                {
                    self.rails.push((id, p));
                }
            }
            "BaseRailing" => {
                if let Some(sk) = tr.root.int("m_sketchId") {
                    let rails = tr
                        .root
                        .list("m_continuousRailIds")
                        .iter()
                        .filter_map(|r| r.int("second"))
                        .collect();
                    self.railings.push((id, sk, rails));
                }
            }
            "FormElem" => {
                // a conceptual form: its edge lines; two equal parallel loops offset along
                // their normal are an extrusion
                if !self.keep_form(id, tr, s) {
                    return;
                }
                let curves: Vec<Vec<V3>> = tr
                    .objs
                    .iter()
                    .filter(|o| {
                        s.name(o.tag) == "GLine"
                            && o.obj("m_GInfo")
                                .and_then(|g| g.int("m_categoryId"))
                                .is_some_and(|c| c != -1)
                    })
                    .map(|o| curve_points(o, s))
                    .filter(|p| p.len() == 2)
                    .collect();
                let (closed, _) = loops_from(&curves);
                if let [a, b] = closed.as_slice() {
                    let strip = |l: &Vec<V3>| -> Vec<V3> {
                        let mut l = l.clone();
                        if l.len() > 3
                            && dot(sub(l[0], *l.last().unwrap()), sub(l[0], *l.last().unwrap()))
                                < 1e-10
                        {
                            l.pop();
                        }
                        l
                    };
                    let (a, b) = (strip(a), strip(b));
                    let cen = |l: &[V3]| {
                        mul(
                            l.iter().fold([0.0; 3], |c, &p| add(c, p)),
                            1.0 / l.len() as f64,
                        )
                    };
                    let d = sub(cen(&b), cen(&a));
                    let mut nn = [0.0; 3];
                    for i in 0..a.len() {
                        nn = add(nn, cross(a[i], a[(i + 1) % a.len()]));
                    }
                    let same = a.len() == b.len()
                        && a.iter().all(|&p| {
                            b.iter()
                                .any(|&q| dot(sub(add(p, d), q), sub(add(p, d), q)) < 1e-6)
                        });
                    if let (true, Some(nz)) = (same && a.len() >= 3, norm(nn)) {
                        let h = dot(d, nz);
                        if h.abs() > 1e-6 && dot(d, d).sqrt() - h.abs() < 1e-6 {
                            self.forms.push(Form {
                                id,
                                circles: Vec::new(),
                                fam: tr.root.int("m_famId").unwrap_or(-1),
                                cat: tr.root.int("m_categoryId").unwrap_or(-1),
mat: mat_of(tr, s),
void: tr.root.int("m_cutting").unwrap_or(0) != 0,
                                vis: vis_flags(tr),
                                sketch: -1,
                                loops: vec![a],
                                start: 0.0,
                                end: h,
                            });
                        }
                    }
                }
            }
            "FilledRegion" => {
                // a family's plan symbol: kept as a stand-in for families with no solids
                if let (Some(fam), Some(sk)) = (
                    tr.root.int("m_famId").filter(|&f| f > 0),
                    tr.root.int("m_sketchId"),
                ) {
                    self.regions.push((id, fam, sk));
                }
            }
            "StairsSupport" => {
                if let Some(m) = stored_brep(s, tr) {
                    self.breps.push((id, m));
                } else if let Some(m) = stringer(s, tr) {
                    self.stringers.push((id, m));
                }
            }
            "PartMaker" => {
                // one part per DPartData: its id and its stored geometry
                for d in tr.objs.iter().filter(|o| s.name(o.tag) == "DPartData") {
                    if let (Some(pid), Some(g)) = (d.int("m_dPartId"), d.ptr("m_oGeometry")) {
                        if let Some(m) = brep_of(s, tr, g) {
                            self.breps.push((pid, m));
                        }
                    }
                }
            }
            "StairsRun" | "StairsLanding" | "ProfileRoof" => {
                if let Some(g) = tr
                    .objs
                    .iter()
                    .find(|o| s.name(o.tag) == "StairsElementMembership")
                    .and_then(|o| o.int("m_groupId"))
                    .filter(|&g| g > 0)
                {
                    self.stair_parts.push((id, g));
                }
                if let Some(m) = stored_brep(s, tr) {
                    self.breps.push((id, m));
                }
            }
            "SWall" => {
                let Some(dr) = tr.objs.iter().find(|o| s.name(o.tag) == "VWallDriver") else {
                    return;
                };
                let Some(c) = dr.ptr("m_pCrv").and_then(|i| tr.objs.get(i)) else {
                    return;
                };
                if s.name(c.tag) != "GLine" {
                    // curved wall: its location curve swept by the wall's thickness (twice the
                    // key reference offset, about the curve) between its bottom and top faces
                    let path = curve_points(c, s);
                    let half = match tr.root.get("m_keyRefOffset") {
                        Some(G::F(k)) if k.is_finite() && *k > 1e-3 && *k < 10.0 => *k,
                        _ => 0.25,
                    };
                    if path.len() >= 2 {
                        self.curved_walls
                            .push((id, path, half, planes_of(&tr, "m_pRefFaces")));
                    }
                    return;
                }
                let (Some(o), Some(dv)) = (v3(c.fs("m_origin")), v3(c.fs("m_dirVec"))) else {
                    return;
                };
                let ends = match c.fs("m_endParams") {
                    Some([a, b, ..]) if a.is_finite() && b.is_finite() => (*a, *b),
                    _ => return,
                };
                let loops = helper_loops(&tr, s, "VWallExtrusionHelper");
                let cutters = tr
                    .objs
                    .iter()
                    .filter(|o| matches!(s.name(o.tag), "WallCutoutGStep" | "WallEmbedWallGStep"))
                    .filter_map(|o| o.int("m_instId"))
                    .filter(|&i| i > 0)
                    .collect();
                let curtain = tr.objs.iter().any(|o| {
                    s.name(o.tag).contains("Curtain") || s.name(o.tag).contains("Mullion")
                });
                self.walls.push(Wall {
                    id,
                    o,
                    d: dv,
                    ends,
                    loops,
                    planes: planes_of(&tr, "m_pRefFaces"),
                    cutters,
                    curtain,
                });
            }
            "Floor" | "Ceiling" | "BuildingPad" | "RoofSoffit" | "Toposolid" => {
                let loops = helper_loops(&tr, s, "ExtrusionHelper");
                let range = match (tr.root.get("m_bottom"), tr.root.get("m_top")) {
                    (Some(G::F(b)), Some(G::F(t)))
                        if b.is_finite() && t.is_finite() && t - b > 1e-6 && (t - b) < 1e3 =>
                    {
                        Some((*b, *t))
                    }
                    _ => None,
                };
                if !loops.is_empty() {
                    self.slabs.push(Slab {
                        id,
                        loops,
                        range,
                        planes: planes_of(&tr, "m_pRefFaces"),
                    });
                }
            }
            "ExtrusionElem" => {
                if !self.keep_form(id, tr, s) {
                    return;
                }
                if let Some(g) = tr.objs.iter().find(|o| s.name(o.tag) == "ElementGroupMembership").and_then(|o| o.int("m_groupId")) {
                    self.group_of.insert(id, g);
                }
                let Some(h) = tr
                    .objs
                    .iter()
                    .find(|o| s.name(o.tag) == "ExtrusionElemExtrusionHelper")
                else {
                    return;
                };
                let loops = helper_loops(&tr, s, "ExtrusionElemExtrusionHelper");
                if loops.is_empty() {
                    return;
                }
                let start = param(&tr, -1001800).unwrap_or(0.0);
                let end = param(&tr, -1001801).unwrap_or(1.0);
                self.forms.push(Form {
                    id,
                    circles: circles_of(tr, s),
                    fam: tr.root.int("m_famId").unwrap_or(-1),
                    cat: tr.root.int("m_categoryId").unwrap_or(-1),
mat: mat_of(tr, s),
void: tr.root.int("m_cutting").unwrap_or(0) != 0,
                    vis: vis_flags(tr),
                    sketch: h.int("m_sketchId").unwrap_or(-1),
                    loops,
                    start,
                    end,
                });
            }
            "Alignment" if fam_doc => {
                let refs: Vec<i64> = tr.objs.iter().filter_map(|o| o.obj("m_geomRef")?.int("m_elemId")).collect();
                if let [a, b] = refs[..] {
                    self.aligned.entry(a).or_default().push(b);
                    self.aligned.entry(b).or_default().push(a);
                }
            }
            "LinearDimString" if fam_doc => {
                let refs: Vec<i64> = tr.objs.iter().filter_map(|o| o.obj("m_geomRef")?.int("m_elemId")).collect();
                let label = tr.root.list("m_ArrSegInfo").first().and_then(|g| g.int("m_paramId")).filter(|p| *p > 0);
                if let ([a, b], Some(p)) = (&refs[..], label) {
                    if a == b {
                        self.labelled_lines.insert(*a, p);
                    }
                }
                let flags = |bit: i64| tr.root.list("m_ArrSegInfo").iter().all(|g| g.int("m_flags").is_some_and(|f| f & bit != 0));
                let dim = PlaneDim { planes: refs, label, equal: flags(2), locked: flags(1) };
                self.plane_dims.entry(tr.root.int("m_famId").unwrap_or(-1)).or_default().push(dim);
            }
            "CurveElem" if fam_doc => {
                let src = tr.objs.iter().find(|o| s.name(o.tag) == "EdgeRefCurveData").and_then(|o| o.obj("m_geomRef")?.int("m_elemId"));
                if let Some(c) = src.filter(|c| *c > 0) {
                    self.curve_src.insert(id, c);
                }
            }
            "SketchPlane" if fam_doc => {
                if let Some(h) = tr.objs.iter().find_map(|o| o.obj("m_geomRef")?.int("m_elemId")).filter(|h| *h > 0) {
                    self.plane_host.insert(id, h);
                }
            }
            "VarSketch" | "Sketch" => {
                if fam_doc {
                    self.sketch_curves.insert(id, pair_ids(tr, &tr.root, "m_elemIdsPairSet"));
                    self.sketch_plane_id.insert(id, tr.root.int("m_sketchPlaneId").unwrap_or(-1));
                }
                let mut plane = None;
                if let Some(p) = tr.root.ptr("m_pPlane").and_then(|i| tr.objs.get(i)) {
                    if let (Some(o), Some(x), Some(y)) =
                        (v3(p.fs("m_origin")), v3(p.fs("m_xVec")), v3(p.fs("m_yVec")))
                    {
                        self.sketch_planes.insert(id, (o, x, y));
                        plane = Some((o, x, y));
                    }
                }
                let user = tr.root.int("m_userId").unwrap_or(-1);
                if user > 0 {
                    let objs: Vec<&Obj> = tr
                        .root
                        .ptrs("m_absorbedCurves")
                        .iter()
                        .filter_map(|&i| tr.objs.get(i))
                        .collect();
                    let curves = objs
                        .iter()
                        .map(|c| curve_points(c, s))
                        .filter(|p| p.len() >= 2)
                        .collect();
                    let exact: Vec<Exact> = objs.iter().filter_map(|c| Exact::of(c, s)).collect();
                    let exact = if exact.len() == objs.len() { exact } else { Vec::new() };
                    self.sketches.insert(
                        id,
                        SketchData {
                            user,
                            plane,
                            curves,
                            exact,
                        },
                    );
                }
            }
            "Path3d" => {
                if let Some(g) = tr.objs.iter().find(|o| s.name(o.tag) == "Path3dGroupHelper").filter(|_| fam_doc) {
                    self.sketch_curves.insert(id, pair_ids(tr, g, "m_pElemIdsPairSet"));
                }
                // 3D sweep path: open or closed curve loops, kept like a path sketch
                let user = tr.root.int("m_userId").unwrap_or(-1);
                let objs: Vec<&Obj> = tr
                    .root
                    .ptrs("m_curveLoops")
                    .iter()
                    .filter_map(|&i| tr.objs.get(i))
                    .flat_map(|l| l.ptrs("m_curves"))
                    .filter_map(|i| tr.objs.get(i))
                    .collect();
                let curves: Vec<Vec<V3>> = objs
                    .iter()
                    .map(|c| curve_points(c, s))
                    .filter(|p| p.len() >= 2)
                    .collect();
                let exact: Vec<Exact> = objs.iter().filter_map(|c| Exact::of(c, s)).collect();
                let exact = if exact.len() == objs.len() { exact } else { Vec::new() };
                if user > 0 && !curves.is_empty() {
                    self.sketches.insert(
                        id,
                        SketchData {
                            user,
                            plane: None,
                            curves,
                            exact,
                        },
                    );
                }
            }
            "RevolutionElem" | "SweepElem" | "BlendElem" | "SweptBlendElem" => {
                if !self.keep_form(id, tr, s) {
                    return;
                }
                let fam = tr.root.int("m_famId").unwrap_or(-1);
                let driven = driven_of(tr, s);
                if !driven.is_empty() {
                    self.sym_driven.insert(id, driven);
                }
                let kind =
                    match cls {
                        "RevolutionElem" => Kind::Revolution {
                            sketch: tr.root.int("m_sketchId").unwrap_or(-1),
                            a0: param(tr, -1001802).unwrap_or(0.0),
                            a1: param(tr, -1001803).unwrap_or(std::f64::consts::TAU),
                        },
                        "SweepElem" => {
                            if let (Some(1), Some(G::F(a))) = (tr.root.int("m_isTrajSegmented"), tr.root.get("m_maxSegmentAngle")) {
                                self.segmented.insert(id, *a);
                            }
                            let Some(pd) = tr.root.obj("m_profileData").or_else(|| {
                                tr.root.ptr("m_profileData").and_then(|i| tr.objs.get(i))
                            }) else {
                                return;
                            };
                            Kind::Sweep {
                                profile: pd.int("m_profileSketchId").unwrap_or(-1),
                                path: tr
                                    .root
                                    .int("m_pathSketchId")
                                    .filter(|&v| v > 0)
                                    .or_else(|| tr.root.int("m_path3dId"))
                                    .unwrap_or(-1),
                                sym: pd.int("m_profileFamSymId").unwrap_or(-1),
                                off: [
                                    pd.float("m_xOffset").unwrap_or(0.0),
                                    pd.float("m_yOffset").unwrap_or(0.0),
                                    pd.float("m_angle").unwrap_or(0.0),
                                ],
                                flip: pd.int("m_flippedX").unwrap_or(0) != 0,
                            }
                        }
                        "SweptBlendElem" => {
                            let pd = tr.root.list("m_profileData");
                            let end = |o: &Obj| {
                                (
                                    o.int("m_profileSketchId").unwrap_or(-1),
                                    o.int("m_profileFamSymId").unwrap_or(-1),
                                    [o.float("m_xOffset").unwrap_or(0.0), o.float("m_yOffset").unwrap_or(0.0), o.float("m_angle").unwrap_or(0.0)],
                                    o.int("m_flippedX").unwrap_or(0) != 0,
                                )
                            };
                            let (Some(a), Some(b)) = (pd.first(), pd.get(1)) else { return };
                            Kind::SweptBlend {
                                path: tr.root.int("m_pathSketchId").filter(|&v| v > 0).or_else(|| tr.root.int("m_path3dId")).unwrap_or(-1),
                                ends: [end(a), end(b)],
                            }
                        }
                        _ => Kind::Blend {
                            first: param(tr, -1001804).unwrap_or(0.0),
                            second: param(tr, -1001805).unwrap_or(1.0),
                        },
                    };
                self.forms2.push(Form2 {
                    id,
                    fam,
                    cat: tr.root.int("m_categoryId").unwrap_or(-1),
                    mat: mat_of(tr, s),
                    void: tr.root.int("m_cutting").unwrap_or(0) != 0,
                    vis: vis_flags(tr),
                    kind,
                });
            }
            "Family" => {
                let tables = crate::rvt_formula::tables(tr, s);
                if !tables.is_empty() {
                    self.size_tables.insert(id, tables);
                }
                if let Some(G::Is(kinds) | G::Ids(kinds)) = tr.root.get("m_refTypeIds") {
                    if let Some(G::Ps(refs)) = tr.root.get("m_refs") {
                        let host = kinds.iter().zip(refs).filter(|(k, _)| **k == 7).filter_map(|(_, r)| tr.objs.get((*r)?)?.int("m_elemId"));
                        self.sample_hosts.extend(host);
                    }
                }
                let guid = tr
                    .root
                    .ptr("m_oFamDoc")
                    .and_then(|i| tr.objs.get(i))
                    .and_then(|o| {
                        let g = o.get("m_contentDocGUID")?;
                        let g = match g {
                            G::O(x) => x.get("m_guid")?,
                            _ => g,
                        };
                        match g {
                            G::Raw(b) if b.len() == 16 => {
                                Some(<[u8; 16]>::try_from(&b[..]).unwrap())
                            }
                            _ => None,
                        }
                    });
                if let Some(g) = guid {
                    self.fam_guid.insert(id, g);
                }
                // project id → family document id pairs: the document's elements
                if let Some(o) = tr.root.ptr("m_oFamDoc").and_then(|i| tr.objs.get(i)) {
                    let small: Vec<i64> = o
                        .list("m_big2SmallMap2")
                        .iter()
                        .filter_map(|p| match p.get("first")? {
                            G::I(v) => Some(*v),
                            G::O(x) => x.fields.iter().find_map(|(_, g)| {
                                if let G::I(v) = g {
                                    Some(*v)
                                } else {
                                    None
                                }
                            }),
                            _ => None,
                        })
                        .filter(|&v| v > 0)
                        .take(256)
                        .collect();
                    if !small.is_empty() {
                        self.fam_small.insert(id, small);
                    }
                }
            }
            "FamilyInstance" => {
                let Some(ii) = tr.root.ptr("m_pInstanceInfo").and_then(|i| tr.objs.get(i)) else {
                    return;
                };
                let Some(t) = ii.obj("m_Trf").and_then(Trf::from) else {
                    return;
                };
                // flipped (hand: `m_flippedX`, facing: `m_flippedY`): its family mirrored on
                // its own axes before being placed (flipped both ways it is only turned, which
                // its placement already holds)
                let (sx, sy) = flip_signs(tr.root.int("m_flippedX").unwrap_or(0) != 0, tr.root.int("m_flippedY").unwrap_or(0) != 0);
                let t = t.after(&Trf::new([sx, 0.0, 0.0, 0.0, sy, 0.0, 0.0, 0.0, 1.0], [0.0; 3]));
                let sym = ii.int("m_symbolId").unwrap_or(-1);
                let master = tr.root.int("m_masterSymbolId").unwrap_or(-1);
                if master != -1 && master != sym && (sx < 0.0 || sy < 0.0) {
                    self.inst_signs.insert(id, [sx, sy, 1.0]);
                }
                let ps = tr.objs.iter().filter(|o| s.name(o.tag) == "FamilyParams").flat_map(|o| o.list("m_params"));
                if let Some(G::F(v)) = ps.filter(|p| p.int("m_paramId") == Some(TAKEOFF_PROJECTION)).find_map(|p| p.get("m_value")) {
                    self.takeoffs.insert(id, *v);
                }
                let own = family_elem_values(tr, s);
                if !own.is_empty() {
                    self.elem_values.insert(id, own);
                }
                let host = tr.root.int("m_famId").unwrap_or(-1);
                if host > 0 {
                    // nested: hidden, or shown for some types of its host
                    if let Some(shown) = family_shown(tr, s).filter(|v| *v != (true, -1)) {
                        self.form_shown.insert(id, shown);
                    }
                    let driven = driven_of(tr, s);
                    if !driven.is_empty() {
                        self.sym_driven.insert(id, driven);
                    }
                }
                self.instances.push((id, sym, host, t));
                // geometry stored in the instance itself (masses, copied geometry)
                if let Some(g) = tr
                    .objs
                    .iter()
                    .position(|o| s.name(o.tag) == "Geometry" && !o.ptrs("m_pFaces").is_empty())
                {
                    if let Some(m) = brep_of(s, tr, g) {
                        self.own_geom.push((id, m));
                    }
                }
                if tr
                    .objs
                    .iter()
                    .any(|o| matches!(s.name(o.tag), "MullionFamRef" | "CurtainCellFamRef"))
                {
                    self.curtain.push((id, t.clone()));
                }
                // beams and braces: the location line, for a box along it when the family solids are not found
                let crv = tr
                    .root
                    .ptr("m_pCurveDriver")
                    .and_then(|i| tr.objs.get(i))
                    .and_then(|d| {
                        let sb = d.fs("m_setbacks").map(|s| s.to_vec()).unwrap_or_default();
                        d.ptr("m_pCrv")
                            .and_then(|i| tr.objs.get(i))
                            .map(|c| (c, sb))
                    });
                if let Some((c, sb)) = crv {
                    if let (Some(o), Some(dv), Some([t0, t1, ..])) = (
                        v3(c.fs("m_origin")),
                        v3(c.fs("m_dirVec")),
                        c.fs("m_endParams"),
                    ) {
                        let (s0, s1) = (
                            sb.first().copied().unwrap_or(0.0).max(0.0),
                            sb.get(1).copied().unwrap_or(0.0).max(0.0),
                        );
                        let (a, b) = (t0 + s0, t1 - s1);
                        if b - a > 1e-3 {
                            self.framing
                                .push((id, add(o, mul(dv, a)), add(o, mul(dv, b))));
                        }
                    }
                }
            }
            "RadialDim" => {
                let fam = tr.root.int("m_famId").unwrap_or(-1);
                let arc = tr.objs.iter().find(|o| s.name(o.tag) == "GArc").and_then(|o| Exact::of(o, s));
                if let (true, Some(Exact::Arc { c, r, .. })) = (fam > 0, arc) {
                    let dims = tr.root.list("m_ArrSegInfo").iter().filter_map(|g| match (g.int("m_paramId").filter(|p| *p > 0), g.get("m_lockedValue")) {
                        (Some(p), Some(G::F(v))) => Some((p, *v, c, r)),
                        _ => None,
                    });
                    let dims: Vec<_> = dims.collect();
                    let curve = tr.objs.iter().find_map(|o| o.obj("m_geomRef")?.int("m_elemId"));
                    if let (Some(curve), Some(d)) = (curve, dims.first()) {
                        self.labelled_arcs.insert(curve, (d.0, d.1));
                    }
                    self.labelled_radii.entry(fam).or_default().extend(dims);
                }
            }
            "AngularDim" => {
                let fam = tr.root.int("m_famId").unwrap_or(-1);
                if fam > 0 {
                    // its segments (inline objects): the parameter labelling each, its value
                    fn walk(o: &Obj, out: &mut Vec<(i64, f64)>) {
                        if let (Some(p), Some(G::F(v))) = (o.int("m_paramId").filter(|p| *p > 0), o.get("m_lockedValue")) {
                            out.push((p, *v));
                        }
                        for (_, g) in &o.fields {
                            match g {
                                G::O(x) => walk(x, out),
                                G::L(v) => v.iter().for_each(|x| walk(x, out)),
                                _ => {}
                            }
                        }
                    }
                    let mut found = Vec::new();
                    walk(&tr.root, &mut found);
                    tr.objs.iter().for_each(|o| walk(o, &mut found));
                    self.labelled_angles.entry(fam).or_default().extend(found);
                }
            }
            // a linear array (`m_newElementPosition` 1: its dimension is from one to the next)
            // shortcut: those dimensioned from first to last (2) keep the document's count,
            // revisit when a family of the model changes one
            "Pattern" => {
                let (r, fam) = (&tr.root, tr.root.int("m_famId").unwrap_or(-1));
                if fam > 0 && r.int("m_newElementPosition") == Some(1) {
                    let ids = |k: &str| match r.get(k) {
                        Some(G::Ids(v)) => v.clone(),
                        _ => Vec::new(),
                    };
                    let groups = ids("m_origIds").into_iter().chain(ids("m_copyIdArrs")).collect();
                    self.arrays.entry(fam).or_default().push((r.int("m_labelId").unwrap_or(-1), r.int("m_num").unwrap_or(0), groups));
                }
            }
            "Level" if fam_doc => {
                if let Some((o, _)) = tr.root.ptr("m_pSurface").and_then(|i| tr.objs.get(i)).and_then(plane_of) {
                    self.fam_levels.insert(id, o[2]);
                }
            }
            "RefPlane" => {
                let fam = tr.root.int("m_famId").unwrap_or(-1);
                if fam > 0 {
                    if let Some((o, n)) = tr.root.ptr("m_pSurface").and_then(|i| tr.objs.get(i)).and_then(plane_of) {
                        self.ref_planes.entry(fam).or_default().push((id, tr.root.int("m_refName").unwrap_or(-1), o, n));
                    }
                }
            }
            "SysMullionFamSym" => {
                // centre line and section of a system mullion (rectangular or circular)
                let Some(r) = tr.objs.iter().find(|o| s.name(o.tag) == "MullionSymFamRef") else {
                    return;
                };
                let Some(c) = r.ptr("m_pCurve").and_then(|k| tr.objs.get(k)) else {
                    return;
                };
                let line = curve_points(c, s);
                let Some(dd) = v3(r.fs("m_pathNorm")).and_then(norm) else {
                    return;
                };
                let pv = tr
                    .root
                    .ptr("m_pParamValueSetDouble")
                    .and_then(|k| tr.objs.get(k));
                let get = |pid: i64| {
                    pv.and_then(|o| {
                        o.list("m_paramSet")
                            .iter()
                            .find(|p| p.int("m_paramId") == Some(pid))
                            .and_then(|p| match p.get("m_value") {
                                Some(G::F(v)) if v.is_finite() => Some(*v),
                                _ => None,
                            })
                    })
                };
                let prof = tr
                    .root
                    .ptr("m_sysProfile")
                    .and_then(|k| tr.objs.get(k))
                    .map(|o| s.name(o.tag).to_string())
                    .unwrap_or_default();
                let round = prof.contains("Circ");
                // MULLION_WIDTH1, MULLION_WIDTH2, MULLION_THICK, MULLION_OFFSET
                // (circular: MULLION_RADIUS for both)
                let (w1, w2, depth) = if round {
                    let r = get(-1007302).or(get(-1007300)).unwrap_or(0.1);
                    (r, r, 2.0 * r)
                } else {
                    (
                        get(-1007300).unwrap_or(0.08),
                        get(-1007301).unwrap_or(0.08),
                        get(-1007304).unwrap_or(0.3),
                    )
                };
                if line.len() >= 2 && w1 + w2 > 1e-4 && depth > 1e-4 {
                    self.mullion_syms.insert(
                        id,
                        MullionSym {
                            line,
                            depth_dir: dd,
                            w1,
                            w2,
                            depth,
                            offset: get(-1007351).unwrap_or(0.0),
                            round,
                        },
                    );
                }
            }
            "ParamElemFamily" => {
                if let Some(c) = tr.objs.iter().find_map(|o| match o.get("m_caption") {
                    Some(G::S(c)) => Some(c.clone()),
                    _ => None,
                }) {
                    self.param_names.insert(id, c);
                }
            }
            "MaterialElem" => {
                // a cut pattern (past the built-in solid fill): its sections are hatched
                if tr.root.ptr("m_pMaterial").and_then(|i| tr.objs.get(i)).and_then(|m| m.int("m_cutPatternId")).is_some_and(|p| p > 3) {
                    self.mat_cut.insert(id);
                }
                if let Some(m) = tr.root.ptr("m_pMaterial").and_then(|i| tr.objs.get(i)).filter(|m| m.int("m_cutPatternId") == Some(SOLID_FILL)) {
                    let c = m.int("m_cutPatternColor").unwrap_or(0);
                    self.mat_cut_solid.insert(id, [(c & 255) as u8, ((c >> 8) & 255) as u8, ((c >> 16) & 255) as u8]);
                }
                if tr.root.ptr("m_pMaterial").and_then(|i| tr.objs.get(i)).is_some_and(|m| matches!(m.get("m_transparency"), Some(G::F(t)) if *t > 0.0) && m.int("m_surfacePatternId").is_some_and(|p| p > 0)) {
                    self.mat_clear.insert(id);
                }
                if let Some((p, c)) = tr.root.ptr("m_pMaterial").and_then(|i| tr.objs.get(i)).and_then(|m| Some((m.int("m_surfacePatternId").filter(|p| *p > 0)?, m.int("m_surfacePatternColor").unwrap_or(0)))) {
                    self.mat_patterned.insert(id, (p, [(c & 255) as u8, ((c >> 8) & 255) as u8, ((c >> 16) & 255) as u8]));
                }
                if let Some((c, m)) = tr.root.ptr("m_pMaterial").and_then(|i| tr.objs.get(i)).and_then(|m| Some((m.int("m_color")?, m))) {
                    let clear = if let Some(G::F(t)) = m.get("m_transparency") { *t } else { 0.0 };
                    self.mat_colors.insert(id, ([(c & 255) as u8, ((c >> 8) & 255) as u8, ((c >> 16) & 255) as u8], opacity(clear)));
                }
            }
            "FamilySymbol" => {
                self.elem_values.insert(id, family_elem_values(tr, s));
                let faces: Vec<Option<(V3, V3)>> = tr
                    .root
                    .ptrs("m_refFaces")
                    .into_iter()
                    .map(|k| {
                        tr.objs
                            .get(k)
                            .and_then(|f| f.ptr("m_pSurf"))
                            .and_then(|i| tr.objs.get(i))
                            .and_then(plane_of)
                    })
                    .collect();
                if faces.len() > 9 {
                    self.sym_faces.insert(id, faces);
                }
                if let Some(ps) = tr.root.ptr("m_pParams").and_then(|k| tr.objs.get(k)) {
                    let v: HashMap<i64, f64> = ps
                        .list("m_params")
                        .iter()
                        .filter_map(|p| match p.get("m_value") {
                            Some(G::F(v)) if v.is_finite() => Some((p.int("m_paramId")?, *v)),
                            _ => None,
                        })
                        .collect();
                    if !v.is_empty() {
                        self.sym_lengths.insert(id, v);
                    }
                    let ints: HashMap<i64, i64> = ps.list("m_params").iter().filter_map(|p| Some((p.int("m_paramId")?, p.int("m_int")?))).collect();
                    if !ints.is_empty() {
                        self.sym_ints.insert(id, ints);
                    }
                    let list = ps.list("m_params");
                    let strings = list.iter().filter_map(|p| match p.get("m_str") {
                        Some(G::S(t)) if !t.is_empty() => Some((p.int("m_paramId")?, t.clone())),
                        _ => None,
                    });
                    let strings: std::collections::HashMap<i64, String> = strings.collect();
                    let read = |p: &Obj| Some((p.int("m_paramId")?, Expr::read(tr, s, p.ptr("m_oExpression")?, &strings)?));
                    let formulas: Vec<_> = list.iter().filter_map(read).collect();
                    if !formulas.is_empty() {
                        self.formulas.insert(id, formulas);
                    }
                }
                let driven = driven_of(tr, s);
                if !driven.is_empty() {
                    self.sym_driven.insert(id, driven);
                }
                self.symbols.insert(
                    id,
                    (
                        tr.root.int("m_famId").unwrap_or(-1),
                        tr.root.int("m_familyId").unwrap_or(-1),
                    ),
                );
                // a profile family's symbol keeps its profile as curve loops
                let loops: Vec<Vec<V3>> = tr
                    .objs
                    .iter()
                    .filter(|o| s.name(o.tag) == "CurveLoop")
                    .map(|l| loop_points(l, tr, s))
                    .filter(|l| l.len() >= 3 && l.iter().all(|p| p[2].abs() < 1e-6))
                    .collect();
                if !loops.is_empty() {
                    self.sym_profile.insert(id, loops);
                }
                if let Some(ps) = tr.root.ptr("m_pParams").and_then(|k| tr.objs.get(k)) {
                    let get = |pid: i64| {
                        ps.list("m_params")
                            .iter()
                            .find(|p| p.int("m_paramId") == Some(pid))
                            .and_then(|p| match p.get("m_value") {
                                Some(G::F(v)) if v.is_finite() && *v > 0.05 => Some(*v),
                                _ => None,
                            })
                    };
                    // FAMILY_WIDTH_PARAM, FAMILY_HEIGHT_PARAM
                    if let (Some(w), Some(h)) = (get(-1001301), get(-1001300)) {
                        self.sym_size.insert(id, (w, h));
                    }
                    // a rectangular footing (STRUCTURAL_FOUNDATION_WIDTH and _LENGTH): its
                    // outline is its solid when the outline has those sizes
                    if let (Some(w), Some(l), Some([x0, y0, z0, x1, y1, z1])) = (
                        get(-1001568),
                        get(-1001569),
                        tr.root.obj("m_outline").and_then(|o| o.fs("m_minmax")),
                    ) {
                        let ok = |a: f64, b: f64| (a - b).abs() < 0.01;
                        if (ok(x1 - x0, w) && ok(y1 - y0, l) || ok(x1 - x0, l) && ok(y1 - y0, w))
                            && z1 - z0 > 0.01
                        {
                            self.footing_outline
                                .insert(id, ([*x0, *y0, *z0], [*x1, *y1, *z1]));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Builds the meshes, by element id. `boxes`: the element boxes (metres) by id, for the
    /// openings cut in the walls and to check the placed family solids.
    pub fn finish(
        self,
        boxes: &HashMap<i64, ([f64; 3], [f64; 3])>,
        family_doc: bool,
    ) -> HashMap<i64, Mesh> {
        self.finish_with(boxes, family_doc, &|_| {})
    }

    /// Same, telling `progress` how far it is (the family instances take most of the time).
    pub fn finish_with(
        self,
        boxes: &HashMap<i64, ([f64; 3], [f64; 3])>,
        family_doc: bool,
        progress: &dyn Fn(f32),
    ) -> HashMap<i64, Mesh> {
        self.finish_full(boxes, family_doc, progress).0
    }

    /// Same, with how each family instance's family was fitted to its sizes (by instance).
    pub fn finish_full(
        mut self,
        boxes: &HashMap<i64, ([f64; 3], [f64; 3])>,
        family_doc: bool,
        progress: &dyn Fn(f32),
    ) -> (HashMap<i64, Mesh>, HashMap<i64, Stretch>) {
        let mut out: HashMap<i64, Mesh> = HashMap::default();
        let mut stretches: HashMap<i64, Stretch> = HashMap::default();
        // the reference planes of each family document by id (the order of its types' faces)
        for v in self.ref_planes.values_mut() {
            v.sort_by_key(|p| p.0);
        }
        // the family documents that hold a sample host
        let hosted: crate::det::HashSet<i64> = {
            let of = |id: i64, fam: i64| self.sample_hosts.contains(&id).then_some(fam);
            self.forms.iter().filter_map(|f| of(f.id, f.fam)).chain(self.forms2.iter().filter_map(|f| of(f.id, f.fam))).collect()
        };
        self.forms.retain(|f| !self.sample_hosts.contains(&f.id));
        self.forms2.retain(|f| !self.sample_hosts.contains(&f.id));
        let t0 = std::time::Instant::now();
        if std::env::var_os("RVT_SHAPE_DEBUG").is_some() {
            eprintln!(
                "walls {} slabs {} forms {} sketches {} instances {} symbols {}",
                self.walls.len(),
                self.slabs.len(),
                self.forms.len(),
                self.sketch_planes.len(),
                self.instances.len(),
                self.symbols.len()
            );
        }
        for (id, m) in &self.breps {
            let mut m = m.clone();
            // a flat sheet (a roof's top face) in a thicker box: thickened down to the box
            if let (Some((lo, hi)), Some((blo, bhi))) = (m.bbox(), boxes.get(id)) {
                if hi[2] - lo[2] < 0.01
                    && bhi[2] - blo[2] > 0.02
                    && (hi[2] as f64 - bhi[2]).abs() < 0.05
                {
                    thicken_down(&mut m, blo[2] as f32);
                }
            }
            out.insert(*id, m);
        }
        for m in &self.mep {
            if let Some(x) = mep(m) {
                out.insert(m.id, x);
            }
        }
        for (id, path, r) in &self.flex {
            let mut m = Mesh::default();
            tube_of(&mut m, path, *r, 32);
            if !m.tri.is_empty() {
                out.insert(*id, m);
            }
        }
        // the insulation of ducts and pipes: their own solid, thicker (or thinner: a lining)
        let host_of = |i: &Insulation| self.joints.get(&(i.id, 0)).or_else(|| self.joints.get(&(i.id, 1))).and_then(|t| t.first()).map(|t| t.0);
        let insulations = std::mem::take(&mut self.insulations);
        let covers: HashMap<i64, Vec<&Insulation>> = insulations.iter().fold(HashMap::default(), |mut by, i| {
            if let Some(h) = host_of(i) {
                by.entry(h).or_insert_with(Vec::new).push(i);
            }
            by
        });
        let mut covering: Vec<(i64, Mesh)> = Vec::new();
        for m in &self.mep {
            for i in covers.get(&m.id).into_iter().flatten() {
                covering.extend(mep(&Mep { w: m.w + 2.0 * i.grow, h: m.h + 2.0 * i.grow, ..*m }).map(|x| (i.id, x)));
            }
        }
        for (id, path, r) in &self.flex {
            for i in covers.get(id).into_iter().flatten() {
                let mut x = Mesh::default();
                tube_of(&mut x, path, *r + i.grow, 32);
                covering.push((i.id, x));
            }
        }
        for w in &self.walls {
            if let Some(m) = self.wall(w, boxes) {
                out.insert(w.id, m);
            }
        }
        for (id, path, half, planes) in &self.curved_walls {
            // bottom and top: the horizontal reference faces, else the element box
            let zs: Vec<f64> = planes
                .iter()
                .filter(|(_, x, y, _)| norm(cross(*x, *y)).is_some_and(|n| n[2].abs() > 0.99))
                .map(|(o, ..)| o[2])
                .collect();
            let (mut z0, mut z1) = (
                zs.iter().copied().fold(f64::INFINITY, f64::min),
                zs.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            );
            if !(z1 - z0 > 1e-3) {
                let Some((lo, hi)) = boxes.get(id) else {
                    continue;
                };
                (z0, z1) = (lo[2] / FEET, hi[2] / FEET);
            }
            if let Some(m) = swept_wall(path, *half, z0, z1) {
                out.insert(*id, m);
            }
        }
        // a stairs: its runs and landings
        let mut stairs: HashMap<i64, Mesh> = HashMap::default();
        for &(p, g) in &self.stair_parts {
            if let Some(m) = out.get(&p) {
                let e = stairs.entry(g).or_default();
                let base = e.pos.len() as u32;
                e.pos.extend(&m.pos);
                e.tri.extend(
                    m.tri
                        .iter()
                        .map(|t| [t[0] + base, t[1] + base, t[2] + base]),
                );
            }
        }
        for (g, m) in stairs {
            out.entry(g).or_insert(m);
        }
        self.rails_and_railings(boxes, &mut out);
        // rebar: bars as hexagonal tubes of the bar type's diameter
        let diam = |bt: i64| self.bar_diam.get(&bt).copied().unwrap_or(0.04);
        for (id, bt, bars) in &self.rebar {
            let mut m = Mesh::default();
            for b in bars {
                tube(&mut m, b, diam(*bt) / 2.0);
            }
            if !m.tri.is_empty() {
                out.insert(*id, m);
            }
        }
        for &(id, sys, layer, k) in &self.bars_in_system {
            if let Some((bt, lines)) = self.system_bars.get(&(sys, layer, k)) {
                let mut m = Mesh::default();
                for line in lines {
                    tube(&mut m, line, diam(*bt) / 2.0);
                }
                if !m.tri.is_empty() {
                    out.insert(id, m);
                }
            }
        }
        // rebar sets without stored centre lines: parallel bars (or closed ties) laid out in
        // the element's box at the set's count and spacing
        let sets = self
            .rebar_sets
            .iter()
            .map(|&(id, bt, n, sp)| (id, bt, n, sp))
            .chain(
                self.bars_in_system
                    .iter()
                    .filter_map(|&(id, sys, layer, k)| {
                        if self.system_bars.contains_key(&(sys, layer, k)) {
                            return None;
                        }
                        // a set of its own, else one bar (bars cut by an area's boundary are one per element)
                        self.system_sets
                            .get(&(sys, layer, k))
                            .map(|&(bt, n, sp)| (id, bt, n, sp))
                            .or_else(|| {
                                let bt = self
                                    .system_sets
                                    .iter()
                                    .find(|(key, _)| key.0 == sys && key.1 == layer)
                                    .or_else(|| {
                                        self.system_sets.iter().find(|(key, _)| key.0 == sys)
                                    })
                                    .map_or(-1, |(_, v)| v.0);
                                Some((id, bt, 1, 0.0))
                            })
                    }),
            );
        let sets: Vec<_> = sets.collect();
        for (id, bt, n, sp) in sets {
            if out.contains_key(&id) {
                continue;
            }
            let Some(&(lo, hi)) = boxes.get(&id) else {
                continue;
            };
            let r = diam(bt) / 2.0;
            let mut m = Mesh::default();
            for b in box_bars(mul(lo, 1.0 / FEET), mul(hi, 1.0 / FEET), n, sp, r) {
                tube(&mut m, &b, r);
            }
            if !m.tri.is_empty() {
                out.insert(id, m);
            }
        }
        for (id, m) in &self.stringers {
            let mut m = m.clone();
            // trimmed at the floor and landing it bears on: the box's bottom
            if let Some((lo, _)) = boxes.get(id) {
                for p in &mut m.pos {
                    p[2] = p[2].max(lo[2] as f32);
                }
            }
            out.entry(*id).or_insert(m);
        }
        for sl in &self.slabs {
            if let Some(m) = slab(sl) {
                out.insert(sl.id, m);
            }
        }
        if std::env::var_os("RVT_SHAPE_DEBUG").is_some() {
            let mut h: HashMap<i64, usize> = HashMap::default();
            for v in self
                .forms
                .iter()
                .map(|f| f.vis)
                .chain(self.forms2.iter().map(|f| f.vis))
            {
                *h.entry(v).or_default() += 1;
            }
            let mut h: Vec<_> = h.into_iter().collect();
            h.sort_by_key(|x| std::cmp::Reverse(x.1));
            eprintln!(
                "form visibility flags {:?}",
                &h[..h.len().min(16)]
                    .iter()
                    .map(|(v, n)| format!("{v:#x}:{n}"))
                    .collect::<Vec<_>>()
            );
        }
        // family solids, in their family's coordinates
        progress(0.1);
        let mut by_fam: HashMap<i64, Vec<Mesh>> = HashMap::default();
        let mut voids: HashMap<i64, Vec<(i64, Mesh)>> = HashMap::default();
        // the form each of a family's solids comes from (same order)
        let mut src_of: HashMap<i64, Vec<i64>> = HashMap::default();
        // the solids hidden by default that a family parameter shows for some types
        let mut extra_fam: HashMap<i64, Vec<(i64, Mesh)>> = HashMap::default();
        for f in self.forms.iter() {
            if let Some(mut m) = self.form(f) {
                m.tubes = f.circles.iter().map(|&(c, n, seam)| {
                    let (lo, hi) = m.pos.iter().map(|p| dot(sub(p.map(|x| x as f64 / FEET), c), n)).fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), z| (lo.min(z), hi.max(z)));
                    Tube { ends: [add(c, mul(n, lo)), add(c, mul(n, hi))], seam, mat: f.mat, pattern: None }
                }).collect();
                if f.void {
                    if !family_doc {
                        voids.entry(f.fam).or_default().push((f.id, m));
                    }
                    continue;
                }
                m.runs = vec![(0, f.mat)];
                m.vis = vec![(0, f.vis)];
                m.cats = vec![(0, if f.cat > 0 { crate::rvt_annot::scoped(f.fam, f.cat) } else { -1 })];
                if self.form_shown.get(&f.id).is_some_and(|s| !s.0) {
                    if !family_doc {
                        extra_fam.entry(f.fam).or_default().push((f.id, m));
                    }
                } else if family_doc {
                    // the family file itself: its solids as they are
                    out.insert(f.id, m);
                } else {
                    by_fam.entry(f.fam).or_default().push(m);
                    src_of.entry(f.fam).or_default().push(f.id);
                }
            }
        }
        for f in self.forms2.iter() {
            let m = match f.kind {
                Kind::Revolution { sketch, a0, a1 } => self
                    .sketches
                    .get(&sketch)
                    .and_then(|sk| revolution(sk, a0, a1)),
                Kind::Sweep {
                    profile,
                    path,
                    sym,
                    off,
                    flip,
                } => match (self.sketches.get(&profile), self.sketches.get(&path)) {
                    (Some(a), Some(b)) => sweep(a, b),
                    (None, Some(b)) => self
                        .sym_profile
                        .get(&sym)
                        .and_then(|l| profile_on_path(l, off, flip, b))
                        .and_then(|a| sweep(&a, b)),
                    _ => None,
                },
                Kind::SweptBlend { path, ends } => self.sketches.get(&path).and_then(|p| self.swept_blend(p, ends, None, None)),
                Kind::Blend { first, second } => {
                    let mut sk: Vec<(&i64, &SketchData)> = self
                        .sketches
                        .iter()
                        .filter(|(_, d)| d.user == f.id)
                        .collect();
                    sk.sort_by_key(|(id, _)| **id);
                    match sk.as_slice() {
                        [(_, a), (_, b)] => blend(a, b, first, second),
                        _ => None,
                    }
                }
            };
            if m.is_none() && std::env::var_os("RVT_FORM_DEBUG").is_some() {
                let kind = match f.kind {
                    Kind::Revolution { sketch, .. } => format!(
                        "revolution sketch {sketch} known {}",
                        self.sketches.contains_key(&sketch)
                    ),
                    Kind::Sweep { profile, path, .. } => format!(
                        "sweep profile {profile} {} path {path} {}",
                        self.sketches.contains_key(&profile),
                        self.sketches.contains_key(&path)
                    ),
                    Kind::Blend { .. } => "blend".into(),
                    Kind::SweptBlend { path, .. } => format!("swept blend path {path} {}", self.sketches.contains_key(&path)),
                };
                eprintln!("FORM2 FAIL {} fam {} {kind}", f.id, f.fam);
            }
            if let Some(mut m) = m {
                if f.void {
                    if !family_doc {
                        voids.entry(f.fam).or_default().push((f.id, m));
                    }
                    continue;
                }
                m.runs = vec![(0, f.mat)];
                m.vis = vec![(0, f.vis)];
                m.cats = vec![(0, if f.cat > 0 { crate::rvt_annot::scoped(f.fam, f.cat) } else { -1 })];
                if self.form_shown.get(&f.id).is_some_and(|s| !s.0) {
                    if !family_doc {
                        extra_fam.entry(f.fam).or_default().push((f.id, m));
                    }
                } else if family_doc {
                    out.insert(f.id, m);
                } else {
                    by_fam.entry(f.fam).or_default().push(m);
                    src_of.entry(f.fam).or_default().push(f.id);
                }
            }
        }
        if family_doc {
            return (out, stretches);
        }
        // the voids of each family cut the solids they reach
        progress(0.25);
        for (fam, vs) in &voids {
            let Some(solids) = by_fam.get_mut(fam) else { continue };
            for m in solids.iter_mut() {
                m.cut(vs.iter().map(|v| &v.1));
            }
        }
        // families drawn only as plan symbols (no solids): their filled regions as 1 cm plates
        let solid: crate::det::HashSet<i64> = by_fam.keys().copied().collect();
        for &(id, fam, sk) in &self.regions {
            if solid.contains(&fam) {
                continue;
            }
            let Some(sd) = self.sketches.get(&sk) else {
                continue;
            };
            let (closed, _) = loops_from(&sd.curves);
            if closed.is_empty() {
                continue;
            }
            let f = Form {
                id,
                fam,
                cat: -1,
                mat: Mat::None,
                void: false,
                vis: -1,
                sketch: sk,
                loops: closed,
                circles: Vec::new(),
                start: 0.0,
                end: 0.01 / FEET,
            };
            if let Some(m) = self.form(&f) {
                by_fam.entry(fam).or_default().push(m);
            }
        }
        let plan_only: crate::det::HashSet<i64> = self
            .regions
            .iter()
            .map(|r| r.1)
            .filter(|f| !solid.contains(f) && by_fam.contains_key(f))
            .collect();
        let mut plan_insts: Vec<i64> = Vec::new();
        // the instances whose family has no solid
        let mut bare: Vec<i64> = Vec::new();
        if std::env::var_os("RVT_SHAPE_DEBUG").is_some() {
            eprintln!("forms built in {:?}", t0.elapsed());
        }
        // a `Family` element → the root of its family document (ContentDocuments GUID)
        // (the family document's elements have the root as their `m_famId`)
        let mut owner: HashMap<i64, i64> = HashMap::default();
        for (id, (f, _)) in &self.symbols {
            owner.insert(*id, *f);
        }
        for f in &self.forms {
            owner.insert(f.id, f.fam);
        }
        for f in &self.forms2 {
            owner.insert(f.id, f.fam);
        }
        for i in &self.instances {
            owner.insert(i.0, i.2);
        }
        let root_of = |fam: i64| {
            self.fam_small
                .get(&fam)
                .and_then(|v| {
                    v.iter()
                        .find_map(|s| owner.get(s).copied().filter(|&r| r > 0))
                })
                .or_else(|| {
                    self.fam_guid
                        .get(&fam)
                        .and_then(|g| self.content.get(g))
                        .copied()
                })
        };
        if std::env::var_os("RVT_SHAPE_DEBUG").is_some() {
            let roots = self
                .fam_guid
                .keys()
                .filter(|f| root_of(**f).is_some())
                .count();
            eprintln!(
                "families {} content docs {} resolved {} solids by doc {} forms2 {}",
                self.fam_guid.len(),
                self.content.len(),
                roots,
                by_fam.len(),
                self.forms2.len()
            );
            let hex = |g: &[u8; 16]| g.iter().map(|b| format!("{b:02x}")).collect::<String>();
            for (f, g) in self.fam_guid.iter().take(6) {
                eprintln!(
                    "  family {f} guid {} root {:?} solids {}",
                    hex(g),
                    root_of(*f),
                    root_of(*f).is_some_and(|r| by_fam.contains_key(&r))
                );
            }
            for (g, r) in self.content.iter().take(4) {
                eprintln!("  content {} → {r}", hex(g));
            }
            eprintln!(
                "  solids keys {:?}",
                by_fam.keys().take(12).collect::<Vec<_>>()
            );
        }
        // instances: family doc of the symbol, nested instances inside family docs
        let hosts: crate::det::HashSet<i64> = self
            .instances
            .iter()
            .map(|i| i.2)
            .filter(|&o| o > 0)
            .collect();
        let fam_of = |sym: i64| -> Option<i64> {
            let &(_, b) = self.symbols.get(&sym)?;
            [root_of(b), Some(b)]
                .into_iter()
                .flatten()
                .find(|f| *f > 0 && (by_fam.contains_key(f) || hosts.contains(f) || hosted.contains(f)))
        };
        let mut nested: HashMap<i64, Vec<(i64, i64, i64, Trf)>> = HashMap::default();
        for &(id, sym, owner, t) in &self.instances {
            if owner > 0 {
                if let Some(f) = fam_of(sym) {
                    nested.entry(owner).or_default().push((id, sym, f, t));
                }
            }
        }
        let fams: HashMap<i64, i64> = self.symbols.keys().filter_map(|&s| Some((s, fam_of(s)?))).collect();
        let fam_roots: HashMap<i64, i64> = self.symbols.values().filter_map(|&(_, b)| Some((b, root_of(b)?))).collect();
        let (fam_of, root_of) = (|sym: i64| fams.get(&sym).copied(), |fam: i64| fam_roots.get(&fam).copied());
        self.size_nested(&fams, &nested);
        // the family documents holding a family whose document is not found (what it holds is
        // not known)
        let unknown = self.instances.iter().filter(|i| i.2 > 0 && self.symbols.get(&i.1).and_then(|s| root_of(s.1)).is_none());
        let unknown: crate::det::HashSet<i64> = unknown.map(|i| i.2).collect();
        // a face-based family with only its sample host and symbols
        let empty = |f: i64| !unknown.contains(&f) && (!by_fam.contains_key(&f) || plan_only.contains(&f));
        let nothing = |f: i64| hosted.contains(&f) && no_solid(f, 0, &empty, &nested);
        let sketch_of: HashMap<i64, i64> = self.forms.iter().map(|f| (f.id, f.sketch)).collect();
        let curve_sketch: HashMap<i64, i64> = self.sketch_curves.iter().filter(|(k, _)| self.sketch_plane_id.contains_key(k)).flat_map(|(k, v)| v.iter().map(|c| (*c, *k))).collect();
        /// World box (metres) of a part's box (metres, family frame) placed by `t` (feet).
        fn placed_box(b: ([f32; 3], [f32; 3]), t: &Trf) -> ([f64; 3], [f64; 3]) {
            let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
            for k in 0..8 {
                let c = [
                    if k & 1 == 0 { b.0[0] } else { b.1[0] },
                    if k & 2 == 0 { b.0[1] } else { b.1[1] },
                    if k & 4 == 0 { b.0[2] } else { b.1[2] },
                ];
                let q = t.apply([c[0] as f64 / FEET, c[1] as f64 / FEET, c[2] as f64 / FEET]);
                for a in 0..3 {
                    lo[a] = lo[a].min(q[a] * FEET);
                    hi[a] = hi[a].max(q[a] * FEET);
                }
            }
            (lo, hi)
        }
        let cover = 0.6;
        // the types of each family document, and the extents of one of its own sizes
        let mut types_of: HashMap<i64, Vec<i64>> = HashMap::default();
        for &t in self.sym_faces.keys() {
            if let Some(f) = fam_of(t) {
                types_of.entry(f).or_default().push(t);
            }
        }
        let mut sizer = Sizer {
            shapes: &self,
            by_fam: &by_fam,
            src_of: &src_of,
            extra: &extra_fam,
            voids: &voids,
            forms2: self.forms2.iter().map(|f| (f.id, f)).collect(),
            labelled_ends: self.sketches.iter().filter(|(id, _)| self.sketch_curves.get(id).is_some_and(|l| l.iter().any(|c| self.labelled_arcs.contains_key(c)))).map(|(_, d)| d.user).collect(),
            sketch_of: &sketch_of,
            curve_sketch: &curve_sketch,
            nested: &nested,
            plan_only: &plan_only,
            types_of: &types_of,
            doc_ext: HashMap::default(),
            done: HashMap::default(),
        };
        let dbg = std::env::var_os("RVT_SHAPE_DEBUG").is_some();
        let mut st = [0usize; 6];
        let mut covered: Vec<(i64, i64, i64, Trf, Sized)> = Vec::new();
        progress(0.4);
        let step = (self.instances.len() / 100).max(1);
        for (k, &(id, sym, owner, t)) in self.instances.iter().enumerate() {
            if k % step == 0 {
                progress(0.4 + 0.55 * k as f32 / self.instances.len() as f32);
            }
            if owner > 0 {
                continue;
            }
            st[0] += 1;
            let Some(f) = fam_of(sym) else {
                if dbg {
                    let sy = self.symbols.get(&sym);
                    let r = sy.and_then(|&(_, b)| root_of(b));
                    eprintln!(
                        "NOFAM {id} sym {sym} {:?} root {:?} guid {} content-root-known {}",
                        sy,
                        r,
                        sy.is_some_and(|&(_, b)| self.fam_guid.contains_key(&b)),
                        r.is_some_and(|r| by_fam.contains_key(&r) || hosts.contains(&r))
                    );
                }
                continue;
            };
            st[1] += 1;
            if plan_only.contains(&f) {
                plan_insts.push(id);
            }
            let sized_as = sizer.parts(id, f, sym, Vec::new(), 0);
            let (parts, pb, stretch) = &*sized_as;
            if covers.contains_key(&id) {
                covered.push((id, sym, f, t, sized_as.clone()));
            }
            // (its lines and texts follow, with or without solids)
            if let Some(s) = stretch {
                if std::env::var("RVT_STRETCH_DEBUG").is_ok_and(|v| v == id.to_string()) {
                    eprintln!("STRETCH {id} sym {sym} fam {f}: {s:?}");
                }
                stretches.insert(id, s.clone());
            }
            if parts.iter().all(|m| m.tri.is_empty()) {
                if nothing(f) {
                    bare.push(id);
                }
                continue;
            }
            st[2] += 1;
            // (without those its type hides)
            let filled = parts.iter().filter(|m| !m.tri.is_empty()).count();
            let Some(&(blo, bhi)) = boxes.get(&id) else {
                let mut m = Mesh::default();
                for p in parts.iter() {
                    append(&mut m, p, &t);
                }
                out.insert(id, m);
                continue;
            };
            // the solids must lie within the instance's box: the family document holds one
            // type (its default sizes) and may hold solids hidden in the project (the sample
            // host of a hosted template, solids hidden by a type parameter): the solids out of
            // the box are left out, and the instance keeps its box when what remains does not
            // fill it
            let tol = 0.05 + 0.1 * (0..3).map(|a| bhi[a] - blo[a]).fold(0.0, f64::max);
            let inside = |(lo, hi): ([f64; 3], [f64; 3])| {
                (0..3).all(|a| lo[a] >= blo[a] - tol && hi[a] <= bhi[a] + tol)
            };
            let placed: Vec<Option<([f64; 3], [f64; 3])>> =
                pb.iter().map(|b| b.map(|b| placed_box(b, &t))).collect();
            let keep: Vec<usize> = (0..parts.len())
                .filter(|&k| placed[k].is_some_and(inside))
                .collect();
            let (mut ulo, mut uhi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
            for &k in &keep {
                let (lo, hi) = placed[k].unwrap();
                for a in 0..3 {
                    ulo[a] = ulo[a].min(lo[a]);
                    uhi[a] = uhi[a].max(hi[a]);
                }
            }
            let covered = (0..3)
                .filter(|&a| {
                    let e = bhi[a] - blo[a];
                    e < 0.1 || uhi[a] - ulo[a] >= cover * e
                })
                .count();
            // all three axes, or two when the solids lie inside the box: a door or window
            // whose box also holds its swing, frame depth or opening (the panel and trims
            // span the width and height but not the whole depth)
            // (or every solid lands inside it: its box also holds the reference planes, lines
            // and texts of its family, as an equipment's maintenance zone; doors and windows
            // excepted, their default type being stretched below)
            let covers = !keep.is_empty()
                && (covered == 3
                    || (covered == 2 && keep.len() == filled)
                    || (keep.len() == filled && !self.sym_size.contains_key(&sym)));
            if covers {
                let mut m = Mesh::default();
                for &k in &keep {
                    append(&mut m, &parts[k], &t);
                }
                if keep.len() < parts.len() {
                    st[3] += 1;
                }
                out.insert(id, m);
                continue;
            }
            if dbg {
                eprintln!("OFFBOX {id} sym {sym} fam {f} aligned {} parts {} in box {} box {blo:?} {bhi:?}", t.axis_aligned(), parts.len(), keep.len());
                if std::env::var_os("RVT_SHAPE_DEBUG2").is_some() {
                    for b in placed.iter().flatten() {
                        eprintln!("   part {:?} {:?}", b.0, b.1);
                    }
                }
            }
            st[4] += 1;
            // a door or window of another type: the solids of the family's default type
            // stretched to the type's width (family x) and height (family z, from the sill)
            if let Some(&(w, h)) = self.sym_size.get(&sym) {
                if let Some(m) = sized(parts, pb, w * FEET, h * FEET, &t, (blo, bhi), tol) {
                    st[5] += 1;
                    out.insert(id, m);
                    continue;
                }
            }
            // another type (other sizes): MEP fittings and most parametric families scale
            // with their nominal size: the solids scaled about the insertion point so that
            // their box is the instance's
            if let Some(m) = uniform_fit(parts, &placed, &t, (blo, bhi)) {
                st[5] += 1;
                out.insert(id, m);
                continue;
            }
            // else the solids in the box (else all) stretched onto it, axis by axis, when
            // the placement keeps the axes
            if t.axis_aligned() {
                let mut m = Mesh::default();
                for k in 0..parts.len() {
                    if keep.is_empty() || keep.contains(&k) {
                        append(&mut m, &parts[k], &t);
                    }
                }
                if let Some(b) = m.bbox() {
                    if fit(&mut m, b, (blo, bhi)) {
                        st[5] += 1;
                        out.insert(id, m);
                        continue;
                    }
                }
            }
            // else, when every solid lies in the box (a box that also holds a light's
            // throw or a fixture's clearance), the solids as placed
            let with_box = placed.iter().filter(|p| p.is_some()).count();
            let not_driven =
                !self.framing.iter().any(|f| f.0 == id) && !self.curtain.iter().any(|c| c.0 == id);
            if !keep.is_empty() && keep.len() == with_box && not_driven {
                let mut m = Mesh::default();
                for p in parts.iter() {
                    append(&mut m, p, &t);
                }
                st[5] += 1;
                out.insert(id, m);
                continue;
            }
            // else nearly every solid in the box (a fixture of another type whose few
            // extra solids stick out): the solids in the box
            if keep.len() * 10 >= with_box * 9 && keep.len() >= 3 && not_driven {
                let mut m = Mesh::default();
                for &k in &keep {
                    append(&mut m, &parts[k], &t);
                }
                st[5] += 1;
                out.insert(id, m);
                continue;
            }
            // else the solids, turned as placed, fit in the box but lie beside it (an
            // insertion point stored for another host face): moved to the box's centre
            if not_driven {
                let mut m = Mesh::default();
                for p in parts.iter() {
                    append(&mut m, p, &t);
                }
                if let Some((lo, hi)) = m.bbox() {
                    let fits = (0..3).all(|a| {
                        let (e, be) = ((hi[a] - lo[a]) as f64, bhi[a] - blo[a]);
                        e <= be + 0.02 && (be < 0.1 || e >= 0.4 * be)
                    });
                    if fits {
                        let d: [f64; 3] = std::array::from_fn(|a| {
                            (blo[a] + bhi[a]) / 2.0 - (lo[a] + hi[a]) as f64 / 2.0
                        });
                        for v in m.pos.iter_mut() {
                            for a in 0..3 {
                                v[a] += d[a] as f32;
                            }
                        }
                        st[5] += 1;
                        out.insert(id, m);
                    }
                }
            }
        }
        if dbg {
            eprintln!("instances placed in {:?}", t0.elapsed());
            eprintln!(
                "instances top {} family found {} solids {} trimmed {} off box {} fitted {}",
                st[0], st[1], st[2], st[3], st[4], st[5]
            );
        }
        progress(0.96);
        // the insulation of the fittings
        let dirs = covered.iter().flat_map(|(id, _, f, t, _)| self.fam_connectors.get(f).into_iter().flatten().filter_map(move |c| Some(((*id, c.index), norm(t.lin(c.out))?)))).collect();
        let at = self.connectors(&insulations, &dirs);
        let nested_ids: crate::det::HashSet<i64> = self.instances.iter().filter(|i| i.2 > 0).map(|i| i.0).collect();
        for (id, sym, f, t, parts) in &covered {
            let own = src_of.get(f).map_or(&[][..], |v| v);
            let pts = |m: &Mesh| -> Vec<V3> { m.tri.iter().flatten().map(|&i| t.apply(m.pos[i as usize].map(|x| x as f64 / FEET))).collect() };
            let all: Vec<V3> = parts.0.iter().flat_map(pts).collect();
            let past = self.takeoffs.get(id).copied();
            let conns = self.fam_connectors.get(f).map_or(&[][..], |v| v);
            let one = conns.iter().all(|c| c.form == conns[0].form);
            let mut seats: Vec<Seat> = conns.iter().map(|c| {
                let (i, form) = (c.index, c.form);
                let rect = c.rect.map(|(u, size)| {
                    let [w, h] = size.map(|(p, v)| p.and_then(|p| self.length_of(*sym, p)).unwrap_or(v));
                    (t.lin(u), w, h)
                });
                let (at, out) = at.get(&(*id, i)).map_or(([0.0; 3], None), |&(p, d)| (p, Some(d)));
                let nested = nested_ids.contains(&form);
                let (pts, form) = if let Some(k) = own.iter().position(|o| *o == form) {
                    (pts(&parts.0[k]), form)
                } else if self.ref_planes.get(f).is_some_and(|v| v.iter().any(|p| p.0 == form)) {
                    (Vec::new(), -1)
                } else {
                    // (forms joined together, or a nested family)
                    (all.clone(), form)
                };
                let radius = c.radius.filter(|_| rect.is_none()).and_then(|p| self.length_of(*sym, p)).filter(|r| *r > 0.0);
                let mut s = Seat { at, out, pts, form, rect, radius, lead: 0.0, segment: None, past: 0.0, nested };
                // (the insulation's stored ends may be older than its host: at the end of the form)
                if let Some(d) = out.filter(|&d| one && rect.is_none() && !s.pts.is_empty() && grown_section(&s.pts, at, d, 0.0).is_none()) {
                    s.at = add(at, mul(d, s.pts.iter().map(|&p| dot(sub(p, at), d)).fold(f64::NEG_INFINITY, f64::max)));
                }
                // (as long as its four corners go along together)
                if let Some((d, (l, _))) = out.filter(|_| rect.is_some()).and_then(|d| Some((mul(d, -1.0), s.section(mul(d, -1.0), 0.0)?))) {
                    let near = |a: V3, b: V3| dot(sub(a, b), sub(a, b)) < 1e-5;
                    let ends = all.iter().map(|&p| dot(sub(p, at), d)).filter(|&k| k > s.lead && l.iter().all(|&c| all.iter().any(|&q| near(q, add(c, mul(d, k))))));
                    s.lead = ends.fold(0.0, f64::max);
                }
                s
            }).collect();
            // (a transition is built between its connectors' own sizes, the others round the form)
            if seats.iter().zip(seats.iter().skip(1)).all(|(a, b)| a.radius == b.radius) {
                seats.iter_mut().for_each(|s| s.radius = None);
            }
            // (an elbow of straight pieces: it turns past the forms at its ends)
            if let Some((max, form)) = own.iter().find_map(|o| Some((*self.segmented.get(o)?, o))) {
                let max = self.sym_driven.get(form).and_then(|l| l.iter().find(|p| p.1 == SEGMENT_ANGLE)).and_then(|p| self.length_of(*sym, p.0)).unwrap_or(max);
                for s in &mut seats {
                    let (l, m) = s.out.map_or((0.0, 0.0), |d| s.pts.iter().map(|&p| dot(p, d)).fold((f64::INFINITY, f64::NEG_INFINITY), |(l, m), x| (l.min(x), m.max(x))));
                    s.lead = m - l;
                    s.segment = Some(max).filter(|m| *m > 0.01);
                }
            }
            if let (Some(past), Some(s)) = (past, seats.first_mut()) {
                s.past = past;
                seats.reverse();
            }
            for i in &covers[id] {
                covering.extend(insulate(&seats, i.grow).map(|m| (i.id, m)));
            }
        }
        let ty: HashMap<i64, i64> = insulations.iter().map(|i| (i.id, i.ty)).collect();
        for (id, mut m) in covering {
            m.runs = vec![(0, ty.get(&id).and_then(|t| self.insulation_mats.get(t)).map_or(Mat::None, |m| Mat::Elem(*m)))];
            out.insert(id, m);
        }
        // (those not rebuilt: nothing, not their box round their host)
        bare.extend(ty.into_keys().filter(|i| !out.contains_key(i)));
        // wall footings: the profile swept along the driver line; the driver stops at the
        // wall's ends, the footing at its joins, so an axis-aligned sweep is extended or
        // trimmed to the footing's box along its axis
        for (id, prof, path) in &self.footings {
            let (mut prof, mut path) = (prof.clone(), path.clone());
            if let (Some(d), Some(&(blo, bhi))) = (norm(sub(path[1], path[0])), boxes.get(id)) {
                if let Some(k) = (0..3).find(|&k| d[k].abs() > 0.9999) {
                    let (lo, hi) = (blo[k] / FEET, bhi[k] / FEET);
                    let (s0, s1) = if d[k] > 0.0 { (lo, hi) } else { (hi, lo) };
                    let shift = s0 - path[0][k];
                    for p in &mut prof {
                        p[k] += shift;
                    }
                    path[0][k] = s0;
                    path[1][k] = s1;
                }
            }
            if let Some(m) = prism(&prof, &path) {
                let e = out.entry(*id).or_default();
                let b = e.pos.len() as u32;
                e.pos.extend(m.pos);
                e.tri
                    .extend(m.tri.iter().map(|t| [t[0] + b, t[1] + b, t[2] + b]));
            }
        }
        // plan-symbol plates: the family document holds one type's sizes, the instance's
        // box its own: the plate stretched over the box's footprint
        for id in plan_insts {
            let (Some(m), Some(&(blo, bhi))) = (out.get_mut(&id), boxes.get(&id)) else {
                continue;
            };
            let Some((lo, hi)) = m.bbox() else { continue };
            for p in &mut m.pos {
                for a in 0..2 {
                    let e = (hi[a] - lo[a]) as f64;
                    if e > 1e-4 {
                        p[a] = (blo[a] + (p[a] - lo[a]) as f64 / e * (bhi[a] - blo[a])) as f32;
                    }
                }
            }
        }
        // rectangular isolated footings with no family solids: their type's outline
        for &(id, sym, owner, t) in &self.instances {
            if owner > 0 || out.contains_key(&id) {
                continue;
            }
            if let Some(&(lo, hi)) = self.footing_outline.get(&sym) {
                let mut m = Mesh::default();
                append(&mut m, &cuboid(lo, hi), &t);
                if near_box(&m, boxes.get(&id), 0.05) {
                    out.insert(id, m);
                }
            }
        }
        // instances holding their own geometry (masses)
        for (id, m) in &self.own_geom {
            if !out.contains_key(id) && near_box(m, boxes.get(id), 0.3) {
                out.insert(*id, m.clone());
            }
        }
        let mut nf = 0;
        for (id, a, b) in &self.framing {
            if out.contains_key(id) {
                continue;
            }
            let Some(&(lo, hi)) = boxes.get(id) else {
                continue;
            };
            if let Some(m) = framing_box(*a, *b, lo, hi) {
                nf += 1;
                out.insert(*id, m);
            }
        }
        // system mullions: their type's centre line and section, placed
        let mut nm = 0;
        for &(id, sym, owner, t) in &self.instances {
            if owner > 0 || out.contains_key(&id) {
                continue;
            }
            let Some(ms) = self.mullion_syms.get(&sym) else {
                continue;
            };
            let Some(local) = mullion(ms) else { continue };
            // the placement of a mullion holds the transposed rotation
            let m3 = t.m;
            let tt = Trf::new(
                [
                    m3[0], m3[3], m3[6], m3[1], m3[4], m3[7], m3[2], m3[5], m3[8],
                ],
                t.or,
            );
            let mut m = Mesh::default();
            append(&mut m, &local, &tt);
            if dbg {
                eprintln!(
                    "MULLION {id} sym {sym} mesh {:?} box {:?} trf {:?}",
                    m.bbox(),
                    boxes.get(&id),
                    t.m
                );
            }
            // the section's position across the line (border mullions sit inside the edge)
            // and the end trims come from the box: the mullion is centred on it when its
            // sizes are the box's within the trims
            let ok = match (m.bbox(), boxes.get(&id)) {
                (Some((lo, hi)), Some((blo, bhi))) => {
                    let fits =
                        (0..3).all(|k| ((hi[k] - lo[k]) as f64 - (bhi[k] - blo[k])).abs() <= 0.06);
                    if fits {
                        let d: Vec<f32> = (0..3)
                            .map(|k| {
                                ((blo[k] + bhi[k]) * 0.5 - (lo[k] + hi[k]) as f64 * 0.5) as f32
                            })
                            .collect();
                        for p in &mut m.pos {
                            for k in 0..3 {
                                p[k] += d[k];
                            }
                        }
                    }
                    fits
                }
                (_, None) => true,
                _ => false,
            };
            if ok {
                nm += 1;
                out.insert(id, m);
            }
        }
        let mut nc = 0;
        for (id, t) in &self.curtain {
            if out.contains_key(id) {
                continue;
            }
            let Some(&(lo, hi)) = boxes.get(id) else {
                continue;
            };
            if let Some(m) = oriented_box(t, lo, hi) {
                nc += 1;
                out.insert(*id, m);
            }
        }
        if dbg {
            eprintln!(
                "framing boxes {nf} of {}, curtain boxes {nc} of {}, system mullions {nm}",
                self.framing.len(),
                self.curtain.len()
            );
        }
        // materials of the solids: the instance's own parameter values, else its type's
        let syms: HashMap<i64, i64> = self.instances.iter().map(|i| (i.0, i.1)).collect();
        for (id, m) in out.iter_mut() {
            if m.runs.is_empty() {
                continue;
            }
            // the family document's parameter, matched by name to the project's
            let named = |v: &HashMap<i64, i64>, p: i64| v.get(&p).copied().or_else(|| {
                let n = self.param_names.get(&p)?;
                v.iter().find(|(k, _)| self.param_names.get(k) == Some(n)).map(|(_, e)| *e)
            });
            let value = |p: i64| self.elem_values.get(id).and_then(|v| named(v, p)).or_else(|| syms.get(id).and_then(|s| self.elem_values.get(s)).and_then(|v| named(v, p)));
            let elem = |m: Mat| match m {
                Mat::Param(p) => value(p),
                Mat::Elem(e) => Some(e),
                _ => None,
            };
            m.tubes.retain_mut(|t| {
                t.pattern = elem(t.mat).and_then(|e| self.mat_patterned.get(&e)).copied();
                t.pattern.is_some()
            });
            let ends = m.runs.iter().skip(1).map(|r| r.0).chain([m.tri.len() as u32]);
            m.clear = m.runs.iter().zip(ends).filter(|(r, _)| elem(r.1).is_some_and(|e| self.mat_clear.contains(&e))).map(|(r, end)| (r.0, end)).collect();
            for r in m.runs.iter_mut() {
                let e = elem(r.1);
                if e.is_some_and(|e| self.mat_cut.contains(&e)) {
                    m.cut_hatched = true;
                }
                // shortcut: one colour for the whole element, until a cut one of several is met
                m.cut_fill = m.cut_fill.or(e.and_then(|e| self.mat_cut_solid.get(&e)).copied());
                if e.is_some_and(|e| self.mat_patterned.contains_key(&e)) {
                    m.patterned = true;
                }
                r.1 = e.and_then(|e| self.mat_colors.get(&e)).map_or(Mat::None, |c| Mat::Color(*c));
            }
        }
        // an element with an empty mesh is drawn with nothing, not even its box
        out.retain(|_, m| !m.tri.is_empty());
        out.extend(bare.into_iter().map(|id| (id, Mesh::default())));
        (out, stretches)
    }

    /// Rails: a 5 cm square bar hanging under their top line; railings: balusters along
    /// their top rail (else their path sketch) down to the bottom of their box.
    fn rails_and_railings(
        &self,
        boxes: &HashMap<i64, ([f64; 3], [f64; 3])>,
        out: &mut HashMap<i64, Mesh>,
    ) {
        let path_of = |id: i64| -> Vec<V3> {
            let Some(sk) = self.sketches.get(&id) else {
                return vec![];
            };
            let mut pts: Vec<V3> = Vec::new();
            for c in &sk.curves {
                for &p in c {
                    if pts
                        .last()
                        .is_none_or(|q| dot(sub(*q, p), sub(*q, p)).sqrt() > 1e-6)
                    {
                        pts.push(p);
                    }
                }
            }
            pts
        };
        let bar = 0.05 / FEET;
        let mut rail_path: HashMap<i64, Vec<V3>> = HashMap::default();
        for &(id, p) in &self.rails {
            let pts = path_of(p);
            if let Some(m) = swept_band(&pts, bar / 2.0, -bar, 0.0) {
                out.insert(id, m);
                rail_path.insert(id, pts);
            }
        }
        for (id, sk, rails) in &self.railings {
            let Some(&(blo, bhi)) = boxes.get(id) else {
                continue;
            };
            let (zlo, zhi) = (blo[2] / FEET, bhi[2] / FEET);
            // posts from the top rail's line (less the bar), else from the sketch up to the box top
            let (top, drop) = match rails.iter().find_map(|r| rail_path.get(r)) {
                Some(p) => {
                    let zmin = p.iter().map(|q| q[2]).fold(f64::INFINITY, f64::min);
                    (p.clone(), (zmin - zlo).clamp(0.3 / FEET, 2.0 / FEET))
                }
                None => {
                    let p = path_of(*sk);
                    if p.is_empty() {
                        continue;
                    }
                    let base = p
                        .iter()
                        .map(|q| q[2])
                        .fold(f64::INFINITY, f64::min)
                        .max(zlo);
                    let h = zhi - base;
                    if !(h > 0.1) {
                        continue;
                    }
                    (
                        p.iter().map(|q| [q[0], q[1], q[2] - base + zhi]).collect(),
                        h,
                    )
                }
            };
            let post = 0.02 / FEET;
            let step = 0.12 / FEET;
            let mut m = Mesh::default();
            for i in 0..top.len().saturating_sub(1) {
                let (a, b) = (top[i], top[i + 1]);
                let len = dot(sub(b, a), sub(b, a)).sqrt();
                let n = (len / step).ceil().max(1.0) as usize;
                for k in 0..=n {
                    if k == n && i + 2 < top.len() {
                        continue; // shared with the next segment
                    }
                    let t = k as f64 / n as f64;
                    let c = add(a, mul(sub(b, a), t));
                    let pst = [[c[0] - post, c[1], c[2]], [c[0] + post, c[1], c[2]]];
                    if let Some(q) = swept_band(&pst, post, -drop, -bar.min(drop * 0.5)) {
                        let base = m.pos.len() as u32;
                        m.pos.extend(q.pos);
                        m.tri.extend(
                            q.tri
                                .iter()
                                .map(|t| [t[0] + base, t[1] + base, t[2] + base]),
                        );
                    }
                }
            }
            if !m.tri.is_empty() {
                out.insert(*id, m);
            }
        }
    }

    fn wall(&self, w: &Wall, boxes: &HashMap<i64, ([f64; 3], [f64; 3])>) -> Option<Mesh> {
        let z = [0.0, 0.0, 1.0];
        let d = norm([w.d[0], w.d[1], 0.0])?;
        let n = norm(cross(d, z))?;
        let f = Frame {
            o: w.o,
            u: d,
            v: z,
            n,
        };
        // thickness: side faces (normal ∥ n) and the faces across the wall (ends, top, bottom)
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for &(o, x, y, env) in &w.planes {
            let Some(pn) = norm(cross(x, y)) else {
                continue;
            };
            let off = dot(sub(o, w.o), n);
            if dot(pn, n).abs() > 0.99 {
                lo = lo.min(off);
                hi = hi.max(off);
            }
            for (axis, (a, b)) in [(x, (env[0], env[2])), (y, (env[1], env[3]))] {
                let k = dot(axis, n);
                if k.abs() > 0.99 && a.is_finite() && b.is_finite() && (b - a).abs() < 50.0 {
                    lo = lo.min(off + k * a).min(off + k * b);
                    hi = hi.max(off + k * a).max(off + k * b);
                }
            }
        }
        if !(hi - lo > 1e-4 && hi - lo < 50.0) {
            return None;
        }
        // ends (faces across the location line: joins may move them) and bottom / top faces
        let (mut e0, mut e1) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut z0, mut z1) = (f64::INFINITY, f64::NEG_INFINITY);
        for &(o, x, y, env) in &w.planes {
            let Some(pn) = norm(cross(x, y)) else {
                continue;
            };
            for (axis, (a, b)) in [(x, (env[0], env[2])), (y, (env[1], env[3]))] {
                if !(a.is_finite() && b.is_finite() && (b - a).abs() < 3e3) {
                    continue;
                }
                let k = dot(axis, d);
                if k.abs() > 0.99 {
                    let e = dot(sub(o, w.o), d);
                    e0 = e0.min(e + k * a).min(e + k * b);
                    e1 = e1.max(e + k * a).max(e + k * b);
                }
                if axis[2].abs() > 0.99 {
                    let e = o[2] - w.o[2];
                    z0 = z0.min(e + axis[2] * a).min(e + axis[2] * b);
                    z1 = z1.max(e + axis[2] * a).max(e + axis[2] * b);
                }
            }
            if dot(pn, d).abs() > 0.99 {
                let e = dot(sub(o, w.o), d);
                e0 = e0.min(e);
                e1 = e1.max(e);
            }
            if pn[2].abs() > 0.99 {
                z0 = z0.min(o[2] - w.o[2]);
                z1 = z1.max(o[2] - w.o[2]);
            }
        }
        let (t0, t1) = (w.ends.0.min(w.ends.1), w.ends.0.max(w.ends.1));
        if std::env::var_os("RVT_SHAPE_DEBUG").is_some() {
            eprintln!("wall {} planes {} thick {lo}..{hi} ends {t0}..{t1} faces {e0}..{e1} z {z0}..{z1} loops {}", w.id, w.planes.len(), w.loops.len());
        }
        let mut loops: Vec<Vec<[f64; 2]>> = w
            .loops
            .iter()
            .map(|l| l.iter().map(|&p| f.uv(p)).collect())
            .collect();
        if loops.is_empty() {
            if !(z1 - z0 > 1e-3 && z1 - z0 < 3e3) {
                return None;
            }
            loops.push(vec![[t0, z0], [t1, z0], [t1, z1], [t0, z1]]);
        }
        // move the profile's end points to the end faces when those lie a little beyond (joins)
        let umin = loops
            .iter()
            .flatten()
            .map(|p| p[0])
            .fold(f64::INFINITY, f64::min);
        let umax = loops
            .iter()
            .flatten()
            .map(|p| p[0])
            .fold(f64::NEG_INFINITY, f64::max);
        let reach = (hi - lo) * 3.0 + 0.3;
        // joins are not stored with the wall; along a grid axis the element box shows them
        if let Some((bmin, bmax)) = boxes.get(&w.id) {
            if let Some(k) = (0..2).find(|&k| d[k].abs() > 0.9999) {
                let a = (bmin[k] / FEET - w.o[k]) * d[k].signum();
                let b = (bmax[k] / FEET - w.o[k]) * d[k].signum();
                e0 = e0.min(a.min(b));
                e1 = e1.max(a.max(b));
            }
        }
        let lo_end = if e0 < umin && umin - e0 < reach {
            e0
        } else {
            umin
        };
        let hi_end = if e1 > umax && e1 - umax < reach {
            e1
        } else {
            umax
        };
        for p in loops.iter_mut().flatten() {
            if (p[0] - umin).abs() < 1e-6 {
                p[0] = lo_end;
            } else if (p[0] - umax).abs() < 1e-6 {
                p[0] = hi_end;
            }
        }
        // the loops must lie in the wall's plane
        if w.loops
            .iter()
            .flatten()
            .any(|&p| dot(sub(p, w.o), n).abs() > (hi - lo).abs() + 1.0)
        {
            return None;
        }
        let mut cuts = Vec::new();
        for c in &w.cutters {
            let Some((blo, bhi)) = boxes.get(c) else {
                continue;
            };
            let mut r = [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ];
            let mut wr = (f64::INFINITY, f64::NEG_INFINITY);
            for k in 0..8 {
                let p = [
                    if k & 1 == 0 { blo[0] } else { bhi[0] },
                    if k & 2 == 0 { blo[1] } else { bhi[1] },
                    if k & 4 == 0 { blo[2] } else { bhi[2] },
                ];
                let p = mul(p, 1.0 / FEET);
                let q = f.uv(p);
                r = [
                    r[0].min(q[0]),
                    r[1].min(q[1]),
                    r[2].max(q[0]),
                    r[3].max(q[1]),
                ];
                let o = dot(sub(p, w.o), n);
                wr = (wr.0.min(o), wr.1.max(o));
            }
            // only an insert across the wall (its box spans the wall's thickness)
            if wr.0 <= lo + 0.02 && wr.1 >= hi - 0.02 && r[2] - r[0] > 0.05 && r[3] - r[1] > 0.05 {
                cuts.push(r);
            }
        }
        let m = solid(&f, &loops, &cuts, lo, hi, None);
        (!m.tri.is_empty()).then_some(m)
    }

    fn form(&self, fm: &Form) -> Option<Mesh> {
        let (o, x, y) = match self.sketch_planes.get(&fm.sketch) {
            Some(&p) => p,
            None => {
                // plane of the loops (Newell), origin at the first point
                let l = &fm.loops[0];
                let mut nn = [0.0; 3];
                for i in 0..l.len() {
                    let (a, b) = (l[i], l[(i + 1) % l.len()]);
                    nn = add(nn, cross(a, b));
                }
                let nz = norm(nn)?;
                let x = norm(sub(l[1], l[0]))?;
                (l[0], x, cross(nz, x))
            }
        };
        let u = norm(x)?;
        let nz = norm(cross(x, y))?;
        let v = cross(nz, u);
        let f = Frame { o, u, v, n: nz };
        if fm
            .loops
            .iter()
            .flatten()
            .any(|&p| dot(sub(p, o), nz).abs() > 1e-3 * (1.0 + dot(sub(p, o), sub(p, o)).sqrt()))
        {
            return None;
        }
        let loops: Vec<Vec<[f64; 2]>> = fm
            .loops
            .iter()
            .map(|l| l.iter().map(|&p| f.uv(p)).collect())
            .collect();
        if !((fm.end - fm.start).abs() > 1e-6 && (fm.end - fm.start).abs() < 1e4) {
            return None;
        }
        let m = solid(&f, &loops, &[], fm.start, fm.end, None);
        (!m.tri.is_empty()).then_some(m)
    }
}

/// The parts (family frame, metres) placed by `t` and scaled about the insertion point by the
/// factor that best matches their world box (`placed`: the unscaled one per part) to `to`;
/// `None` when no single factor gives that box (within 2 cm + 8 % of its size).
fn uniform_fit(
    parts: &[Mesh],
    placed: &[Option<([f64; 3], [f64; 3])>],
    t: &Trf,
    to: ([f64; 3], [f64; 3]),
) -> Option<Mesh> {
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for (l, h) in placed.iter().flatten() {
        for a in 0..3 {
            lo[a] = lo[a].min(l[a]);
            hi[a] = hi[a].max(h[a]);
        }
    }
    let o = [t.or[0] * FEET, t.or[1] * FEET, t.or[2] * FEET];
    // factor per axis from the box size, on the axes with some extent
    let mut ks: Vec<f64> = (0..3)
        .filter(|&a| hi[a] - lo[a] > 0.01 && to.1[a] - to.0[a] > 0.01)
        .map(|a| (to.1[a] - to.0[a]) / (hi[a] - lo[a]))
        .collect();
    if ks.is_empty() {
        return None;
    }
    ks.sort_by(f64::total_cmp);
    let k = ks[ks.len() / 2];
    if !(0.1..=10.0).contains(&k) || (k - 1.0).abs() < 1e-3 {
        return None;
    }
    let size = (0..3).map(|a| to.1[a] - to.0[a]).fold(0.0, f64::max);
    let tol = 0.02 + 0.08 * size;
    for a in 0..3 {
        let (l, h) = (o[a] + k * (lo[a] - o[a]), o[a] + k * (hi[a] - o[a]));
        if (l - to.0[a]).abs() > tol || (h - to.1[a]).abs() > tol {
            return None;
        }
    }
    let flip = t.det() < 0.0;
    let mut m = Mesh::default();
    for p in parts {
        let base = m.pos.len() as u32;
        for q in &p.pos {
            let w = t.apply([
                q[0] as f64 * k / FEET,
                q[1] as f64 * k / FEET,
                q[2] as f64 * k / FEET,
            ]);
            m.pos.push([
                (w[0] * FEET) as f32,
                (w[1] * FEET) as f32,
                (w[2] * FEET) as f32,
            ]);
        }
        m.tri.extend(p.tri.iter().map(|tr| {
            if flip {
                [tr[0] + base, tr[2] + base, tr[1] + base]
            } else {
                [tr[0] + base, tr[1] + base, tr[2] + base]
            }
        }));
    }
    Some(m)
}

/// Maps the box `from` onto `to`, axis by axis, when the scales stay moderate.
fn fit(m: &mut Mesh, from: ([f32; 3], [f32; 3]), to: ([f64; 3], [f64; 3])) -> bool {
    let mut k = [1.0f64; 3];
    for a in 0..3 {
        let (s, d) = ((from.1[a] - from.0[a]) as f64, to.1[a] - to.0[a]);
        if s < 1e-4 {
            if d > 0.05 {
                return false;
            }
            k[a] = 1.0;
        } else {
            k[a] = d / s;
            if !(0.33..=3.0).contains(&k[a]) {
                return false;
            }
        }
    }
    for p in &mut m.pos {
        for a in 0..3 {
            let s = (from.1[a] - from.0[a]) as f64;
            p[a] = if s < 1e-4 {
                ((to.0[a] + to.1[a]) * 0.5) as f32
            } else {
                (to.0[a] + (p[a] - from.0[a]) as f64 * k[a]) as f32
            };
        }
    }
    true
}

fn slab(sl: &Slab) -> Option<Mesh> {
    let (b, t) = match sl.range {
        Some(r) => r,
        None => {
            // horizontal faces
            let zs: Vec<f64> = sl
                .planes
                .iter()
                .filter(|(_, x, y, _)| norm(cross(*x, *y)).is_some_and(|n| n[2].abs() > 0.99))
                .map(|(o, _, _, _)| o[2])
                .collect();
            let lo = zs.iter().copied().fold(f64::INFINITY, f64::min);
            let hi = zs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            if hi - lo > 1e-4 {
                (lo, hi)
            } else {
                // a single face (ceilings without thickness): a thin slab under the sketch
                let z = sl.loops[0][0][2];
                (z - 0.03, z)
            }
        }
    };
    // horizontal loops only (sloped slabs keep their box)
    let z0 = sl.loops[0][0][2];
    if sl.loops.iter().flatten().any(|p| (p[2] - z0).abs() > 1e-3) {
        return None;
    }
    let f = Frame {
        o: [0.0; 3],
        u: [1.0, 0.0, 0.0],
        v: [0.0, 1.0, 0.0],
        n: [0.0, 0.0, 1.0],
    };
    let loops: Vec<Vec<[f64; 2]>> = sl
        .loops
        .iter()
        .map(|l| l.iter().map(|p| [p[0], p[1]]).collect())
        .collect();
    let m = solid(&f, &loops, &[], b, t, None);
    (!m.tri.is_empty()).then_some(m)
}

/// Names of the classes read (for probes).
pub fn classes() -> &'static [&'static str] {
    &Shapes::CLASSES
}

#[cfg(test)]
mod tests {
    #[test]
    fn round_profile_grows_both_ways() {
        let circle = |r: f64| (0..=16).map(|i| (i as f64 / 16.0 * std::f64::consts::TAU).sin_cos()).map(|(y, x)| [r * x, r * y, 0.0]).collect::<Vec<_>>();
        let square = vec![[-0.5, -0.5, 0.0], [0.5, -0.5, 0.0], [0.5, 0.5, 0.0], [-0.5, 0.5, 0.0], [-0.5, -0.5, 0.0]];
        let mut sh = super::Shapes::default();
        // profile 1's own parameter 11 at 0.5, driven by its host's 21, which type 2 puts at 1
        sh.sym_driven.insert(1, vec![(21, 11)]);
        sh.sym_lengths.insert(1, [(11, 0.5)].into_iter().collect());
        sh.sym_lengths.insert(2, [(21, 1.0)].into_iter().collect());
        sh.param_names.insert(21, "p".into());
        assert_eq!(sh.profile_scale(1, 2, &[circle(0.5)]), [2.0, 2.0]); // its radius
        assert_eq!(sh.profile_scale(1, 2, &[circle(0.25)]), [2.0, 2.0]); // its diameter
        assert_eq!(sh.profile_scale(1, 2, &[square]), [2.0, 1.0]);
    }

    /// A circle whose labelled diameter the type changes stays round, whatever the planes do.
    #[test]
    fn labelled_circle_stays_round() {
        let tube = super::Tube { ends: [[0.0; 3], [0.0, 0.0, 1.0]], seam: [0.5, 0.0, 0.0], mat: super::Mat::None, pattern: None };
        let f = super::FEET as f32;
        let m = super::Mesh { pos: vec![[0.5 * f, 0.0, 0.0], [0.0, 0.5 * f, f]], tubes: vec![tube], ..Default::default() };
        let st = super::Stretch([vec![(-0.5, -0.8), (0.5, 0.8)], vec![(0.0, 0.0)], vec![(0.0, 0.0), (1.0, 4.0)]]);
        let mut sh = super::Shapes::default();
        sh.labelled_radii.insert(1, vec![(7, 1.0, [0.0; 3], 0.5)]);
        sh.sym_lengths.insert(2, [(7, 2.0)].into_iter().collect());
        let mut out = st.mesh(&m);
        sh.round(1, 2, &m, &mut out);
        let near = |p: [f32; 3], q: [f32; 3]| (0..3).all(|i| (p[i] - q[i] * f).abs() < 1e-5);
        assert!(near(out.pos[0], [1.0, 0.0, 0.0]) && near(out.pos[1], [0.0, 1.0, 4.0]), "{:?}", out.pos);
        assert_eq!((out.tubes[0].seam, out.tubes[0].ends[1]), ([1.0, 0.0, 0.0], [0.0, 0.0, 4.0]));
    }

    #[test]
    fn sketch_follows_its_own_planes() {
        use super::Stretch;
        // two planes at 0 part in the type (to 0 and -1): a sketch goes with the one it is on
        let base = Stretch([vec![(0.0, 0.0), (1.0, 2.0)], Vec::new(), Vec::new()]);
        let st = base.with([(0, 0.0, -1.0)].iter());
        assert_eq!((st.map(0, 0.0), st.map(0, 1.0)), (-1.0, 2.0));
        // its own disagreeing: as the family
        assert_eq!(base.with([(0, 0.0, -1.0), (0, 0.0, 0.0)].iter()).map(0, 0.0), 0.0);
    }

    #[test]
    fn leg_turns_with_its_elbow() {
        use super::*;
        // a quarter turn about the origin of radius 1, then a leg of 1; the type: radius 2, 180
        // degrees, a leg of 3
        let arc = Exact::Arc { c: [0.0; 3], x: [1.0, 0.0, 0.0], y: [0.0, 1.0, 0.0], r: 1.0, t0: 0.0, t1: std::f64::consts::FRAC_PI_2 };
        let mut s = Shapes::default();
        s.param_names = [(1, "a"), (2, "r"), (3, "l"), (11, "a"), (12, "r"), (13, "l")].map(|(k, v)| (k, v.to_string())).into_iter().collect();
        s.sym_lengths.insert(20, [(11, std::f64::consts::PI), (12, 2.0), (13, 3.0)].into_iter().collect());
        s.labelled_angles.insert(9, vec![(1, std::f64::consts::FRAC_PI_2)]);
        s.labelled_radii.insert(9, vec![(2, 1.0, [0.0; 3], 1.0)]);
        s.labelled_lines.insert(101, 3);
        s.curve_src = [(200, 100), (201, 101)].into_iter().collect();
        s.sketch_curves.insert(50, vec![200, 201]);
        let leg = (Exact::Line([0.0, 1.0, 0.0], [-1.0, 1.0, 0.0]), [-1.0, 1.0, 0.0]);
        s.sketches.insert(50, SketchData { user: 7, plane: None, curves: Vec::new(), exact: vec![arc, leg.0] });
        let f = Form2 { id: 7, fam: 9, cat: -1, mat: Mat::None, void: false, vis: -1, kind: Kind::Sweep { profile: -1, path: 50, sym: -1, off: [0.0; 3], flip: false } };
        let t = s.turns(&[&f], 20, &|_, _| Stretch::default());
        let l = t[0].line([0.0, 1.0, 0.0], leg.1).unwrap();
        let near = |p: V3, q: V3| dot(sub(p, q), sub(p, q)) < 1e-12;
        assert!(near(l[0], [-2.0, 0.0, 0.0]) && near(l[1], [-2.0, -3.0, 0.0]), "{l:?}");
        // a line before the arc stays its own
        assert!(t[0].line([1.0, -1.0, 0.0], [1.0, 0.0, 0.0]).is_none());
    }

    #[test]
    fn nested_type_at_the_hosts_length() {
        use super::*;
        // a plane at 1 from the centre one, by a labelled length; the host gives 3
        let mut s = Shapes::default();
        let x = [1.0, 0.0, 0.0];
        s.ref_planes.insert(9, vec![(101, 1, [0.0; 3], x), (102, 14, x, x)]);
        s.plane_dims.insert(9, vec![PlaneDim { planes: vec![101, 102], label: Some(31), equal: false, locked: false }]);
        s.param_names = [(31, "w".to_string()), (32, "w".to_string())].into_iter().collect();
        let mut faces = vec![None; 10];
        faces[1] = Some(([0.0; 3], x));
        faces[9] = Some((x, x));
        let new = s.place_planes(9, &faces, &[(32, 3.0)].into_iter().collect()).unwrap();
        assert!((new[9].unwrap().0[0] - 3.0).abs() < 1e-9 && new[1].unwrap().0[0].abs() < 1e-9, "{new:?}");
        // the host drives the nested type's own parameter, not its instance's
        let t = Trf::new([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0], [0.0; 3]);
        s.instances.push((1, 20, -1, t));
        s.sym_lengths = [(20, [(31, 3.0)].into_iter().collect()), (30, [(41, 1.0)].into_iter().collect())].into_iter().collect();
        s.sym_driven.insert(30, vec![(31, 41)]);
        s.size_nested(&[(20, 8)].into_iter().collect(), &[(8, vec![(10, 30, 7, t)])].into_iter().collect());
        assert_eq!(s.sym_lengths[&s.nested_type[&(20, 10)]][&41], 3.0);
    }

    #[test]
    fn insulation_round_fittings() {
        use super::*;
        let seat = |at: V3, out: V3, pts: Vec<V3>, form: i64| Seat { at, out: Some(out), pts, form, rect: None, radius: None, lead: 0.0, segment: None, past: 0.0, nested: false };
        let square = |x: f64| [[x, -1.0, -1.0], [x, 1.0, -1.0], [x, 1.0, 1.0], [x, -1.0, 1.0]];
        let size = |m: Mesh| m.bbox().map(|(lo, hi)| (lo.map(|x| (x as f64 / FEET * 100.0).round() / 100.0), hi.map(|x| (x as f64 / FEET * 100.0).round() / 100.0))).unwrap();
        let x = [1.0, 0.0, 0.0];
        // a cap 2 deep: as thick past its end as round it
        let cap = seat([0.0; 3], mul(x, -1.0), [square(0.0), square(2.0)].concat(), 7);
        assert_eq!(size(insulate(&[cap], 0.5).unwrap()), ([0.0, -1.5, -1.5], [2.5, 1.5, 1.5]));
        // an elbow tighter than what goes round it: nothing passes the line it turns about
        let ends = [seat([0.0; 3], mul(x, -1.0), square(0.0).to_vec(), 7), seat([1.2, 1.2, 0.0], [0.0, 1.0, 0.0], Vec::new(), 7)];
        let (lo, hi) = size(insulate(&ends, 0.5).unwrap());
        assert_eq!((lo, hi[1]), ([0.0, -1.5, -1.5], 1.2));
        assert!((hi[0] - 2.7).abs() < 0.02, "{hi:?}");
        // a round one: a circle, whatever its facets
        let pts: Vec<V3> = (0..12).map(|k| (k as f64 * std::f64::consts::TAU / 12.0).sin_cos()).map(|(s, c)| [0.0, c, s]).collect();
        let (_, round) = grown_section(&pts, [0.0; 3], x, 0.5).unwrap();
        assert!((round.unwrap().1 - 1.5).abs() < 1e-9);
    }

    #[test]
    fn nothing_solid_through_nesting() {
        use super::*;
        let t = || Trf::new([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0], [0.0; 3]);
        let nested: HashMap<i64, Vec<(i64, i64, i64, Trf)>> = [(1, vec![(10, 20, 2, t())]), (3, vec![(11, 21, 4, t())])].into_iter().collect();
        let empty = |f: i64| f != 4;
        assert!(no_solid(1, 0, &empty, &nested));
        // a nested family with a solid
        assert!(!no_solid(3, 0, &empty, &nested));
    }

    #[test]
    fn square_to_round_sides() {
        use super::*;
        let f = Frame { o: [0.0; 3], u: [1.0, 0.0, 0.0], v: [0.0, 1.0, 0.0], n: [0.0, 0.0, 1.0] };
        let sq = [[1.0, 1.0, 0.0], [-1.0, 1.0, 0.0], [-1.0, -1.0, 0.0], [1.0, -1.0, 0.0]];
        let round: Vec<V3> = (0..16).map(|i| (i as f64 / 16.0 * std::f64::consts::TAU).sin_cos()).map(|(y, x)| [x * 0.5, y * 0.5, 1.0]).collect();
        let (c, r) = cone(&sq, &round, &f).unwrap();
        assert_eq!((c.len(), r.len()), (20, 20));
        // each corner with its own quarter of the round
        for (c, r) in c.iter().zip(&r) {
            assert!(c[0] * r[0] > -1e-9 && c[1] * r[1] > -1e-9, "{c:?} {r:?}");
        }
        // not from a polygon with a notch
        assert!(cone(&[[1.0, 1.0, 0.0], [0.0, 0.1, 0.0], [-1.0, 1.0, 0.0], [0.0, -1.0, 0.0]], &round, &f).is_none());
    }

    #[test]
    fn profile_inside_an_arc_follows_its_angle() {
        use super::*;
        // drawn half way of a quarter turn; the type turns 180 degrees
        let arc = Exact::Arc { c: [0.0; 3], x: [1.0, 0.0, 0.0], y: [0.0, 1.0, 0.0], r: 1.0, t0: 0.0, t1: std::f64::consts::FRAC_PI_2 };
        let mut s = Shapes::default();
        s.param_names = [(1, "a"), (11, "a")].map(|(k, v)| (k, v.to_string())).into_iter().collect();
        s.sym_lengths.insert(20, [(11, std::f64::consts::PI)].into_iter().collect());
        s.labelled_angles.insert(9, vec![(1, std::f64::consts::FRAC_PI_2)]);
        let h = std::f64::consts::FRAC_1_SQRT_2;
        let (o, out) = ([h, h, 0.0], [h, h, 0.0]);
        let a = SketchData { user: 7, plane: Some((o, out, [0.0, 0.0, 1.0])), curves: vec![vec![o, [1.1 * h, 1.1 * h, 0.0]]], exact: Vec::new() };
        let path = SketchData { user: 7, plane: None, curves: Vec::new(), exact: vec![arc] };
        let to = s.carried(9, 20, (60, &a), &path, &Stretch::default()).unwrap().curves;
        let near = |p: V3, q: V3| dot(sub(p, q), sub(p, q)) < 1e-12;
        assert!(near(to[0][0], [0.0, 1.0, 0.0]) && near(to[0][1], [0.0, 1.1, 0.0]), "{to:?}");
    }

    #[test]
    fn stretch_between_planes() {
        // planes at 0 and 1 moved to 0 and 2; beyond the last, points move with it
        let st = super::Stretch::new([vec![(0.0, 0.0), (1.0, 2.0)], vec![], vec![(0.0, 0.0)]]).unwrap();
        assert!((st.map(0, 0.5) - 1.0).abs() < 1e-12);
        assert!((st.map(0, 3.0) - 4.0).abs() < 1e-12);
        assert!((st.map(0, -1.0) + 1.0).abs() < 1e-12);
        assert_eq!(st.map(1, 7.0), 7.0);
        // planes that would cross: no stretch
        assert!(super::Stretch::new([vec![(0.0, 1.0), (1.0, 0.0)], vec![], vec![]]).is_none());
    }

    #[test]
    fn arc_start_tangent() {
        // a quarter circle in 36 chords: its direction at the start is the tangent, not the
        // first chord's
        let p: Vec<[f64; 3]> = (0..=36).map(|i| {
            let t = std::f64::consts::FRAC_PI_2 * i as f64 / 36.0;
            [t.cos(), t.sin(), 0.0]
        }).collect();
        let t = super::start_tangent(&p).unwrap();
        assert!(t[0].abs() < 1e-9 && (t[1] - 1.0).abs() < 1e-9, "{t:?}");
        // a straight path: its direction
        let t = super::start_tangent(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]]).unwrap();
        assert!((t[0] - 1.0).abs() < 1e-12);
    }

    #[test]
    fn materials_of_faces() {
        use super::*;
        // one part for each colour and opacity, what has none in what is given instead
        let (glass, solid) = (([9, 8, 7], opacity(0.75)), ([9, 8, 7], opacity(0.0)));
        let m = Mesh { tri: vec![[0; 3], [1; 3], [2; 3], [3; 3]], runs: vec![(0, Mat::None), (1, Mat::Color(glass)), (2, Mat::Color(solid)), (3, Mat::Color(glass))], ..Default::default() };
        let grey = ([127; 3], 100);
        let parts = m.by_paint(|t| m.color_of(t).or(Some(grey)));
        assert_eq!(parts, vec![(Some(grey), vec![[0; 3]]), (Some(([9, 8, 7], 25)), vec![[1; 3], [3; 3]]), (Some(solid), vec![[2; 3]])]);
        // nested instance 5 of type 20: what its host drives, its type's value, else as it was
        let mut s = Shapes::default();
        s.param_names = [(1, "A"), (2, "A"), (3, "B"), (4, "B")].map(|(k, v)| (k, v.to_string())).into_iter().collect();
        s.sym_driven.insert(5, vec![(6, 2)]);
        s.elem_values.insert(20, [(2, 70), (4, 71)].into_iter().collect());
        assert_eq!([Mat::Param(1), Mat::Param(3), Mat::Param(9), Mat::Elem(8)].map(|p| s.hosted(p, 5, 20)), [Mat::Param(6), Mat::Elem(71), Mat::Param(9), Mat::Elem(8)]);
    }

    #[test]
    fn nested_family_as_its_host_gives_it() {
        use super::*;
        // family 1 (type 10) holds instance 5 of family 2 (type 20, twice as wide as family 2
        // is saved), shown and its form 7 shown as the type of family 1 says
        let trf = || Trf::new([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0], [10.0, 0.0, 0.0]);
        let mut s = Shapes::default();
        s.param_names = [(1, "A"), (2, "A"), (3, "B"), (4, "B"), (6, "C")].map(|(k, v)| (k, v.to_string())).into_iter().collect();
        s.form_shown = [(5, (true, 1)), (7, (true, 3))].into_iter().collect();
        s.sym_driven.insert(5, vec![(6, 4)]);
        let x = [1.0, 0.0, 0.0];
        s.ref_planes.insert(2, vec![(100, 0, [-1.0, 0.0, 0.0], x), (101, 2, [1.0, 0.0, 0.0], x)]);
        let mut faces = vec![None; 9];
        (faces[0], faces[2]) = (Some(([-2.0, 0.0, 0.0], x)), Some(([2.0, 0.0, 0.0], x)));
        s.sym_faces.insert(20, faces);
        s.sym_ints.insert(20, [(4, 1)].into_iter().collect());
        let f = FEET as f32;
        let m = Mesh { pos: vec![[-f, 0.0, 0.0], [f, 0.0, 0.0], [f, f, 0.0]], tri: vec![[0, 1, 2]], ..Default::default() };
        let mut width = |shown: i64, inner: i64| -> Option<(f32, f32)> {
            s.sym_ints.insert(10, [(2, shown), (6, inner)].into_iter().collect());
            let mut z = Sizer {
                shapes: &s,
                by_fam: &[(2, vec![m.clone()])].into_iter().collect(),
                src_of: &[(2, vec![7])].into_iter().collect(),
                extra: &HashMap::default(),
                voids: &HashMap::default(),
                forms2: HashMap::default(),
                labelled_ends: Default::default(),
                sketch_of: &HashMap::default(),
                curve_sketch: &HashMap::default(),
                nested: &[(1, vec![(5, 20, 2, trf())])].into_iter().collect(),
                plan_only: &Default::default(),
                types_of: &HashMap::default(),
                doc_ext: HashMap::default(),
                done: HashMap::default(),
            };
            let r = z.parts(9, 1, 10, Vec::new(), 0);
            r.1.iter().flatten().next().map(|b| (b.0[0] / f, b.1[0] / f))
        };
        let (a, b) = width(1, 1).unwrap();
        assert!((a - 8.0).abs() < 1e-4 && (b - 12.0).abs() < 1e-4, "{a} {b}");
        assert_eq!(width(0, 1), None);
        assert_eq!(width(1, 0), None);
    }

    #[test]
    fn array_at_the_types_count() {
        use super::*;
        // family 1 saved with two bars (forms 7 and 8, groups 70 and 80) 1 ft apart, its type 10
        // asking for four
        let f = FEET as f32;
        let bar = |x: f32| Mesh { pos: vec![[x * f, 0.0, 0.0], [(x + 0.5) * f, 0.0, 0.0], [x * f, f, 0.0]], tri: vec![[0, 1, 2]], ..Default::default() };
        let mut s = Shapes::default();
        s.param_names = [(1, "N"), (2, "N")].map(|(k, v)| (k, v.to_string())).into_iter().collect();
        s.sym_ints.insert(10, [(2, 4)].into_iter().collect());
        s.arrays.insert(1, vec![(1, 2, vec![70, 80])]);
        s.group_of = [(7, 70), (8, 80)].into_iter().collect();
        let mut z = Sizer {
            shapes: &s,
            by_fam: &[(1, vec![bar(0.0), bar(1.0)])].into_iter().collect(),
            src_of: &[(1, vec![7, 8])].into_iter().collect(),
            extra: &HashMap::default(),
            voids: &HashMap::default(),
            forms2: HashMap::default(),
            labelled_ends: Default::default(),
            sketch_of: &HashMap::default(),
            curve_sketch: &HashMap::default(),
            nested: &HashMap::default(),
            plan_only: &Default::default(),
            types_of: &HashMap::default(),
            doc_ext: HashMap::default(),
            done: HashMap::default(),
        };
        let r = z.parts(9, 1, 10, Vec::new(), 0);
        let m: Vec<&Mesh> = r.0.iter().filter(|m| !m.tri.is_empty()).collect();
        assert_eq!(m.iter().map(|m| m.tri.len()).sum::<usize>(), 4);
        assert!((m[0].bbox().unwrap().1[0] / f - 3.5).abs() < 1e-4);
    }

    #[test]
    fn double_flip_is_a_turn() {
        assert_eq!(super::flip_signs(true, true), (1.0, 1.0));
        assert_eq!(super::flip_signs(true, false), (1.0, -1.0));
        assert_eq!(super::flip_signs(false, true), (1.0, -1.0));
    }

    #[test]
    fn prism_box() {
        let prof = vec![
            [0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [2.0, 0.0, 1.0],
            [0.0, 0.0, 1.0],
        ];
        let m = prism(&prof, &[[0.0, 0.0, 0.0], [0.0, 5.0, 0.0]]).unwrap();
        let vol: f64 = m
            .tri
            .iter()
            .map(|t| {
                let p = |k: u32| m.pos[k as usize].map(|x| x as f64 / FEET);
                dot(p(t[0]), cross(p(t[1]), p(t[2]))) / 6.0
            })
            .sum();
        assert!(
            (vol - 10.0).abs() < 1e-3,
            "{vol} {} {:?}",
            m.tri.len(),
            m.pos
        );
        let c = cuboid([0.0; 3], [1.0, 2.0, 3.0]);
        assert_eq!(c.tri.len(), 12);
    }

    #[test]
    fn delaunay_grid() {
        let p: Vec<[f64; 2]> = (0..25)
            .map(|k| [(k % 5) as f64, (k / 5) as f64 + 0.01 * (k % 3) as f64])
            .collect();
        let t = super::delaunay(&p);
        // the triangles tile the convex hull (about 4 x 4), counter-clockwise
        let area: f64 = t
            .iter()
            .map(|t| {
                let (a, b, c) = (p[t[0]], p[t[1]], p[t[2]]);
                0.5 * ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]))
            })
            .inspect(|&a| assert!(a > 0.0))
            .sum();
        assert!((area - 16.0).abs() < 0.1, "{area}");
    }

    #[test]
    fn curved_wall_band() {
        // quarter circle of radius 10 ft, 1 ft thick, 10 ft high
        let path: Vec<[f64; 3]> = (0..=16)
            .map(|k| {
                let a = std::f64::consts::FRAC_PI_2 * k as f64 / 16.0;
                [10.0 * a.cos(), 10.0 * a.sin(), 0.0]
            })
            .collect();
        let m = super::swept_wall(&path, 0.5, 0.0, 10.0).unwrap();
        let (lo, hi) = m.bbox().unwrap();
        assert!((hi[2] - 3.048).abs() < 1e-4 && lo[2].abs() < 1e-6);
        assert!((hi[0] - 10.5 * 0.3048).abs() < 1e-3, "{hi:?}");
        assert_eq!(m.tri.len(), 16 * 8 + 4);
    }

    use super::*;

    fn volume(pts: &[V3], tri: &[[u32; 3]]) -> f64 {
        tri.iter()
            .map(|t| {
                dot(
                    pts[t[0] as usize],
                    cross(pts[t[1] as usize], pts[t[2] as usize]),
                ) / 6.0
            })
            .sum()
    }

    #[test]
    fn region_square_with_hole_and_cut() {
        let outer = vec![[0.0, 0.0], [4.0, 0.0], [4.0, 3.0], [0.0, 3.0]];
        let hole = vec![[1.0, 1.0], [1.0, 2.0], [2.0, 2.0], [2.0, 1.0]];
        let (p, t) = extrude_region(&[outer.clone()], &[], 0.0, 1.0);
        assert!((volume(&p, &t) - 12.0).abs() < 1e-9, "{}", volume(&p, &t));
        let (p, t) = extrude_region(&[outer.clone(), hole], &[], 0.0, 2.0);
        assert!((volume(&p, &t) - 22.0).abs() < 1e-9, "{}", volume(&p, &t));
        // a door cut from the bottom edge
        let (p, t) = extrude_region(&[outer], &[[3.0, -1.0, 3.5, 2.0]], 0.0, 1.0);
        assert!((volume(&p, &t) - 11.0).abs() < 1e-9, "{}", volume(&p, &t));
    }

    #[test]
    fn region_triangle_reversed_loop() {
        let tri = vec![[0.0, 0.0], [0.0, 2.0], [2.0, 0.0]];
        let (p, t) = extrude_region(&[tri], &[], 1.0, 0.0);
        assert!((volume(&p, &t) - 2.0).abs() < 1e-9);
    }

    #[test]
    fn chain_reorients() {
        let c = vec![
            vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]],
            vec![[1.0, 1.0, 0.0], [1.0, 0.0, 0.0]],
            vec![[1.0, 1.0, 0.0], [0.0, 0.0, 0.0]],
        ];
        let l = chain(c);
        assert_eq!(l.len(), 3);
        assert_eq!(l[2], [1.0, 1.0, 0.0]);
    }
}

/// Appends an ellipsoid centred on `c` with radii `r` (metres) to `m`.
fn ellipsoid(m: &mut Mesh, c: [f64; 3], r: [f64; 3]) {
    const LAT: u32 = 6;
    const LON: u32 = 10;
    let base = m.pos.len() as u32;
    m.pos.push([c[0] as f32, c[1] as f32, (c[2] - r[2]) as f32]);
    for i in 1..LAT {
        let th = std::f64::consts::PI * i as f64 / LAT as f64;
        let (z, s) = (-th.cos(), th.sin());
        for k in 0..LON {
            let ph = std::f64::consts::TAU * k as f64 / LON as f64;
            m.pos.push([
                (c[0] + r[0] * s * ph.cos()) as f32,
                (c[1] + r[1] * s * ph.sin()) as f32,
                (c[2] + r[2] * z) as f32,
            ]);
        }
    }
    let top = m.pos.len() as u32;
    m.pos.push([c[0] as f32, c[1] as f32, (c[2] + r[2]) as f32]);
    let ring = |i: u32, k: u32| base + 1 + i * LON + k % LON;
    for k in 0..LON {
        m.tri.push([base, ring(0, k + 1), ring(0, k)]);
        m.tri.push([top, ring(LAT - 2, k), ring(LAT - 2, k + 1)]);
    }
    for i in 0..LAT - 2 {
        for k in 0..LON {
            let (a, b, c2, d) = (
                ring(i, k),
                ring(i, k + 1),
                ring(i + 1, k),
                ring(i + 1, k + 1),
            );
            m.tri.push([a, b, d]);
            m.tri.push([a, d, c2]);
        }
    }
}

/// Appends an axis-aligned cuboid between `lo` and `hi` (metres) to `m`.
fn block(m: &mut Mesh, lo: [f64; 3], hi: [f64; 3]) {
    let c = cuboid(mul(lo, 1.0 / FEET), mul(hi, 1.0 / FEET));
    let base = m.pos.len() as u32;
    m.pos.extend(c.pos);
    m.tri.extend(
        c.tri
            .iter()
            .map(|t| [t[0] + base, t[1] + base, t[2] + base]),
    );
}

/// A simple stand-in for planting and entourage (RPC content: Revit stores a picture and a
/// box, not a mesh). Trees get a trunk and a crown, people a body and a head, cars a body and
/// a cabin, all fitted to the element box (metres).
pub fn proxy(category: i64, lo: [f64; 3], hi: [f64; 3]) -> Option<Mesh> {
    let d: V3 = sub(hi, lo);
    if d.iter().any(|x| !x.is_finite() || *x <= 0.01) || d.iter().any(|x| *x > 200.0) {
        return None;
    }
    let c = [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5];
    let mut m = Mesh::default();
    match category {
        // planting: trunk on the lower third, crown above
        -2001360 => {
            let trunk_top = lo[2] + d[2] * 0.4;
            let r = (d[0].min(d[1]) * 0.06).clamp(0.03, 0.4);
            tube(
                &mut m,
                &[
                    mul([c[0], c[1], lo[2]], 1.0 / FEET),
                    mul([c[0], c[1], trunk_top + d[2] * 0.1], 1.0 / FEET),
                ],
                r / FEET,
            );
            let rz = (hi[2] - trunk_top) * 0.5;
            ellipsoid(
                &mut m,
                [c[0], c[1], trunk_top + rz],
                [d[0] * 0.5, d[1] * 0.5, rz],
            );
        }
        -2001370 if d[2] > d[0].max(d[1]) => {
            // a standing person: body then head
            let head = (d[2] * 0.12).min(d[0].min(d[1]) * 0.5);
            let body_top = hi[2] - head * 2.0;
            ellipsoid(
                &mut m,
                [c[0], c[1], (lo[2] + body_top) * 0.5],
                [d[0] * 0.4, d[1] * 0.4, (body_top - lo[2]) * 0.5],
            );
            ellipsoid(&mut m, [c[0], c[1], hi[2] - head], [head, head, head]);
        }
        -2001370 => {
            // a vehicle: body on the lower half, a narrower cabin above
            let mid = lo[2] + d[2] * 0.5;
            block(
                &mut m,
                [lo[0], lo[1], lo[2] + d[2] * 0.12],
                [hi[0], hi[1], mid],
            );
            let (ax, sx, sy) = if d[0] >= d[1] {
                (0, d[0] * 0.2, d[1] * 0.06)
            } else {
                (1, d[0] * 0.06, d[1] * 0.2)
            };
            let _ = ax;
            block(
                &mut m,
                [lo[0] + sx, lo[1] + sy, mid],
                [hi[0] - sx, hi[1] - sy, hi[2]],
            );
        }
        _ => return None,
    }
    (!m.tri.is_empty()).then_some(m)
}
