//! Autodesk Revit (.rvt project, .rfa family, .rte/.rft templates): clean-room reader of the
//! public parts of the file.
//!
//! A Revit file is an OLE compound document. We only open the small, self-describing streams:
//! `BasicFileInfo` (UTF-16 "Key: value" lines: Revit build, worksharing, central model path…),
//! `RevitPreview4.0` (a PNG thumbnail after a short header), and `ProjectInformation` /
//! `PartAtom` (an Atom XML document, possibly inside a one-record ZIP, with the project or
//! family parameters). The model itself (`Global/*`, `Partitions/*`) is a proprietary,
//! gzip-compressed serialization of Revit's object database without any cached tessellation, so
//! no 3D geometry is decoded. Streams are read individually from the file: the (often hundreds of
//! megabytes) model partitions are never loaded.

use crate::{empty_scene, rvt_model};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use sw_format::{Rgba, Scene};

const MAX_SMALL: u64 = 32 << 20;

fn read_capped<F: Read + std::io::Seek>(cf: &mut cfb::CompoundFile<F>, name: &str) -> Option<Vec<u8>> {
    let len = cf.entry(name).ok()?.len();
    if len > MAX_SMALL {
        return None;
    }
    let mut st = cf.open_stream(name).ok()?;
    let mut v = Vec::with_capacity(len as usize);
    st.read_to_end(&mut v).ok()?;
    Some(v)
}

/// UTF-16LE text of `BasicFileInfo` (tries both byte alignments).
fn utf16_text(b: &[u8]) -> String {
    let dec = |off: usize| -> String {
        let u: Vec<u16> = b.get(off..).unwrap_or(&[]).chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&u)
    };
    // From 2019 the `Key: value` block sits at an odd offset after a binary header that holds
    // the path at an even one: prefer the alignment that has the keys.
    let (a, b2) = (dec(0), dec(1));
    for key in ["Worksharing:", "Revit Build:", "Format:", "Revit"] {
        if a.contains(key) {
            return a;
        }
        if b2.contains(key) {
            return b2;
        }
    }
    a
}

/// `Key: value` pairs of BasicFileInfo.
pub fn basic_file_info(b: &[u8]) -> Vec<(String, String)> {
    let text = utf16_text(b);
    let mut out = Vec::new();
    // U+0A0D: a CR LF pair read one byte off, between the binary header and the first key
    for line in text.split(['\r', '\n', '\u{0a0d}']) {
        let line: String = line.chars().filter(|c| !c.is_control()).collect();
        if let Some((k, v)) = line.split_once(": ") {
            // the first key can be glued to binary header bytes: keep its trailing words
            let k = k.rsplit(|c: char| !(c.is_ascii_alphanumeric() || " '_-".contains(c))).next().unwrap_or("").trim();
            // a value running over the binary header (bytes read one off) is not a value
            let garbled = v.chars().any(|c| ('\u{2c00}'..='\u{9fff}').contains(&c));
            if !garbled && !k.is_empty() && k.len() < 80 && k.chars().all(|c| c.is_alphanumeric() || " '_-".contains(c)) {
                out.push((k.to_string(), v.trim().to_string()));
            }
        }
    }
    // Before 2019 the build is also stored in a binary header; keep a fallback.
    if !out.iter().any(|(k, _)| k == "Revit Build") {
        if let Some(i) = text.find("Autodesk Revit") {
            let s: String = text[i..].chars().take_while(|c| !c.is_control() && *c != '\u{fffd}').take(80).collect();
            out.push(("Revit Build".into(), s));
        }
    }
    out
}

/// The Atom XML of `ProjectInformation` / `PartAtom` (plain or inside a one-record ZIP).
fn part_atom_xml(b: &[u8]) -> Option<String> {
    if b.starts_with(b"PK\x03\x04") && b.len() > 30 {
        let method = u16::from_le_bytes([b[8], b[9]]);
        let cs = u32::from_le_bytes(b[18..22].try_into().ok()?) as usize;
        let nl = u16::from_le_bytes([b[26], b[27]]) as usize;
        let xl = u16::from_le_bytes([b[28], b[29]]) as usize;
        let start = 30 + nl + xl;
        let data = b.get(start..(start + cs).min(b.len()))?;
        let raw = if method == 8 {
            let mut v = Vec::new();
            flate2::read::DeflateDecoder::new(data).take(MAX_SMALL).read_to_end(&mut v).ok()?;
            v
        } else {
            data.to_vec()
        };
        return Some(String::from_utf8_lossy(&raw).into_owned());
    }
    let s = String::from_utf8_lossy(b);
    let i = s.find('<')?;
    Some(s[i..].to_string())
}

/// Title, dates and parameters from a PartAtom document.
pub fn part_atom(xml: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(doc) = roxmltree::Document::parse(xml) else { return out };
    let root = doc.root_element();
    for c in root.children().filter(|n| n.is_element()) {
        match c.tag_name().name() {
            "title" => out.push(("Titre".into(), c.text().unwrap_or("").trim().to_string())),
            "updated" => out.push(("Mis à jour".into(), c.text().unwrap_or("").trim().replace('T', " ").replace('Z', " UTC"))),
            _ => {}
        }
    }
    if let Some(v) = doc.descendants().find(|n| n.tag_name().name() == "product-version").and_then(|n| n.text()) {
        out.push(("Version du produit".into(), v.trim().to_string()));
    }
    if let Some(cat) = doc.descendants().find(|n| n.tag_name().name() == "category").and_then(|n| n.descendants().find(|d| d.tag_name().name() == "term")).and_then(|n| n.text()) {
        out.push(("Catégorie".into(), cat.trim().to_string()));
    }
    // parameters: leaf elements of the feature groups
    let mut n = 0;
    for g in doc.descendants().filter(|n| n.tag_name().name() == "group") {
        for p in g.children().filter(|n| n.is_element() && n.tag_name().name() != "title" && n.tag_name().name() != "group") {
            let v = p.text().unwrap_or("").trim();
            if v.is_empty() {
                continue;
            }
            let k = p.attribute("displayName").map(str::to_string).unwrap_or_else(|| p.tag_name().name().replace('_', " "));
            out.push((k, v.to_string()));
            n += 1;
            if n >= 60 {
                return out;
            }
        }
    }
    out
}

