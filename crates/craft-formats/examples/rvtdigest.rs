//! Probe: hashes of everything a loaded Revit file holds (each sheet and view, 3D meshes,
//! components, views, browser), to check that a change of the reader leaves it as it was.
//! Usage: rvtdigest <file.rvt>
use std::hash::{DefaultHasher, Hash, Hasher};

fn hash(v: impl std::fmt::Debug) -> u64 {
    struct W(DefaultHasher);
    impl std::fmt::Write for W {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0.write(s.as_bytes());
            Ok(())
        }
    }
    let mut w = W(DefaultHasher::new());
    let _ = std::fmt::Write::write_fmt(&mut w, format_args!("{v:?}"));
    w.0.finish()
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let s = craft_formats::rvt::load(std::path::Path::new(&a[0]), &Default::default()).unwrap();
    // (the triangles' order inside a mesh and its edges' follow maps seeded at random: sorted)
    let meshes: Vec<u64> = s
        .meshes
        .iter()
        .map(|m| {
            let p = |i: &u32| m.mesh.positions[*i as usize].map(f32::to_bits);
            let mut t: Vec<_> = m.mesh.indices.chunks(3).map(|t| t.iter().map(|i| (p(i), m.mesh.normals[*i as usize].map(|x| (x * 1000.0).round() as i32))).collect::<Vec<_>>()).collect();
            t.sort_unstable();
            let mut e: Vec<_> = m.mesh.edges.chunks(2).map(|e| (p(&e[0]).min(p(&e[1])), p(&e[0]).max(p(&e[1])))).collect();
            e.sort_unstable();
            hash((&m.name, m.color, m.mesh.face_count, t, e))
        })
        .collect();
    println!("meshes {} {:x}", meshes.len(), hash(&meshes));
    println!("components {} {:x}", s.components.len(), hash(s.components.iter().map(|c| (&c.name, c.depth, c.parent, c.world, c.mesh, c.color)).collect::<Vec<_>>()));
    println!("frames {} {:x}", s.view_frames.len(), hash(s.view_frames.iter().map(|f| (f.id, f.dir, f.up, f.region)).collect::<Vec<_>>()));
    println!("hidden {} {:x}", s.view_frames.iter().map(|f| f.hide.len()).sum::<usize>(), hash(s.view_frames.iter().map(|f| f.hide.iter().collect::<std::collections::BTreeSet<_>>()).collect::<Vec<_>>()));
    println!("edge colors {} {:x}", s.edge_colors.len(), hash(s.edge_colors.iter().collect::<std::collections::BTreeMap<_, _>>()));
    println!("browser {} {:x}", s.browser.len(), hash(&s.browser));
    println!("properties {:x} warnings {:x}", hash(&s.properties), hash(&s.warnings));
    // each drawing whole, in its order (strokes and fills by their bits: millions of them)
    let bits = |p: &[f32; 2]| p.map(f32::to_bits);
    // (the views drawn when opened, in reverse: their order must not matter)
    let views = s.on_demand.iter().flat_map(|o| o.ids.iter().rev().filter_map(|&id| (o.draw)(id).map(std::sync::Arc::new)));
    for x in s.sheets.iter().cloned().chain(views) {
        let mut h = DefaultHasher::new();
        for k in &x.strokes {
            (k.pts.len(), k.width.to_bits(), k.color).hash(&mut h);
            k.pts.iter().for_each(|p| bits(p).hash(&mut h));
        }
        for f in &x.fills {
            (f.tris.len(), f.color, f.under).hash(&mut h);
            f.tris.iter().flatten().for_each(|p| bits(p).hash(&mut h));
        }
        for i in &x.images {
            (i.rect.map(f32::to_bits), i.turns, i.front, i.image.width, &i.image.pixels).hash(&mut h);
        }
        println!("drawing {} {} {} {:x} {:x}", x.id, x.strokes.len(), x.fills.len(), h.finish(), hash((x.extent, &x.lines, &x.fine, &x.texts, &x.views)));
    }
}
