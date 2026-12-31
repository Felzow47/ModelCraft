//! Probe (local only): the 3D shape of every model element as the views draw it, to compare with
//! Revit's own (modelcraft_ref/tools/shapecheck.py runs it).
//! Usage: rvtshapes <file> <out dir> [Fine] [Medium] [Coarse] (none: Fine)
//! Writes <out dir>/<level>/index.tsv, one element per line: id, category, kind (shape, box: no
//! mesh, its box is drawn, none: nothing is drawn), number of edges, number of triangles; edges.f32
//! (6 per sharp edge) and tris.f32 (9 per triangle of a curved surface), in the same order, metres.
use craft_formats::rvt_browser::Schema;
use craft_formats::{rvt, rvt_model, rvt_shape, rvt_sheet};
use std::io::Write;

const SPRINKLERS: i64 = -2008099;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let mut cf = cfb::CompoundFile::open(std::fs::File::open(&a[0]).unwrap()).unwrap();
    let names: Vec<(String, u64)> = cf.walk().filter(|e| e.is_stream()).map(|e| (e.path().to_string_lossy().replace('\\', "/").trim_start_matches('/').to_string(), e.len())).collect();
    let boxes = rvt::element_boxes(&mut cf, &names, false).unwrap();
    let sc = Schema::parse(&rvt_model::read_stream(&mut cf, "/Formats/Latest", 64 << 20, 64 << 20, |_| true).unwrap().data);
    let mut sh = rvt_shape::Shapes::default();
    for (n, _) in names.iter().filter(|(n, _)| n.starts_with("Partitions/")) {
        let d = rvt_model::read_stream(&mut cf, &format!("/{n}"), 2 << 30, 1 << 30, |_| true).unwrap().data;
        let w = rvt_model::walk_chain(&d).id_width;
        sh.partition(&sc, &d, if w == 0 { 4 } else { w });
    }
    if let Some(cd) = rvt_model::read_stream(&mut cf, "/Global/ContentDocuments", 2 << 30, 1 << 30, |_| true) {
        sh.content_docs(&sc, &cd.data);
    }
    let mut meshes = sh.finish(&boxes.iter().filter(|b| b.id != 0).map(|b| (b.id, (b.min, b.max))).collect(), false);
    for b in boxes.iter().filter(|b| b.id != 0) {
        if !meshes.contains_key(&b.id) {
            if let Some(m) = rvt_shape::proxy(b.category, b.min, b.max) {
                meshes.insert(b.id, m);
            }
        }
    }
    let drawn: Vec<_> = boxes.iter().filter(|b| b.id != 0 && rvt_model::category_in(b.category, false).is_some()).collect();
    let levels: Vec<&str> = if a.len() > 2 { a[2..].iter().map(|s| s.as_str()).collect() } else { vec!["Fine"] };
    for l in levels {
        let level = match l {
            "Coarse" => 1,
            "Medium" => 2,
            _ => 3,
        };
        let dir = std::path::Path::new(&a[1]).join(l);
        std::fs::create_dir_all(&dir).unwrap();
        let file = |n: &str| std::io::BufWriter::new(std::fs::File::create(dir.join(n)).unwrap());
        let (mut index, mut edges, mut tris) = (file("index.tsv"), file("edges.f32"), file("tris.f32"));
        for b in &drawn {
            let (kind, e, t) = match meshes.get(&b.id) {
                // (no solid: nothing)
                Some(m) if m.tri.is_empty() => ("none", vec![], vec![]),
                Some(m) => {
                    let (e, t) = rvt_sheet::mesh_edges(m, level);
                    ("shape", e, t)
                }
                // (as the sheets do without a mesh)
                None if b.category == SPRINKLERS => ("none", vec![], vec![]),
                None => {
                    let c = |k: usize| [0, 1, 2].map(|i| if k >> i & 1 == 0 { b.min[i] } else { b.max[i] });
                    let e = (0..8).flat_map(|k| [1, 2, 4].map(|d| (k, k | d))).filter(|(k, j)| k != j).map(|(k, j)| [c(k), c(j)]).collect();
                    ("box", e, vec![])
                }
            };
            writeln!(index, "{}\t{}\t{kind}\t{}\t{}", b.id, b.category, e.len(), t.len()).unwrap();
            e.iter().flatten().flatten().for_each(|x| edges.write_all(&(*x as f32).to_le_bytes()).unwrap());
            t.iter().flatten().flatten().for_each(|x| tris.write_all(&x.to_le_bytes()).unwrap());
        }
        println!("{l}: {} elements", drawn.len());
    }
}
