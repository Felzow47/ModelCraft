//! What the model's elements are, as Revit's properties palette names them: family, type,
//! level, workset, MEP systems.
use crate::det::HashMap;
use crate::rvt_browser::Schema;
use crate::rvt_geom::{Obj, Tree, G};

/// The fields that hold an element's type, by class (an instance with a type of its own keeps
/// the one of the project as its master).
const TYPE_FIELDS: [&str; 11] = [
    "m_masterSymbolId", "m_idType", "m_WallAttributesId", "m_floorAttributesId", "m_ceilingAttributesId", "m_roofAttributesId", "m_buildingPadTypeId", "m_stairsAttrId", "m_rampAttrId",
    "m_stairsRailingAttrId", "m_typeId",
];
/// The fields that hold its level.
const LEVEL_FIELDS: [&str; 5] = ["m_idLevelStart", "m_baseLevelId", "m_refLevelId", "m_assocLevelId", "m_scheduleOnlyLevelId"];

/// How many elements away a system is looked for (an elbow or a valve whose connectors name
/// none is in that of the pipe it joins).
const NEAR: usize = 6;

/// An element's type and level (-1: none), its systems and what its connectors join.
struct Elem {
    ty: i64,
    level: i64,
    systems: Vec<i64>,
    joined: Vec<i64>,
}

/// The name Revit gives the family of a type that has none of its own (system families), in
/// the language the file was saved in, by the type's class and the class of its profile.
fn system_family(class: &str, profile: &str, fittings: bool, french: bool) -> Option<&'static str> {
    let round = profile.contains("Circ");
    let (fr, en) = match class {
        "AbsDuctType" if profile.contains("Oval") => ("Gaine ovale", "Oval Duct"),
        "AbsDuctType" if round => ("Gaine circulaire", "Round Duct"),
        "AbsDuctType" => ("Gaine rectangulaire", "Rectangular Duct"),
        "AbsFlexDuctType" if round => ("Gaine flexible circulaire", "Flex Duct Round"),
        "AbsFlexDuctType" => ("Gaine flexible rectangulaire", "Flex Duct Rectangular"),
        "RbsPipeType" => ("Canalisation", "Pipe Types"),
        "RbsFlexPipeType" => ("Canalisation souple arrondie", "Flex Pipe Round"),
        "RbsCableTrayType" if fittings => ("Chemin de câbles avec raccords", "Cable Tray with Fittings"),
        "RbsCableTrayType" => ("Chemin de câbles sans raccords", "Cable Tray without Fittings"),
        "RbsPipeInsulationType" => ("Isolation des canalisations", "Pipe Insulation"),
        "RbsDuctInsulationType" => ("Isolation des gaines", "Duct Insulation"),
        "BasicWallType" => ("Mur de base", "Basic Wall"),
        "FloorAttributes" => ("Sol", "Floor"),
        "FilledRegionAttributes" => ("Zone de pochage", "Filled region"),
        "LevelAttributes" => ("Niveau", "Level"),
        // shortcut: the other system families show no name, add them when a file has them
        _ => return None,
    };
    Some(if french { fr } else { en })
}

#[derive(Default)]
pub(crate) struct Idents {
    elems: HashMap<i64, Elem>,
    /// Families, types, levels and MEP systems by name.
    pub names: HashMap<i64, String>,
    /// Family type -> its family; MEP system -> its type.
    parents: HashMap<i64, i64>,
    /// Type of a system family -> that family's name.
    system_families: HashMap<i64, &'static str>,
    /// Type of a wall, floor, roof… -> the materials of its first and last layers (-1: none).
    layers: HashMap<i64, [i64; 2]>,
    pub worksets: HashMap<u32, String>,
    pub french: bool,
}

