//! Probe (local only): what the viewer has to show of a Revit file, for modelcraft_ref/tools/audit.py
//! to compare with Revit's own answers.
//! Usage: rvtaudit <file> <out dir> [3d] (3d: without what is drawn in 2D)
//! Writes, one JSON per line: browser.jsonl (rows of the project browser), drawn.jsonl (what is drawn
//! in 2D of each sheet, schedule and view, with its texts), frames.jsonl (views opened in 3D, their display
//! style, the elements each one hides), elems.jsonl (3D elements: category, label, colours with their opacity in % and area in m², box or shape, what the info panel says they are),
//! props.jsonl (the file's properties).
//! Usage: rvtaudit <file> <out dir> schedules
//! Only the schedules, in drawn.jsonl.
//! Usage: rvtaudit <file> <out dir> values <file of element ids>
//! Writes values.jsonl: what the file stores for these elements, by parameter ("byid": [parameter,
//! value]) and in their other fields ("other": the numbers and texts), decoded or not ("failed").
use craft_formats::rvt_browser::Schema;
use craft_formats::rvt_geom::{elements, Obj, G};
use craft_formats::{rvt, rvt_model};
use std::collections::BTreeMap;
use std::io::Write;

fn esc(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => o.extend(['\\', c]),
            c if (c as u32) < 32 => o += &format!("\\u{:04x}", c as u32),
            c => o.push(c),
        }
    }
    o + "\""
}

/// A value as JSON: plain numbers and texts only.
fn scalar(g: &G) -> Option<String> {
    match g {
        G::I(v) => Some(v.to_string()),
        G::F(v) if v.is_finite() => Some(format!("{v:?}")),
        G::S(v) if !v.is_empty() => Some(esc(v)),
        _ => None,
    }
}

/// Every value of an object and of those inside it, those of parameters apart.
fn walk(o: &Obj, byid: &mut Vec<String>, other: &mut Vec<String>) {
    let param = o.int("m_paramId");
    for (n, g) in &o.fields {
        match (g, param) {
            (G::O(x), Some(p)) => byid.extend(x.fields.iter().filter_map(|(_, g)| Some(format!("[{p},{}]", scalar(g)?)))),
            (G::O(x), None) => walk(x, byid, other),
            (G::L(l), _) => l.iter().for_each(|x| walk(x, byid, other)),
            (G::Fs(v), _) => other.extend(v.iter().take(12).filter_map(|v| scalar(&G::F(*v)))),
            (G::Ids(v), _) => other.extend(v.iter().take(12).map(|v| v.to_string())),
            (g, Some(p)) if *n != "m_paramId" => byid.extend(scalar(g).map(|v| format!("[{p},{v}]"))),
            (g, None) => other.extend(scalar(g)),
            _ => {}
        }
    }
}

