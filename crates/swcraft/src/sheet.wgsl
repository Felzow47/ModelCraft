// A sheet's lines (feathered over a pixel, as egui's) and filled triangles: see sheet_gpu.rs.
// Lengths in physical pixels.
struct View { mid: vec2f, center: vec2f, size: vec2f, scale: f32, ppp: f32 }
@group(0) @binding(0) var<uniform> view: View;

struct Out {
    @builtin(position) pos: vec4f,
    @location(0) @interpolate(flat) color: vec3f,
    // along and across the segment, from its start
    @location(1) at: vec2f,
    // its length, half its width; no width: a triangle
    @location(2) @interpolate(flat) line: vec2f,
    @location(3) @interpolate(flat) kind: u32,
}

@vertex
fn vs(@builtin(vertex_index) i: u32, @location(0) p0: vec2f, @location(1) p1: vec2f, @location(2) p2: vec2f, @location(3) c: vec4u) -> Out {
    var o: Out;
    o.color = vec3f(c.rgb) / 255.0;
    o.kind = c.a;
    let k = view.scale * view.ppp;
    let a = (p0 - view.mid) * k;
    let b = (p1 - view.mid) * k;
    var q: vec2f;
    if (c.a & 4u) != 0u {
        // (the second triangle has no area)
        q = select(select((p2 - view.mid) * k, b, i == 1u), a, i == 0u || i > 2u);
    } else {
        // never thinner than a pixel, as Revit draws its thinnest lines
        let half = clamp(p2.x * view.scale, 1.0, 16.0) * view.ppp * 0.5;
        let len = length(b - a);
        let dir = select(vec2f(1.0, 0.0), (b - a) / max(len, 1e-12), len > 1e-12);
        let out = half + 1.0;
        let x = select(-out, len + out, i == 1u || i == 2u || i == 4u);
        let y = select(-out, out, i == 2u || i == 4u || i == 5u);
        q = a + dir * x + vec2f(-dir.y, dir.x) * y;
        o.at = vec2f(x, y);
        o.line = vec2f(len, half);
    }
    let r = (view.center * view.ppp + vec2f(q.x, -q.y)) / (view.size * view.ppp);
    o.pos = vec4f(r.x * 2.0 - 1.0, 1.0 - r.y * 2.0, 0.0, 1.0);
    return o;
}

fn cover(o: Out) -> f32 {
    let half = o.line.y;
    if half == 0.0 { return 1.0; }
    // past an end: fading over a pixel, round where another segment goes on
    let past = max(-o.at.x, o.at.x - o.line.x);
    let joined = select((o.kind & 2u) != 0u, (o.kind & 1u) != 0u, o.at.x < o.line.x * 0.5);
    if joined { return clamp(half + 0.5 - length(vec2f(max(past, 0.0), o.at.y)), 0.0, 1.0); }
    return clamp(half + 0.5 - abs(o.at.y), 0.0, 1.0) * clamp(1.0 - past, 0.0, 1.0);
}

@fragment
fn fs(o: Out) -> @location(0) vec4f {
    let a = cover(o);
    return vec4f(o.color * a, a);
}

@fragment
fn fs_srgb(o: Out) -> @location(0) vec4f {
    let a = cover(o);
    let c = o.color * a;
    return vec4f(select(pow((c + 0.055) / 1.055, vec3f(2.4)), c / 12.92, c < vec3f(0.04045)), a);
}