fn text(o: &Obj, k: &str) -> Option<String> {
    match o.get(k)? {
        G::S(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn id_in(r: &Obj, fields: &[&str]) -> i64 {
    fields.iter().filter_map(|k| r.int(k)).find(|v| *v > 0).unwrap_or(-1)
}

impl Idents {
    pub fn wants(s: &Schema) -> Vec<bool> {
        let mut want = vec![false; 65536];
        for &t in s.classes.keys() {
            want[t as usize] = ["HostObj", "FamilyInstance", "Symbol", "Family", "Level", "RbsSystem"].iter().any(|c| s.isa(t, c));
        }
        want
    }

    /// The materials of a layered element (wall, floor, roof…): the one its first layer gives
    /// its outer or upper faces, the one its last layer gives its lower ones (-1: its category's).
    /// shortcut: a wall's inner side and the ends have the first too, until faces tell their side.
    pub fn layer_materials(&self, elem: i64) -> Option<[i64; 2]> {
        self.layers.get(&self.elems.get(&elem)?.ty).copied()
    }

    /// One decoded element of the project (not of its family documents).
    pub fn take(&mut self, s: &Schema, t: u16, tr: &Tree) {
        let r = &tr.root;
        if r.int("m_famId").unwrap_or(-1) != -1 {
            return;
        }
        let at = |k: &str| r.ptr(k).and_then(|i| tr.objs.get(i));
        let (name, parent) = if s.isa(t, "Symbol") {
            let family = system_family(s.name(t), at("m_Profile").map_or("", |o| s.name(o.tag)), r.int("m_bWithFitting").unwrap_or(0) != 0, self.french);
            self.system_families.extend(family.map(|f| (tr.id, f)));
            self.layers.extend(at("m_pCompoundStructure").map(|c| c.list("m_layers")).and_then(|l| Some((tr.id, [l.first()?, l.last()?].map(|l| l.int("m_materialId").unwrap_or(-1))))));
            (at("m_symbolInfo").and_then(|o| text(o, "m_name")), r.int("m_familyId"))
        } else if s.isa(t, "Family") {
            (text(r, "m_name"), None)
        } else if s.isa(t, "Level") || s.isa(t, "Grid") {
            (text(r, "m_text"), None)
        } else if s.isa(t, "RbsSystem") {
            (text(r, "m_strName"), r.int("m_typeId"))
        } else {
            let mut ty = id_in(r, &TYPE_FIELDS);
            if ty == -1 {
                ty = at("m_pInstanceInfo").map_or(-1, |o| id_in(o, &["m_symbolId"]));
            }
            if ty != -1 {
                let refs = || tr.objs.iter().filter(|o| s.name(o.tag) == "Connector").flat_map(|o| o.list("m_arrRefs"));
                let mut systems: Vec<i64> = Vec::new();
                // (a connector's reference of kind 4: its system)
                let own = tr.objs.iter().filter_map(|o| o.int("m_systemId").or_else(|| o.int("m_idSystem")));
                for i in own.chain(refs().filter(|c| c.int("m_connType") == Some(4)).filter_map(|c| c.int("m_id"))).filter(|v| *v > 0) {
                    if !systems.contains(&i) {
                        systems.push(i);
                    }
                }
                let joined = refs().filter_map(|c| c.int("m_id")).filter(|v| *v > 0 && *v != tr.id).collect();
                self.elems.insert(tr.id, Elem { ty, level: id_in(r, &LEVEL_FIELDS), systems, joined });
            }
            return;
        };
        self.names.extend(name.map(|n| (tr.id, n)));
        self.parents.extend(parent.filter(|p| *p > 0).map(|p| (tr.id, p)));
    }

    /// The type of element `id` (-1: none).
    pub fn type_of(&self, id: i64) -> i64 {
        self.elems.get(&id).map_or(-1, |e| e.ty)
    }

    /// The family of a type, the type of an MEP system (-1: none).
    pub fn parent(&self, id: i64) -> i64 {
        self.parents.get(&id).copied().unwrap_or(-1)
    }

    pub fn name(&self, id: i64) -> Option<&str> {
        self.names.get(&id).map(|n| n.as_str())
    }

    /// The name of the family of type `ty`.
    pub fn family_name(&self, ty: i64) -> Option<&str> {
        self.system_families.get(&ty).copied().or_else(|| self.name(self.parent(ty)))
    }

    /// The systems of element `id`: its own, else the one of the nearest element it is joined to
    /// that is in one.
    pub fn systems(&self, id: i64) -> &[i64] {
        let mut seen = vec![id];
        let mut from = 0;
        for _ in 0..NEAR {
            let ring = from..seen.len();
            from = seen.len();
            for i in ring.clone() {
                if let Some(e) = self.elems.get(&seen[i]).filter(|e| i == 0 && !e.systems.is_empty() || e.systems.len() == 1) {
                    return &e.systems;
                }
            }
            for i in ring {
                for j in self.elems.get(&seen[i]).into_iter().filter(|e| e.systems.is_empty()).flat_map(|e| &e.joined) {
                    if !seen.contains(j) {
                        seen.push(*j);
                    }
                }
            }
        }
        &[]
    }

    /// Element `id` as its label ("family : type [id]") and its properties. `category`: its
    /// name, `workset`: its partition.
    pub fn of(&self, id: i64, category: &str, workset: Option<u32>) -> (String, Vec<(&'static str, String)>) {
        let e = self.elems.get(&id);
        let name = |i: i64| self.names.get(&i).cloned();
        let ty = e.and_then(|e| name(e.ty));
        let family = e.and_then(|e| self.system_families.get(&e.ty).map(|f| f.to_string()).or_else(|| name(*self.parents.get(&e.ty)?)));
        // (several systems: Revit lists them all)
        let list = |f: &dyn Fn(i64) -> Option<String>| {
            let mut v: Vec<String> = Vec::new();
            for n in self.systems(id).iter().filter_map(|s| f(*s)) {
                if !v.contains(&n) {
                    v.push(n);
                }
            }
            (!v.is_empty()).then(|| v.join(", "))
        };
        let one_type = self.systems(id).windows(2).all(|w| self.parents.get(&w[0]) == self.parents.get(&w[1]));
        let label = [family.as_deref(), ty.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" : ");
        let label = if label.is_empty() { format!("{category} [{id}]") } else { format!("{label} [{id}]") };
        let rows = [
            ("Identifiant", Some(id.to_string())),
            ("Catégorie", Some(category.to_string())),
            ("Famille", family),
            ("Type", ty),
            ("Niveau", e.and_then(|e| name(e.level))),
            ("Sous-projet", workset.and_then(|w| self.worksets.get(&w).cloned())),
            ("Système", list(&name)),
            // (of several types: Revit says it is undefined)
            ("Type de système", list(&|s| name(*self.parents.get(&s)?)).filter(|_| one_type)),
        ];
        (label, rows.into_iter().filter_map(|(k, v)| Some((k, v?))).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_named_as_in_revit() {
        let mut m = Idents::default();
        m.names.extend([(1, "Elbow"), (2, "90°"), (3, "Level 1"), (4, "S 1"), (5, "S 2"), (6, "Supply")].map(|(i, n)| (i, n.to_string())));
        m.parents.extend([(2, 1), (4, 6), (5, 6)]);
        m.worksets.insert(7, "HVAC".into());
        m.elems.insert(10, Elem { ty: 2, level: 3, systems: vec![4, 5], joined: vec![] });
        // in no system itself, joined to an element of one through another
        m.elems.insert(12, Elem { ty: 2, level: -1, systems: vec![], joined: vec![13, 10] });
        m.elems.insert(13, Elem { ty: 2, level: -1, systems: vec![], joined: vec![12, 14] });
        m.elems.insert(14, Elem { ty: 2, level: -1, systems: vec![5], joined: vec![13] });
        assert_eq!(m.systems(12), [5]);
        let (label, rows) = m.of(10, "Raccords", Some(7));
        assert_eq!(label, "Elbow : 90° [10]");
        let v: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
        assert_eq!(v, ["10", "Raccords", "Elbow", "90°", "Level 1", "HVAC", "S 1, S 2", "Supply"]);
        // nothing known of it but its category
        assert_eq!(m.of(11, "Murs", None), ("Murs [11]".into(), vec![("Identifiant", "11".into()), ("Catégorie", "Murs".into())]));
    }
}