fn values(file: &str, out: &std::path::Path, ids: &str) {
    let ids: std::collections::HashSet<i64> = std::fs::read_to_string(ids).unwrap().split_whitespace().filter_map(|x| x.parse().ok()).collect();
    let mut cf = cfb::CompoundFile::open(std::fs::File::open(file).unwrap()).unwrap();
    let sc = Schema::parse(&rvt_model::read_stream(&mut cf, "/Formats/Latest", 64 << 20, 64 << 20, |_| true).unwrap().data);
    let names: Vec<String> = cf.walk().filter(|e| e.is_stream()).map(|e| e.path().to_string_lossy().replace('\\', "/")).filter(|n| n.starts_with("/Partitions")).collect();
    let mut w = std::io::BufWriter::new(std::fs::File::create(out.join("values.jsonl")).unwrap());
    for n in names {
        let d = rvt_model::read_stream(&mut cf, &n, 2 << 30, 1 << 30, |_| true).unwrap().data;
        let width = rvt_model::walk_chain(&d).id_width;
        elements(&sc, &d, if width == 0 { 4 } else { width }, &|t| sc.isa(t, "Element"), |_, t, _, tr| {
            if ids.contains(&tr.id) {
                let (mut byid, mut other) = (vec![], vec![]);
                walk(&tr.root, &mut byid, &mut other);
                tr.objs.iter().for_each(|o| walk(o, &mut byid, &mut other));
                other.sort();
                other.dedup();
                writeln!(w, r#"{{"id":{},"class":{},"failed":{},"byid":[{}],"other":[{}]}}"#, tr.id, esc(sc.name(t)), tr.failed.is_some(), byid.join(","), other.join(",")).unwrap();
            }
        });
    }
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let out = std::path::Path::new(&a[1]);
    std::fs::create_dir_all(out).unwrap();
    if a.get(2).is_some_and(|x| x == "values") {
        return values(&a[0], out, &a[3]);
    }
    let file = |n: &str| std::io::BufWriter::new(std::fs::File::create(out.join(n)).unwrap());
    let s = rvt::load(std::path::Path::new(&a[0]), &Default::default()).unwrap();

    let mut w = file("props.jsonl");
    for (k, v) in &s.properties {
        writeln!(w, "[{},{}]", esc(k), esc(v)).unwrap();
    }
    let mut w = file("browser.jsonl");
    for r in &s.browser {
        writeln!(w, r#"{{"id":{},"depth":{},"kind":"{:?}","label":{},"start":{}}}"#, r.id, r.depth, r.kind, esc(&r.label), r.start).unwrap();
    }
    let mut w = file("drawn.jsonl");
    let two_d = a.get(2).is_none_or(|x| x != "3d");
    let lists: std::collections::HashSet<i64> = s.browser.iter().filter(|r| format!("{:?}", r.kind) == "Schedule").map(|r| r.id).collect();
    let only = a.get(2).is_some_and(|x| x == "schedules");
    let views = s.on_demand.iter().flat_map(|o| o.ids.iter().filter(|id| !only || lists.contains(id)).filter_map(|&id| (o.draw)(id).map(std::sync::Arc::new)));
    for d in s.sheets.iter().cloned().chain(views).take(if two_d { usize::MAX } else { 0 }) {
        let texts: Vec<String> = d.texts.iter().map(|t| format!("[{:.5},{:.5},{}]", t.pos[0], t.pos[1], esc(&t.text))).collect();
        writeln!(w, r#"{{"id":{},"lines":{},"fine":{},"strokes":{},"fills":{},"images":{},"views":{},"extent":{:?},"texts":[{}]}}"#, d.id, d.lines.len(), d.fine.len(), d.strokes.len(), d.fills.len(), d.images.len(), d.views.len(), d.extent, texts.join(",")).unwrap();
    }

    if only {
        return;
    }

    // the components' elements: each names its own, its parts (deeper) follow it
    let mut cf = cfb::CompoundFile::open(std::fs::File::open(&a[0]).unwrap()).unwrap();
    let names: Vec<(String, u64)> = cf.walk().filter(|e| e.is_stream()).map(|e| (e.path().to_string_lossy().replace('\\', "/").trim_start_matches('/').to_string(), e.len())).collect();
    let cats: BTreeMap<i64, i64> = rvt::element_boxes(&mut cf, &names, false).unwrap().iter().filter(|b| rvt_model::category_in(b.category, false).is_some()).map(|b| (b.id, b.category)).collect();
    let (mut owner, mut id) = (vec![-1i64; s.components.len()], -1);
    let mut colors: BTreeMap<i64, (i64, String, bool, Vec<[u8; 4]>, Vec<f32>)> = BTreeMap::new();
    for (i, c) in s.components.iter().enumerate().filter(|(_, c)| c.depth >= 2) {
        if let Some(rows) = s.identity.get(&i) {
            id = rows[0].1.parse().unwrap();
        }
        owner[i] = id;
        // (a part's own colour, else its category's)
        let rgb = c.mesh.and_then(|m| s.meshes[m].color).map_or([0; 4], |c| [(0, 255.0), (1, 255.0), (2, 255.0), (3, 100.0)].map(|(i, k)| (c[i] * k).round() as u8));
        let area = c.mesh.map_or(0.0, |m| {
            let m = &s.meshes[m].mesh;
            m.indices.chunks_exact(3).map(|t| {
                let [a, b, c] = [0, 1, 2].map(|k| glam::Vec3::from(m.positions[t[k] as usize]));
                (b - a).cross(c - a).length() * 0.5
            }).sum()
        });
        // a box stand-in is the unit cube, scaled
        let boxed = c.world[0] != 1.0 || c.world[12] != 0.0;
        let e = colors.entry(id).or_insert((cats[&id], c.name.clone(), boxed, vec![], vec![]));
        e.3.push(rgb);
        e.4.push(area);
    }
    let what: BTreeMap<&str, &Vec<(&str, String)>> = s.identity.values().map(|r| (r[0].1.as_str(), r)).collect();
    let mut w = file("elems.jsonl");
    for (id, (cat, name, boxed, col, areas)) in &colors {
        writeln!(w, r#"{{"id":{id},"cat":{cat},"label":{},"box":{boxed},"colors":{col:?},"areas":{areas:?},"what":[{}]}}"#, esc(name), what[id.to_string().as_str()].iter().map(|(k, v)| format!("[{},{}]", esc(k), esc(v))).collect::<Vec<_>>().join(",")).unwrap();
    }
    let mut w = file("frames.jsonl");
    for f in &s.view_frames {
        let mut hide: Vec<i64> = f.hide.iter().map(|&i| owner[i]).collect();
        hide.dedup();
        writeln!(w, r#"{{"id":{},"clip":{},"style":"{:?}","edges":{},"hide":{hide:?}}}"#, f.id, f.clip.is_some(), f.style.map(|s| s.surfaces), f.style.is_some_and(|s| s.edges)).unwrap();
    }
    println!("{} elements, {} rows, {} drawings, {} frames", colors.len(), s.browser.len(), s.sheets.len(), s.view_frames.len());
}