/// PNG thumbnail inside `RevitPreview4.0`.
pub fn preview(b: &[u8]) -> Option<Rgba> {
    let i = memchr_png(b)?;
    let img = image::load_from_memory_with_format(&b[i..], image::ImageFormat::Png).ok()?.to_rgba8();
    Some(Rgba { width: img.width(), height: img.height(), pixels: img.into_raw() })
}

fn memchr_png(b: &[u8]) -> Option<usize> {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    b.windows(8).position(|w| w == SIG)
}

fn label(k: &str) -> Option<&'static str> {
    Some(match k {
        "Revit Build" => "Version de Revit",
        "Format" => "Format",
        "Worksharing" => "Travail partagé",
        "Username" => "Utilisateur",
        "Central Model Path" => "Modèle central",
        "Last Save Path" => "Dernier enregistrement",
        "Locale when saved" => "Langue d'enregistrement",
        "Unique Document GUID" => "GUID du document",
        "Unique Document Increments" => "Révisions",
        _ => return None,
    })
}

pub fn load(path: &Path, opts: &crate::Options) -> Result<Scene, String> {
    let ctl = opts.ctl();
    ctl.report(0.05, "Ouverture du conteneur…");
    let f = std::fs::File::open(path).map_err(|e| format!("lecture impossible : {e}"))?;
    let mut cf = cfb::CompoundFile::open(f).map_err(|_| "fichier Revit illisible (conteneur OLE invalide)".to_string())?;
    let mut s = empty_scene(path, "Revit");
    let mut names: Vec<(String, u64)> = Vec::new();
    for e in cf.walk() {
        if e.is_stream() {
            names.push((e.path().to_string_lossy().replace('\\', "/").trim_start_matches('/').to_string(), e.len()));
        }
    }
    s.stream_count = names.len();
    if !names.iter().any(|(n, _)| n == "BasicFileInfo") {
        return Err("ce fichier OLE n'est pas un fichier Revit (pas de BasicFileInfo)".into());
    }
    ctl.report(0.3, "Lecture des informations…");
    let mut props: Vec<(String, String)> = Vec::new();
    let mut french = false;
    if let Some(b) = read_capped(&mut cf, "/BasicFileInfo") {
        let bfi = basic_file_info(&b);
        french = bfi.iter().any(|(k, v)| k == "Locale when saved" && v == "FRA");
        if let Some((_, build)) = bfi.iter().find(|(k, _)| k == "Revit Build") {
            if let Some(i) = build.find("Revit ") {
                let year: String = build[i + 6..].chars().take_while(|c| c.is_ascii_digit()).collect();
                if !year.is_empty() {
                    props.push(("Revit".into(), year));
                }
            }
        }
        if let Some((_, f)) = bfi.iter().find(|(k, _)| k == "Format") {
            if f.len() == 4 && f.chars().all(|c| c.is_ascii_digit()) && !props.iter().any(|(k, _)| k == "Revit") {
                props.push(("Revit".into(), f.clone()));
            }
        }
        for (k, v) in bfi {
            if let Some(l) = label(&k) {
                if !v.is_empty() && !props.iter().any(|(pk, _)| pk == l) {
                    props.push((l.to_string(), v));
                }
            }
        }
    }
    ctl.check().map_err(|e| e.to_string())?;
    for name in ["/ProjectInformation", "/PartAtom"] {
        if let Some(xml) = read_capped(&mut cf, name).and_then(|b| part_atom_xml(&b)) {
            for (k, v) in part_atom(&xml) {
                if !props.iter().any(|(pk, pv)| *pk == k && *pv == v) {
                    props.push((k, v));
                }
            }
        }
    }
    ctl.report(0.6, "Vignette…");
    if opts.preview {
        s.preview = read_capped(&mut cf, "/RevitPreview4.0").and_then(|b| preview(&b));
    }
    let (np, sz) = names.iter().filter(|(n, _)| n.starts_with("Partitions/")).fold((0, 0u64), |a, (_, l)| (a.0 + 1, a.1 + l));
    props.push(("Données du modèle".into(), format!("{np} partition(s), {:.1} Mo (format Autodesk propriétaire)", sz as f64 / 1048576.0)));
    ctl.check().map_err(|e| e.to_string())?;
    ctl.report(0.7, "Éléments du modèle…");
    let t0 = std::time::Instant::now();
    let family = matches!(crate::ext_of(path).as_str(), "rfa" | "rft");
    // the long part, step by step so that the bar keeps moving: each pass over the partitions
    // by bytes read, then the shapes, the sheets and the scene
    let times = std::env::var_os("RVT_TIMES").is_some();
    let stage = |from: f32, to: f32, what: &'static str| {
        let ctl = &ctl;
        if times {
            eprintln!("{:7.1}s {what}", t0.elapsed().as_secs_f64());
        }
        move |f: f32| ctl.report(from + (to - from) * f.clamp(0.0, 1.0), what)
    };
    let boxes = element_boxes_with(&mut cf, &names, family, &stage(STAGES[0], STAGES[1], "Éléments du modèle…"));
    s.timings.decode = t0.elapsed();
    ctl.check().map_err(|e| e.to_string())?;
    // element shapes rebuilt from their parameters (walls, floors, family solids…), read with
    // the project browser in the same pass over the partitions
    let mut shapes = crate::rvt_shape::Shapes::default();
    // and the sheets' 2D content
    let mut sheets = crate::rvt_sheet::Sheets::default();
    sheets.french = french;
    // and what each element is (type, level, system…), its parameters
    sheets.params.ids.french = french;
    let mut sheet_ids: Vec<(i64, String, String)> = Vec::new();
    let t1 = std::time::Instant::now();
    if !family {
        let total = names.iter().filter(|(n, _)| n.starts_with("Partitions/")).map(|(_, l)| *l).sum::<u64>().max(1);
        let mut read = 0u64;
        let mut sizes = names.iter().filter(|(n, _)| n.starts_with("Partitions/")).map(|(_, l)| *l);
        let report = stage(STAGES[1], STAGES[2], "Lecture des vues et des formes…");
        report(0.0);
        let mut id_width = 4;
        let mut each = |sc: &crate::rvt_browser::Schema, d: &[u8], w: usize| {
            id_width = w;
            // a partition's share: decompressed and scanned for the views (before this call),
            // then its elements by position in it
            let size = sizes.next().unwrap_or(0);
            let (from, share) = (read as f32 / total as f32, size as f32 / total as f32);
            read += size;
            report(from + share * 0.4);
            let (step, mut next) = ((d.len() / 200).max(1), 0);
            let (a, b) = (crate::rvt_shape::Shapes::wants(sc), crate::rvt_sheet::Sheets::wants(sc));
            let c = crate::rvt_params::Params::wants(sc);
            crate::rvt_geom::elements_par(sc, d, w, &|t| a[t as usize] || b[t as usize] || c[t as usize], |at, t, _, tr| {
                if at >= next {
                    next = at + step;
                    report(from + share * (0.4 + 0.6 * at as f32 / d.len().max(1) as f32));
                }
                if a[t as usize] {
                    shapes.take(sc, t, &tr);
                }
                if b[t as usize] {
                    sheets.take(sc, t, &tr);
                }
                if c[t as usize] {
                    sheets.params.take(sc, t, &tr);
                }
            });
        };
        if let Some(m) = crate::rvt_browser::read_model_with(&mut cf, &names, MAX_PARTITION, &mut each) {
            s.browser = crate::rvt_browser::build(&m);
            let rows: crate::det::HashSet<i64> = s.browser.iter().filter(|r| r.kind == sw_format::BrowserKind::Sheet && r.id > 0).map(|r| r.id).collect();
            sheet_ids = m.views.iter().filter(|v| rows.contains(&v.id)).map(|v| (v.id, v.sheet_number.clone(), v.name.clone())).collect();
        }
        // worksets: which one holds each element (views hide some)
        if let (Some(p), Some(e)) = (
            rvt_model::read_stream(&mut cf, "/Global/PartitionTable", 256 << 20, 256 << 20, |_| true),
            rvt_model::read_stream(&mut cf, "/Global/ElemTable", 256 << 20, 256 << 20, |_| true),
        ) {
            sheets.set_worksets(&p.data, &e.data);
            sheets.params.ids.worksets = rvt_model::workset_table(&p.data).into_iter().map(|w| (w.1, w.2)).collect();
        }
        if let Some(g) = rvt_model::read_stream(&mut cf, "/Global/Latest", 256 << 20, 256 << 20, |_| true) {
            sheets.set_mep_hidden(&g.data, id_width);
        }
    } else if let Some(f) = rvt_model::read_stream(&mut cf, "/Formats/Latest", 64 << 20, 64 << 20, |_| true).filter(|f| f.verified > 0) {
        let sc = crate::rvt_browser::Schema::parse(&f.data);
        for (n, _) in names.iter().filter(|(n, _)| n.starts_with("Partitions/")) {
            let Some(inf) = rvt_model::read_stream(&mut cf, &format!("/{n}"), MAX_PARTITION, rvt_model::MAX_INFLATED, |_| true) else { continue };
            let w = rvt_model::walk_chain(&inf.data).id_width;
            shapes.partition(&sc, &inf.data, if w == 0 { 4 } else { w });
        }
    }
    // family documents stored in the project: GUID → root element (loaded family solids)
    if !family {
        if let (Some(f), Some(cd)) = (
            rvt_model::read_stream(&mut cf, "/Formats/Latest", 64 << 20, 64 << 20, |_| true).filter(|f| f.verified > 0),
            rvt_model::read_stream(&mut cf, "/Global/ContentDocuments", MAX_PARTITION, rvt_model::MAX_INFLATED, |_| true),
        ) {
            shapes.content_docs(&crate::rvt_browser::Schema::parse(&f.data), &cd.data);
            sheets.set_family_roots(shapes.family_roots());
        }
    }
    ctl.check().map_err(|e| e.to_string())?;
    let report = stage(STAGES[2], STAGES[3], "Formes 3D…");
    report(0.0);
    let mut meshes = match &boxes {
        Ok(b) => {
            let (meshes, stretches) = shapes.finish_full(&b.iter().filter(|b| b.id != 0).map(|b| (b.id, (b.min, b.max))).collect(), family, &report);
            sheets.set_stretches(stretches);
            meshes
        }
        Err(_) => Default::default(),
    };
    let mut stand_ins = crate::det::HashSet::default();
    if let Ok(b) = &boxes {
        // planting and entourage carry no mesh: a simple stand-in fitted to their box
        for b in b.iter().filter(|b| b.id != 0) {
            if meshes.contains_key(&b.id) {
                continue;
            }
            if let Some(m) = crate::rvt_shape::proxy(b.category, b.min, b.max) {
                meshes.insert(b.id, m);
                stand_ins.insert(b.id);
            }
        }
    }
    s.timings.decode += t1.elapsed();
    if std::env::var_os("RVT_BOX_CATS").is_some() {
        if let Ok(b) = &boxes {
            // diagnostic: elements per category still drawn as boxes, with one example id
            let mut by: std::collections::BTreeMap<i64, (usize, usize, i64)> = Default::default();
            for b in b.iter().filter(|b| rvt_model::category_in(b.category, false).is_some()) {
                let e = by.entry(b.category).or_default();
                e.0 += 1;
                if meshes.get(&b.id).is_none() {
                    e.1 += 1;
                    e.2 = b.id;
                    if std::env::var_os("RVT_BOX_IDS").is_some() {
                        eprintln!("box {} category {} {:?} {:?}", b.id, b.category, b.min, b.max);
                    }
                }
            }
            for (c, (n, k, x)) in by {
                eprintln!("category {c}: {n} elements, {k} boxes, e.g. {x} ({:?})", rvt_model::category_in(c, false));
            }
        }
    }
    // the model elements' edges, as the views see them (the sheets' views, plans and sections)
    // (shared with the views drawn once opened)
    let meshes: crate::det::HashMap<i64, Arc<crate::rvt_shape::Mesh>> = meshes.into_iter().map(|(id, m)| (id, Arc::new(m))).collect();
    let model = boxes.iter().filter(|_| !family).flatten().filter(|b| rvt_model::category_in(b.category, false).is_some());
    let mut edges = crate::rvt_sheet::Edges::new(model.map(|b| (b.id, b.category, b.min, b.max, meshes.get(&b.id).cloned())));
    if !sheet_ids.is_empty() {
        s.sheets = sheets.finish_edges(&sheet_ids, &edges, &stage(STAGES[3], STAGES[4], "Feuilles…")).into_iter().map(Arc::new).collect();
    }
    stage(STAGES[4], STAGES[5], "Vues de dessin…")(0.0);
    // drafting views and legends: their own drawing
    let drawings: Vec<i64> = s.browser.iter().filter(|r| matches!(r.kind, sw_format::BrowserKind::Drafting | sw_format::BrowserKind::Legend) && r.id > 0).map(|r| r.id).collect();
    s.sheets.extend(sheets.drawings(&drawings).into_iter().map(Arc::new));
    if !family {
        // how each view looks at the model (Revit view direction, crop region)
        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        if let Ok(b) = &boxes {
            for b in b.iter().filter(|b| rvt_model::category_in(b.category, false).is_some()) {
                for a in 0..3 {
                    lo[a] = lo[a].min(b.min[a]);
                    hi[a] = hi[a].max(b.max[a]);
                }
            }
        }
        if lo[0].is_finite() {
            let rows: crate::det::HashSet<i64> = s.browser.iter().filter(|r| r.id > 0).map(|r| r.id).collect();
            sheets.set_model_box(lo, hi);
            s.view_frames = sheets.frames(lo, hi).into_iter().filter(|f| rows.contains(&f.id)).collect();
        }
    }
    if let Ok(ids) = std::env::var("RVT_DUMP_IDS") {
        // diagnostics: the given elements' meshes as one OBJ file
        let mut out = String::new();
        let mut base = 1;
        for id in ids.split(',').filter_map(|x| x.parse::<i64>().ok()) {
            let Some(m) = meshes.get(&id) else { continue };
            for p in &m.pos {
                out += &format!("v {} {} {}
", p[0], p[2], -p[1]);
            }
            for t in &m.tri {
                out += &format!("f {} {} {}
", t[0] + base, t[1] + base, t[2] + base);
            }
            base += m.pos.len() as u32;
        }
        let _ = std::fs::write(std::env::var("RVT_DUMP_OUT").unwrap_or("dump.obj".into()), out);
    }
    let report = stage(STAGES[5], STAGES[6], "Assemblage de la scène…");
    report(0.0);
    let mut owners = Vec::new();
    // each face in its material's colour, Revit's default grey when it has none
    // (a family file and the stand-ins keep their category's)
    let paint = |b: &rvt_model::ElemBox, m: &crate::rvt_shape::Mesh, t: usize| {
        let layer = || {
            let l = sheets.params.ids.layer_materials(b.id).filter(|_| m.runs.is_empty())?;
            let [p, q, r] = m.tri[t].map(|i| glam::Vec3::from(m.pos[i as usize]));
            sheets.material(l[((q - p).cross(r - p).normalize_or_zero().z < -0.5) as usize])
        };
        (!family && !stand_ins.contains(&b.id)).then(|| layer().or_else(|| sheets.face_material(b.id, b.category, m, t)).unwrap_or((crate::rvt_sheet::NO_MATERIAL, 100)))
    };
    let (n, shaped) = match &boxes {
        Ok(b) => build_boxes(&mut s, b, &meshes, family, &paint, &mut owners, &report),
        Err(_) => (0, 0),
    };
    // each element's component by its family and type, with what it is
    if !family {
        for g in owners.chunk_by(|a, b| (a.1, a.2) == (b.1, b.2)).filter(|g| g[0].1 != 0) {
            let (first, id, cat) = g[0];
            let (label, rows) = sheets.params.ids.of(id, rvt_model::category(cat).map_or("", |c| c.0), sheets.workset(id));
            for (k, o) in g.iter().enumerate() {
                s.components[o.0].name = if k == 0 { label.clone() } else { format!("{label} ({})", k + 1) };
            }
            s.identity.insert(first, rows);
        }
    }
    // the edges of MEP elements in their system's colour, as Revit draws them
    // (only an element's own mesh: the box stand-ins share theirs with the category)
    let mut users: crate::det::HashMap<usize, usize> = Default::default();
    for c in &s.components {
        if let Some(m) = c.mesh {
            *users.entry(m).or_default() += 1;
        }
    }
    let colored = crate::par_map(owners.len(), |i| {
        let (c, id, cat) = owners[i];
        if !crate::rvt_sheet::SYSTEM_COLORED.contains(&cat) {
            return None;
        }
        let mi = s.components.get(c).and_then(|c| c.mesh).filter(|m| users.get(m) == Some(&1))?;
        let col = sheets.system_color(id)?;
        // a smooth pipe (in one part) gets edges along it so that its colour shows like Revit's outline
        let one = [i.checked_sub(1), Some(i + 1)].iter().flatten().all(|&j| owners.get(j).is_none_or(|o| o.1 != id));
        let mesh = meshes.get(&id).filter(|sh| one && sh.runs.is_empty()).map(|sh| sw_format::mesh::build_from_triangles(&sh.pos, &sh.tri, 12.0, true));
        Some((mi, col, mesh))
    });
    for (mi, col, mesh) in colored.into_iter().flatten() {
        if let (Some(m), Some(mesh)) = (s.meshes.get_mut(mi), mesh) {
            m.mesh = mesh;
        }
        s.edge_colors.insert(mi, col);
    }
    // what each view does not show: its switched-off categories and hidden elements
    stage(STAGES[6], STAGES[7], "Visibilité des vues…")(0.0);
    let hidden = crate::par_map(s.view_frames.len(), |i| {
        let id = s.view_frames[i].id;
        // (an element's parts follow each other: one answer for them)
        let (out, shown): (Vec<_>, Vec<_>) = owners.chunk_by(|a, b| (a.1, a.2) == (b.1, b.2)).partition(|g| sheets.view_hides(id, g[0].1, g[0].2));
        // (and the insulation of what it hides)
        let round: crate::det::HashSet<i64> = out.iter().filter_map(|g| sheets.insulation_of(g[0].1)).map(|i| i.2).collect();
        out.into_iter().chain(shown.into_iter().filter(|g| round.contains(&g[0].1))).flatten().map(|g| g.0).collect()
    });
    for (f, hide) in s.view_frames.iter_mut().zip(hidden) {
        f.hide = hide;
    }
    // plans, sections and elevations: drawn as Revit shows them (the model elements they see,
    // their annotations and datums)
    let flat: crate::det::HashSet<i64> = s.browser.iter().filter(|r| matches!(r.kind, sw_format::BrowserKind::Plan | sw_format::BrowserKind::CeilingPlan | sw_format::BrowserKind::Section | sw_format::BrowserKind::Elevation | sw_format::BrowserKind::Detail)).map(|r| r.id).collect();
    let views: Vec<i64> = s.view_frames.iter().map(|f| f.id).filter(|id| flat.contains(id)).collect();
    // schedules: their rows computed as Revit does when it opens them
    let schedules = s.browser.iter().filter(|r| r.kind == sw_format::BrowserKind::Schedule && sheets.has_schedule(r.id)).map(|r| r.id);
    let views: Vec<i64> = views.into_iter().chain(schedules).collect();
    // (once opened only: all at once they take gigabytes)
    if !views.is_empty() {
        edges.forget();
        let edges = std::sync::Mutex::new(edges);
        let draw = move |id| {
            if sheets.has_schedule(id) {
                return sheets.schedule(id);
            }
            let mut edges = edges.lock().unwrap_or_else(|e| e.into_inner());
            let sheet = sheets.drawings_with(&[id], &edges).pop();
            edges.forget();
            sheet
        };
        s.on_demand = Some(sw_format::OnDemand { ids: views, draw: Arc::new(draw) });
    }
    if n > 0 {
        props.push(("Éléments 3D".into(), format!("{n} dont {shaped} en forme reconstruite, {} en boîte englobante", n - shaped)));
        s.warnings.push(if shaped == n { WARN_SHAPES } else { WARN_SHAPES_PARTIAL }.into());
    } else {
        s.warnings.push(
            match &boxes {
                Ok(_) => NO_ELEMENTS,
                Err(_) => NO_ELEMENTS_FORMAT,
            }
            .into(),
        );
    }
    s.properties = props;
    Ok(s)
}

/// Warning when every element has its rebuilt shape (translated by the viewer).
pub const WARN_SHAPES: &str = "Revit : formes reconstruites à partir des paramètres des éléments ; les raccords et ouvertures peuvent différer légèrement de Revit.";
/// Warning when some elements stay boxes (translated by the viewer).
pub const WARN_SHAPES_PARTIAL: &str = "Revit : murs, sols, plafonds, toits, escaliers, garde-corps, structure et solides des familles incluses sont affichés avec leur forme reconstruite (plantes et entourage en silhouettes simples) ; quelques éléments sans géométrie lisible dans le projet restent des boîtes englobantes colorées par catégorie. Pour la géométrie exacte : dans Revit, Fichier › Exporter › IFC, puis ouvrez le .ifc dans ModelCraft.";
/// Warning when the file holds no placed element with a box (translated by the viewer).
pub const NO_ELEMENTS: &str = "Aucun élément 3D placé dans ce fichier";
/// Same when the element records are not recognised (Revit 2008 and similar old formats).
pub const NO_ELEMENTS_FORMAT: &str = "Aucun élément 3D placé lisible dans ce fichier (format Revit trop ancien ou non reconnu)";

/// Where each step of the element reading starts on the progress bar (from the element boxes
/// to the views' visibility), in proportion to its usual time on a large project.
const STAGES: [f32; 8] = [0.70, 0.705, 0.79, 0.85, 0.93, 0.935, 0.975, 0.998];

/// Stored size above which a partition is not read (memory bound).
const MAX_PARTITION: u64 = 2 << 30;
/// Most boxes drawn.
const MAX_BOXES: usize = 400_000;

/// The placed elements' boxes of every partition (see `rvt_model`).
pub fn element_boxes<F: Read + std::io::Seek>(cf: &mut cfb::CompoundFile<F>, names: &[(String, u64)], family: bool) -> Result<Vec<rvt_model::ElemBox>, String> {
    element_boxes_with(cf, names, family, &|_| {})
}

/// Same, telling `progress` the fraction of the partitions' bytes read.
pub fn element_boxes_with<F: Read + std::io::Seek>(cf: &mut cfb::CompoundFile<F>, names: &[(String, u64)], family: bool, progress: &dyn Fn(f32)) -> Result<Vec<rvt_model::ElemBox>, String> {
    let schema = rvt_model::read_stream(cf, "/Formats/Latest", 64 << 20, 64 << 20, |_| true).ok_or("schéma illisible")?;
    if schema.verified == 0 {
        return Err("schéma illisible".into());
    }
    let outline = rvt_model::schema_inline_tag(&schema.data, "Outline").ok_or("format de modèle non reconnu (classe Outline absente)")?;
    drop(schema);
    let mut out = Vec::new();
    let mut seen = crate::det::HashSet::default();
    let mut any_chain = false;
    let total = names.iter().filter(|(n, _)| n.starts_with("Partitions/")).map(|(_, l)| *l).sum::<u64>().max(1);
    let mut read = 0u64;
    for (n, l) in names.iter().filter(|(n, _)| n.starts_with("Partitions/")) {
        progress(read as f32 / total as f32);
        read += l;
        let Some(inf) = rvt_model::read_stream(cf, &format!("/{n}"), MAX_PARTITION, rvt_model::MAX_INFLATED, rvt_model::until_chain_end()) else { continue };
        let chain = rvt_model::walk_chain(&inf.data);
        if chain.records.is_empty() {
            continue;
        }
        any_chain = true;
        for b in rvt_model::scan_boxes(&inf.data, &chain, outline, MAX_BOXES).boxes {
            if rvt_model::category_in(b.category, family).is_some() && (!family || b.category != -1 || (0..3).all(|a| b.max[a] - b.min[a] > 1e-3)) && seen.insert((b.category, b.min.map(f64::to_bits), b.max.map(f64::to_bits))) {
                out.push(b);
            }
        }
    }
    if !any_chain {
        return Err("enregistrements d'éléments non reconnus".into());
    }
    Ok(out)
}

/// Up to this many boxes, every element is its own component (one shared unit cube per
/// category, placed and sized by its matrix: one instanced draw per category), so selection,
/// hiding and the exploded view work element by element. Above, the boxes are merged by
/// category and by zone of the model.
const PER_ELEMENT_MAX: usize = 150_000;
/// Zones per axis when merging (very large models only).
const ZONES: f64 = 16.0;

/// One group component per category with its elements (or zones) below; an element with a
/// rebuilt shape in `shapes` (by id) gets it, the others their box. Returns the number of
/// elements and how many have their shape. `paint` gives the material colour of a shape's
/// triangle (None: its category's). `owners` gets (component, element id, category) of each
/// element and zone (element id 0) component.
fn build_boxes(s: &mut Scene, boxes: &[rvt_model::ElemBox], shapes: &crate::det::HashMap<i64, Arc<crate::rvt_shape::Mesh>>, family: bool, paint: &(dyn Fn(&rvt_model::ElemBox, &crate::rvt_shape::Mesh, usize) -> Option<crate::rvt_shape::Paint> + Sync), owners: &mut Vec<(usize, i64, i64)>, progress: &dyn Fn(f32)) -> (usize, usize) {
    let t = std::time::Instant::now();
    type Cat<'a> = (Vec<&'a rvt_model::ElemBox>, [f32; 4]);
    let mut by: std::collections::BTreeMap<&'static str, Cat> = Default::default();
    // (an empty mesh: an element with no solid)
    for b in boxes.iter().filter(|b| shapes.get(&b.id).is_none_or(|m| !m.tri.is_empty())) {
        let Some((name, color)) = rvt_model::category_in(b.category, family) else { continue };
        by.entry(name).or_insert_with(|| (Vec::new(), color)).0.push(b);
    }
    let n: usize = by.values().map(|c| c.0.len()).sum();
    let root = s.components.len();
    if n == 0 {
        s.timings.mesh = t.elapsed();
        return (0, 0);
    }
    let mut shaped = 0;
    s.components.push(crate::component(&crate::stem(&s.path), 0, None, true, None));
    let per_element = n <= PER_ELEMENT_MAX;
    // zone grid for the merged mode
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for b in by.values().flat_map(|c| c.0.iter()) {
        for a in 0..3 {
            lo[a] = lo[a].min((b.min[a] + b.max[a]) * 0.5);
            hi[a] = hi[a].max((b.min[a] + b.max[a]) * 0.5);
        }
    }
    let cell: [f64; 3] = std::array::from_fn(|a| ((hi[a] - lo[a]) / ZONES).max(1e-6));
    let mut done = 0;
    for (name, (list, color)) in by {
        progress(done as f32 / n as f32);
        done += list.len();
        let group = s.components.len();
        s.components.push(crate::component(&format!("{name} ({})", list.len()), 1, Some(root), true, None));
        if per_element {
            // unit cube [0,1]³ shared by the whole category
            let unit = rvt_model::ElemBox { id: 0, category: 0, min: [0.0; 3], max: [1.0; 3] };
            let (mut pos, mut tri) = (Vec::new(), Vec::new());
            rvt_model::push_box(&unit, &mut pos, &mut tri);
            let mesh = sw_format::mesh::build_from_triangles(&pos, &tri, 30.0, true);
            s.meshes.push(sw_format::SceneMesh { name: name.to_string(), mesh, source: sw_format::MeshSource::Embedded, color: Some(color) });
            let mi = s.meshes.len() - 1;
            // the elements' own meshes, already in place; one part per material colour
            let built = crate::par_map(list.len(), |k| {
                let m = shapes.get(&list[k].id).filter(|m| !m.tri.is_empty())?;
                Some(m.by_paint(|t| paint(list[k], m, t)).into_iter().map(|(mat, tri)| (mat, sw_format::mesh::build_from_triangles(&m.pos, &tri, 30.0, true))).collect::<Vec<_>>())
            });
            for (k, (b, built)) in list.iter().zip(built).enumerate() {
                if let Some(parts) = built {
                    let id4 = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.];
                    let mut main = None;
                    for (mat, mesh) in parts {
                        let col = mat.map_or(color, |(c, o)| [c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0, o as f32 / 100.0]);
                        s.meshes.push(sw_format::SceneMesh { name: name.to_string(), mesh, source: sw_format::MeshSource::Embedded, color: Some(col) });
                        if shapes.get(&b.id).is_some_and(|m| m.clear.iter().any(|r| paint(b, m, r.0 as usize) == mat)) {
                            s.see_through.insert(s.meshes.len() - 1);
                        }
                        let (level, parent, label) = match main {
                            None => (2, Some(group), format!("{name} {}", k + 1)),
                            Some(p) => (3, Some(p), format!("{name} {} ({})", k + 1, s.meshes.len())),
                        };
                        let mut c = crate::component(&label, level, parent, false, Some(s.meshes.len() - 1));
                        c.world = id4;
                        owners.push((s.components.len(), b.id, b.category));
                        main.get_or_insert(s.components.len());
                        s.components.push(c);
                    }
                    shaped += 1;
                    continue;
                }
                let (o, sz) = rvt_model::box_extent(b);
                let mut c = crate::component(&format!("{name} {}", k + 1), 2, Some(group), false, Some(mi));
                c.world = [sz[0], 0., 0., 0., 0., sz[1], 0., 0., 0., 0., sz[2], 0., o[0], o[1], o[2], 1.];
                owners.push((s.components.len(), b.id, b.category));
                s.components.push(c);
            }
        } else {
            // zones mix the elements of a category name: they follow its first element's category
            let mut zones: std::collections::BTreeMap<[i32; 3], (Vec<[f32; 3]>, Vec<[u32; 3]>, usize)> = Default::default();
            for b in &list {
                let key: [i32; 3] = std::array::from_fn(|a| (((b.min[a] + b.max[a]) * 0.5 - lo[a]) / cell[a]).floor().clamp(0.0, ZONES - 1.0) as i32);
                let z = zones.entry(key).or_default();
                if let Some(m) = shapes.get(&b.id).filter(|m| !m.tri.is_empty()) {
                    let base = z.0.len() as u32;
                    z.0.extend_from_slice(&m.pos);
                    z.1.extend(m.tri.iter().map(|t| [t[0] + base, t[1] + base, t[2] + base]));
                    shaped += 1;
                } else {
                    rvt_model::push_box(b, &mut z.0, &mut z.1);
                }
                z.2 += 1;
            }
            for (k, (_, (pos, tri, count))) in zones.into_iter().enumerate() {
                let mesh = sw_format::mesh::build_from_triangles(&pos, &tri, 30.0, true);
                s.meshes.push(sw_format::SceneMesh { name: name.to_string(), mesh, source: sw_format::MeshSource::Embedded, color: Some(color) });
                owners.push((s.components.len(), 0, list[0].category));
                s.components.push(crate::component(&format!("{name} - zone {} ({count})", k + 1), 2, Some(group), false, Some(s.meshes.len() - 1)));
            }
        }
    }
    s.timings.mesh = t.elapsed();
    s.up_z = true;
    (n, shaped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_file_info_lines() {
        let text = "\u{1}\u{0}xx\u{a4}Worksharing: Central\r\nUsername: \r\nRevit Build: Autodesk Revit 2018 (Build: 20000101_0000(x64))\r\nLocale when saved: FRA\r\n";
        let b: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let kv = basic_file_info(&b);
        assert!(kv.contains(&("Worksharing".into(), "Central".into())));
        assert!(kv.contains(&("Locale when saved".into(), "FRA".into())));
        assert!(kv.iter().any(|(k, v)| k == "Revit Build" && v.starts_with("Autodesk Revit 2018")));
    }

    #[test]
    fn part_atom_params() {
        let xml = r#"<?xml version="1.0"?><entry xmlns="http://www.w3.org/2005/Atom" xmlns:A="urn:schemas-autodesk-com:partatom"><title>Projet</title><updated>2000-01-01T00:00:00Z</updated><link><A:design-file><A:product-version>2018</A:product-version></A:design-file></link><A:features><A:feature><A:group><A:title>Id</A:title><Nom displayName="Nom du bâtiment" type="system">B-42</Nom><Vide/></A:group></A:feature></A:features></entry>"#;
        let kv = part_atom(xml);
        assert!(kv.contains(&("Titre".into(), "Projet".into())));
        assert!(kv.contains(&("Version du produit".into(), "2018".into())));
        assert!(kv.contains(&("Nom du bâtiment".into(), "B-42".into())));
    }

    /// Autodesk's sample files (not in the repository): RVT_SAMPLES=/folder, default
    /// /workspace/rvt-samples; skipped when absent.
    #[test]
    fn sample_boxes() {
        let dir = std::env::var_os("RVT_SAMPLES").map(std::path::PathBuf::from).unwrap_or_else(|| "/workspace/rvt-samples".into());
        let get = |n: &str| {
            let p = dir.join(n);
            p.exists().then(|| load(&p, &crate::Options::default()).expect(n))
        };
        // elements drawn: one component each (its shape or a unit cube)
        let count = |s: &Scene| s.components.iter().filter(|c| c.depth == 2 && c.mesh.is_some()).count();
        // how many with a rebuilt shape (property "N dont M en forme reconstruite…")
        let shaped = |s: &Scene| s.properties.iter().find(|(k, _)| k == "Éléments 3D").and_then(|(_, v)| v.split(" dont ").nth(1)?.split(' ').next()?.parse::<usize>().ok()).unwrap_or(0);
        if let Some(s) = get("DynamoSample_2025.rvt") {
            let n = count(&s);
            eprintln!("DynamoSample_2025: {n} boxes, {:?}", s.components.iter().filter(|c| c.depth < 2).map(|c| c.name.clone()).collect::<Vec<_>>());
            assert!(n > 100, "{n}");
            assert!(s.components.iter().any(|c| c.name.starts_with("Murs")));
            // straight walls and floors rebuilt from their parameters
            assert!(shaped(&s) >= 40, "{}", shaped(&s));
            // a building a few tens of metres wide
            let (lo, hi) = s.components.iter().filter(|c| c.mesh.is_some()).fold(([f32::MAX; 3], [f32::MIN; 3]), |(l, h), c| {
                let w = glam::Mat4::from_cols_array(&c.world);
                let m = &s.meshes[c.mesh.unwrap()].mesh;
                let (a, b) = (w.transform_point3(m.bbox_min.into()), w.transform_point3(m.bbox_max.into()));
                (std::array::from_fn(|i| l[i].min(a[i]).min(b[i])), std::array::from_fn(|i| h[i].max(a[i]).max(b[i])))
            });
            assert!((0..3).all(|i| hi[i] - lo[i] < 200.0), "{lo:?} {hi:?}");
        }
        if let Some(s) = get("M_Chair-Desk.rfa") {
            eprintln!("M_Chair-Desk: {} boxes", count(&s));
            assert!(count(&s) >= 3);
            assert!(s.properties.iter().any(|(k, _)| k == "Revit"));
        }
        // Autodesk's published sample projects (revit.downloads.autodesk.com), 32-bit ids
        for (n, min) in [("ad/rst_2018.rvt", 500), ("ad/rac_2018.rvt", 300), ("ad/rst_2023.rvt", 500), ("ad/rac_2021.rvt", 300), ("ad/rst_2025.rvt", 500)] {
            if let Some(s) = get(n) {
                let k = count(&s);
                eprintln!("{n}: {k} boxes, {:?}", s.components.iter().filter(|c| c.depth < 2).map(|c| c.name.clone()).collect::<Vec<_>>());
                assert!(k >= min, "{n}: {k}");
                assert!(s.properties.iter().any(|(k, _)| k == "Revit"), "{n}");
            }
        }
        if let Some(s) = get("BatchPrintInitial.rvt") {
            eprintln!("BatchPrintInitial: {} boxes", count(&s));
            assert_eq!(count(&s), 0);
            assert!(!s.warnings.is_empty());
        }
    }

    /// Real files: SW_SAMPLES3=/folder with .rvt files (skipped if absent).
    #[test]
    fn real_rvt_files() {
        let Some(dir) = std::env::var_os("SW_SAMPLES3") else { return };
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if crate::ext_of(&p) != "rvt" {
                continue;
            }
            let s = load(&p, &crate::Options::default()).expect("rvt");
            assert!(s.properties.iter().any(|(k, _)| k == "Revit"), "{}", p.display());
            assert!(s.properties.iter().any(|(k, _)| k == "Titre"), "{}", p.display());
            // at most one starting view, always a view or sheet row
            let starts: Vec<_> = s.browser.iter().filter(|r| r.start).collect();
            assert!(starts.len() <= 1, "{}", p.display());
            assert!(starts.iter().all(|r| r.id > 0), "{}", p.display());
        }
    }
}
