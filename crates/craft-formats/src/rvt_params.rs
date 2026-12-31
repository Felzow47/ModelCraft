//! The values of an element's parameters (its own, its type's, those Revit computes), read in
//! one place, as schedules show them.
use crate::det::{HashMap, HashSet};
use crate::rvt_annot::{Annots, Fmt};
use crate::rvt_browser::Schema;
use crate::rvt_geom::{Obj, Tree, G};
use crate::rvt_ident::Idents;

pub(crate) mod id {
    pub const TYPE: i64 = -1002050;
    pub const FAMILY: i64 = -1002051;
    pub const LENGTH: i64 = -1004005;
    pub const AREA: i64 = -1114120;
    pub const WIDTH: i64 = -1114101;
    pub const HEIGHT: i64 = -1114102;
    pub const DIAMETER: i64 = -1114103;
    pub const SIZE: i64 = -1114240;
    pub const AIR_FLOW: i64 = -1013405;
    pub const PIPE_FLOW: i64 = -1140213;
    pub const INNER_DIAMETER: i64 = -1140212;
    pub const OUTER_DIAMETER: i64 = -1140238;
    pub const PIPE_SCHEDULE: i64 = -1140200;
    pub const PIPE_MATERIAL: i64 = -1140202;
    pub const SYSTEM_NAME: i64 = -1140324;
    pub const SYSTEM_CLASS: i64 = -1140325;
    pub const DUCT_SYSTEM_TYPE: i64 = -1140333;
    pub const PIPE_SYSTEM_TYPE: i64 = -1140334;
    pub const DUCT_INSULATION: i64 = -1114358;
    pub const PIPE_INSULATION: i64 = -1114359;
    pub const INSULATION_VOLUME: i64 = -1150425;
    pub const INSULATED_DUCT_SIZE: i64 = -1150426;
    pub const INSULATED_PIPE_SIZE: i64 = -1150427;
    pub const OMNICLASS: i64 = -1002502;
    pub const KEY_NAME: i64 = -1007850;
    pub const MATERIAL: i64 = -1002107;
    pub const COST: i64 = -1001205;
    // systems
    pub const ABBREVIATION: i64 = -1140332;
    pub const FLUID: i64 = -1140218;
    pub const FLUID_TEMPERATURE: i64 = -1140217;
    pub const FLUID_DENSITY: i64 = -1140214;
    pub const FIXTURE_UNITS: i64 = -1140257;
    pub const PIPE_PRESSURE: i64 = -1140242;
    pub const DUCT_PRESSURE: i64 = -1114142;
    pub const PRESSURE_CLASS: i64 = -1140263;
    pub const K_FACTOR: i64 = -1140264;
    // views and sheets
    pub const VIEW_SCALE: i64 = -1005150;
    pub const VIEW_DISCIPLINE: i64 = -1005163;
    pub const VIEW_DETAIL: i64 = -1011002;
    pub const VIEW_SHEET_NUMBER: i64 = -1005206;
    pub const VIEW_SHEET_NAME: i64 = -1005207;
    pub const VIEW_TEMPLATE: i64 = -1005199;
    pub const VIEW_LEVEL: i64 = -1005166;
    pub const VIEW_FAMILY: i64 = -1139999;
    pub const VIEW_TYPE: i64 = -1139997;
    pub const SHEET_NAME: i64 = -1007400;
    pub const SHEET_NUMBER: i64 = -1007401;
    pub const REVISION_ISSUED: i64 = -1007418;
    // levels, grids, links
    pub const DATUM_NAME: i64 = -1008000;
    pub const SCOPE_BOX: i64 = -1012201;
    pub const ELEVATION: i64 = -1007102;
    pub const STORY: i64 = -1007111;
    pub const LINK_NAME: i64 = -1007721;
    pub const LEVEL_BASE: i64 = -1007109;
    // rooms and spaces
    pub const SPACE_LEVEL: i64 = -1006916;
    pub const SPACE_OFFSET: i64 = -1006924;
    pub const SPACE_AREA: i64 = -1006902;
    pub const SPACE_PERIMETER: i64 = -1006917;
    pub const SPACE_VOLUME: i64 = -1006921;
    pub const SPACE_ZONE: i64 = -1114384;
    pub const OCCUPIABLE: i64 = -1114329;
    pub const PLENUM: i64 = -1114330;
}
use id::*;

/// Text parameters any element may have: stored once filled in, empty otherwise.
const PLAIN: [i64; 5] = [-1010106, -1001203, -1010103, -1010108, -1010109];

/// How far a type of system has its flows and pressures computed (`m_calculationLevel`), kept
/// as if it were a parameter: 1 flows, 3 all.
const CALCULATED: i64 = 0;
/// The classification a pipe's connectors keep, in the same way.
const CONNECTED: i64 = 1;

/// The unit kinds (`m_unitType`) of Revit's own parameters.
fn own_kind(p: i64) -> Option<Kind> {
    Some(match p {
        LENGTH | DUCT_INSULATION | PIPE_INSULATION | ELEVATION | SPACE_OFFSET | SPACE_PERIMETER => Kind::Number(0),
        AREA | SPACE_AREA => Kind::Number(1),
        INSULATION_VOLUME | SPACE_VOLUME => Kind::Number(2),
        FIXTURE_UNITS | K_FACTOR => Kind::Number(4),
        DUCT_PRESSURE => Kind::Number(12),
        FLUID_DENSITY => Kind::Number(36),
        PIPE_PRESSURE => Kind::Number(39),
        FLUID_TEMPERATURE => Kind::Number(40),
        COST => Kind::Number(66),
        VIEW_SCALE => Kind::Int,
        STORY | OCCUPIABLE | PLENUM | REVISION_ISSUED => Kind::YesNo,
        p if PLAIN.contains(&p) => Kind::Text,
        AIR_FLOW => Kind::Number(15),
        WIDTH | HEIGHT | DIAMETER => Kind::Number(16),
        PIPE_FLOW => Kind::Number(37),
        INNER_DIAMETER | OUTER_DIAMETER => Kind::Number(43),
        _ => return None,
    })
}

/// A parameter's value, in Revit's internal units.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Val {
    Text(Box<str>),
    Num(f64),
    Int(i64),
    Elem(i64),
    /// There, with the default value of its kind (0, no, an empty text).
    Zero,
    /// What Revit says it does not compute (the length of a fitting's insulation).
    NotComputed,
    /// "Undefined": the type of an element's systems when it has none, or several.
    Undefined,
    /// The area of a space not enclosed, or in the same enclosure as another.
    Open,
    Redundant,
    /// Something this does not read.
    Unread,
}

/// What a parameter holds.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Text,
    /// A number of this unit kind (`m_unitType`).
    Number(i64),
    YesNo,
    Int,
    Elem,
}

/// What this can say of an element's parameter.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Known {
    Is(Val),
    /// The element has no value for it.
    Empty,
    /// It may have one, not read.
    Unknown,
}

#[derive(Default)]
struct Elem {
    /// Its category (0: its family's), its type (-1: none).
    cat: i64,
    ty: i64,
    /// By parameter.
    vals: Box<[(i64, Val)]>,
    /// What it goes with: the element an insulation covers, a pipe's segment.
    of: i64,
    /// The view it is drawn in (-1: the model's).
    owner: i64,
    /// Whether it has connectors.
    connects: bool,
    /// The space and the room it is in.
    space: i64,
    room: i64,
}

#[derive(Default)]
pub(crate) struct Params {
    pub ids: Idents,
    elems: HashMap<i64, Elem>,
    kinds: HashMap<i64, Kind>,
    /// The category of each family.
    families: HashMap<i64, i64>,
    /// The sheet each view is on.
    sheets: HashMap<i64, i64>,
    /// The project's own information (an element).
    pub project: i64,
    /// Whether the volumes of rooms and spaces are computed.
    volumes: bool,
    /// Fluids: their density by temperature.
    fluids: HashMap<i64, Vec<(f64, f64)>>,
    /// Types of round ducts.
    round: HashSet<i64>,
    /// The rows of the key schedules: the schedule of each.
    keys: Vec<(i64, i64)>,
}

fn str_of<'a>(o: &'a Obj, k: &str) -> Option<&'a str> {
    match o.get(k)? {
        G::S(s) => Some(s),
        _ => None,
    }
}

fn text(o: &Obj, k: &str) -> Option<Val> {
    str_of(o, k).map(|s| Val::Text(s.into()))
}

/// The category of the elements of a class that have one of their own.
fn class_category(class: &str) -> i64 {
    match class {
        "RbsDuctCurve" => -2008000,
        "RbsFlexDuctCurve" => -2008020,
        "RbsPipeCurve" => -2008044,
        "RbsFlexPipeCurve" => -2008050,
        "RbsDuctInsulation" => -2008123,
        "RbsPipeInsulation" => -2008122,
        "RbsDuctLining" => -2008124,
        "CableTray" => -2008130,
        "Conduit" => -2008132,
        "RbsPipingSystem" => -2008043,
        "RbsHvacSystem" => -2008015,
        "DBViewPlan" | "DBViewSection" | "DBView3d" | "DBViewDrafting" | "DBViewAnonDrafting" => -2000279,
        "Level" => -2000240,
        "Grid" => -2000220,
        "RvtLinkInstance" => -2001352,
        "FilledRegion" => -2002000,
        "ZoneElement" => -2008107,
        _ => 0,
    }
}
/// The view family of legends.
const LEGEND: i64 = 0x75;
const SHEETS: i64 = -2003100;
const PIPES: i64 = -2008044;
const SYSTEM_OF_PIPES: i64 = -2008043;
const SYSTEM_OF_DUCTS: i64 = -2008015;
/// The categories whose elements tell the type of their pipe system, of their duct system.
const PIPED: [i64; 7] = [PIPES, -2008050, -2008049, -2008055, -2008099, -2001160, -2008122];
const DUCTED: [i64; 7] = [-2008000, -2008020, -2008010, -2008016, -2008013, -2008123, -2008124];
/// Those of ducts and pipes, which keep theirs.
const CURVES: [i64; 4] = [-2008000, -2008020, PIPES, -2008050];
const FITTINGS: [i64; 2] = [-2008010, -2008049];
/// Pipes drawn as placeholders.
const PLACEHOLDER_PIPES: i64 = -2008161;

impl Params {
    pub fn wants(s: &Schema) -> Vec<bool> {
        let mut want = Idents::wants(s);
        for &t in s.classes.keys() {
            want[t as usize] |= ["ParamElem", "RefTableElem", "PipeSegment", "MaterialElem", "DBView", "Viewport", "ProjectInfo", "RoomElem", "AreaSettingsElem", "RvtLinkInstance", "FilledRegion", "ZoneElement", "ProjectPhase", "PhaseFilterElem", "Grid"].iter().any(|c| s.isa(t, c));
        }
        want
    }

    /// One decoded element.
    pub fn take(&mut self, s: &Schema, t: u16, tr: &Tree) {
        let r = &tr.root;
        if r.int("m_famId").unwrap_or(-1) != -1 {
            return;
        }
        self.ids.take(s, t, tr);
        // (a member of a group type not placed)
        if r.int("m_unplacedOwnerId").unwrap_or(-1) != -1 {
            return;
        }
        let class = s.name(t);
        let name = match class {
            "MaterialElem" => tr.objs.iter().filter(|o| s.name(o.tag) == "Material").find_map(|o| str_of(o, "m_name")),
            "ProjectPhase" | "PhaseFilterElem" => str_of(r, "m_name"),
            _ if s.isa(t, "DBView") => str_of(r, "m_viewName"),
            _ => None,
        };
        self.ids.names.extend(name.map(|n| (tr.id, n.to_string())));
        let at = |k: &str| r.ptr(k).and_then(|i| tr.objs.get(i));
        if s.isa(t, "ParamElem") {
            let kind = tr.objs.iter().find_map(|o| {
                Some(match s.name(o.tag) {
                    "ParamDefValue" => Kind::Number(o.int("m_unitType")?),
                    "ParamDefString" | "ParamDefTextBrowseEdit" | "ParamDefURL" => Kind::Text,
                    "ParamDefYesNo" => Kind::YesNo,
                    "ParamDefInt" | "ParamDefNoOfPoles" => Kind::Int,
                    "ParamDefMaterialBrowse" | "ParamDefFamType" => Kind::Elem,
                    _ => return None,
                })
            });
            self.kinds.extend(kind.map(|k| (tr.id, k)));
            return;
        }
        match class {
            "Viewport" => self.sheets.extend(r.int("m_dbViewId").map(|v| (v, r.int("m_ownerDBViewId").unwrap_or(-1)))),
            "ProjectInfo" => self.project = tr.id,
            "AreaSettingsElem" => self.volumes = r.int("m_computeRoomVolumes") == Some(1),
            "RbsFluidType" => {
                let t = r.list("m_setTemperatures").iter().filter_map(|x| Some((x.float("m_dTemperature")?, x.float("m_dDensity")?)));
                self.fluids.insert(tr.id, t.collect());
            }
            "Family" => self.families.extend(r.int("m_categoryId").map(|c| (tr.id, c))),
            _ => {}
        }
        let mut e = Elem { cat: class_category(class), ty: self.ids.type_of(tr.id), ..Default::default() };
        e.owner = r.int("m_ownerDBViewId").unwrap_or(-1);
        e.connects = tr.objs.iter().any(|o| s.name(o.tag) == "Connector");
        let mut v: Vec<(i64, Val)> = Vec::new();
        // (a key schedule's row keeps its own apart)
        let sets = ["AString", "Double", "Int", "ElementId"].map(|k| (k, [format!("m_pParamValueSet{k}"), format!("m_p{k}RefTableParams")]));
        for (set, names) in &sets {
            for p in names.iter().filter_map(|n| at(n)).flat_map(|o| o.list("m_paramSet")) {
                let x = match p.get("m_value") {
                    Some(G::S(x)) => Val::Text(x.as_str().into()),
                    Some(G::O(o)) => match o.fields.iter().find_map(|(_, g)| if let G::S(x) = g { Some(x) } else { None }) {
                        Some(x) => Val::Text(x.as_str().into()),
                        None => continue,
                    },
                    Some(G::F(x)) => Val::Num(*x),
                    Some(G::I(x)) if *set == "ElementId" => Val::Elem(*x),
                    Some(G::I(x)) => Val::Int(*x),
                    _ => continue,
                };
                v.extend(p.int("m_paramId").map(|p| (p, x)));
            }
        }
        // (a family's parameters: all the kinds of value in each, the one that is set)
        for p in tr.objs.iter().filter(|o| s.name(o.tag) == "FamilyParams").flat_map(|o| o.list("m_params")) {
            let x = match (p.get("m_str"), p.float("m_value"), p.int("m_elemId"), p.int("m_int")) {
                (Some(G::S(x)), ..) if !x.is_empty() => Val::Text(x.as_str().into()),
                (_, Some(x), ..) if x != 0.0 => Val::Num(x),
                (_, _, Some(x), _) if x > 0 => Val::Elem(x),
                (_, _, _, Some(x)) if x != 0 => Val::Int(x),
                _ => Val::Zero,
            };
            v.extend(p.int("m_paramId").map(|p| (p, x)));
        }
        let design = || tr.objs.iter().find(|o| s.name(o.tag).ends_with("DesignPropertyManager"));
        if s.isa(t, "RbsCurve") {
            let length = at("m_pCurveDriver").and_then(|d| tr.objs.get(d.ptr("m_pCrv")?)).and_then(|c| match s.name(c.tag) {
                "GLine" => c.fs("m_endParams").filter(|p| p.len() > 1).map(|p| p[1] - p[0]),
                "GHermiteSpline" => {
                    // (its chords one by one and two by two: their lengths, extrapolated to the curve's)
                    let q = crate::rvt_shape::hermite_points(c);
                    let chords = |n: usize| q.iter().step_by(n).zip(q.iter().skip(n).step_by(n)).map(|(a, b)| (0..3).map(|k| (b[k] - a[k]).powi(2)).sum::<f64>().sqrt()).sum::<f64>();
                    Some((4.0 * chords(1) - chords(2)) / 3.0)
                }
                _ => None,
            });
            v.extend(length.map(|l| (LENGTH, Val::Num(l))));
            let num = |o: &Obj, k: &str| o.float(k).map(Val::Num);
            if s.isa(t, "RbsInsulation") {
                let pipe = class == "RbsPipeInsulation";
                v.extend(num(r, "m_thickness").map(|x| (if pipe { PIPE_INSULATION } else { DUCT_INSULATION }, x)));
                e.of = tr.objs.iter().filter(|o| s.name(o.tag) == "Connector").flat_map(|o| o.list("m_arrRefs")).filter_map(|c| c.int("m_id")).find(|i| *i > 0 && *i != tr.id).unwrap_or(-1);
            } else {
                let sized = [(WIDTH, "m_dWidthOrDiameter"), (HEIGHT, "m_dHeight")];
                v.extend(sized.iter().filter_map(|(p, k)| Some((*p, num(r, k)?))));
                e.of = r.int("m_idSegment").unwrap_or(-1);
            }
            v.extend(tr.objs.iter().find_map(|o| o.int("m_eSystemType")).map(|x| (CONNECTED, Val::Int(x))));
            if let Some(o) = design() {
                let pipe = class.contains("Pipe");
                v.extend(text(o, "m_sCalculatedSize").map(|x| (SIZE, x)));
                v.extend(num(o, "m_dInnerDiameter").map(|x| (INNER_DIAMETER, x)));
                v.extend(num(o, "m_dOuterDiameter").map(|x| (OUTER_DIAMETER, x)));
                v.extend(num(o, "m_dFlow").map(|x| (if pipe { PIPE_FLOW } else { AIR_FLOW }, x)));
                v.extend(o.int("m_idSystemType").map(|x| (if pipe { PIPE_SYSTEM_TYPE } else { DUCT_SYSTEM_TYPE }, Val::Elem(x))));
            }
            if class == "RbsPipeCurve" && r.int("m_bFittingLessPathState") == Some(1) {
                e.cat = PLACEHOLDER_PIPES;
            }
        } else if s.isa(t, "FamilyInstance") {
            if let Some(o) = design() {
                v.extend(text(o, "m_sCalculatedSize").map(|x| (SIZE, x)));
                (e.space, e.room) = (o.int("m_idSpace").unwrap_or(-1), o.int("m_idRoom").unwrap_or(-1));
            }
            // the classification of each of its connectors, in their order (one for those alike
            // that follow each other)
            let mut classes: Vec<Option<&str>> = tr
                .objs
                .iter()
                .filter(|o| s.name(o.tag).starts_with("MEPFamilyConnectorCalculation"))
                .map(|o| o.int("m_eSystemType").and_then(|c| system_class(c, self.ids.french)))
                .collect();
            classes.dedup();
            if e.connects {
                // shortcut: an electrical connector's is not read, nor one its family leaves open
                let all: Option<Vec<&str>> = classes.into_iter().collect::<Option<Vec<_>>>().filter(|l| !l.is_empty());
                v.push((SYSTEM_CLASS, all.map_or(Val::Unread, |l| Val::Text(l.join(",").into()))));
            }
        } else if s.isa(t, "RbsSystemType") {
            v.extend(r.int("m_basicSystemType").map(|x| (SYSTEM_CLASS, Val::Int(x))));
            v.extend(r.int("m_calculationLevel").map(|x| (CALCULATED, Val::Int(x))));
            v.extend(text(r, "m_abbreviation").map(|x| (ABBREVIATION, x)));
            v.extend(r.int("m_fluidType").map(|x| (FLUID, Val::Elem(x))));
            v.extend(r.float("m_fluidTemperature").map(|x| (FLUID_TEMPERATURE, Val::Num(x))));
        } else if s.isa(t, "RbsSystem") {
            e.ty = r.int("m_typeId").unwrap_or(-1);
            v.extend(text(r, "m_strName").map(|x| (SYSTEM_NAME, x)));
        } else if s.isa(t, "DBView") {
            // (a sheet kept out of the sheet lists)
            if r.int("m_isTemplate") == Some(1) || r.int("m_bScheduled") == Some(0) {
                return;
            }
            e.ty = r.int("m_dbViewTypeId").unwrap_or(-1);
            let sheet = str_of(r, "m_sheetNumber").is_some_and(|n| !n.is_empty());
            if sheet {
                e.cat = SHEETS;
            }
            let texts = [(-1005112, "m_viewName"), (-1005114, "m_viewDescription"), (SHEET_NAME, "m_viewName"), (SHEET_NUMBER, "m_sheetNumber"), (-1007404, "m_drawnBy"), (-1007405, "m_checkedBy"), (-1007408, "m_approvedBy"), (-1006322, "m_issueDate")];
            v.extend(texts.iter().filter_map(|(p, k)| Some((*p, text(r, k)?))));
            v.extend(r.float("m_scale").filter(|x| *x > 0.0).map(|x| (VIEW_SCALE, Val::Int((1.0 / x).round() as i64))));
            v.extend(r.int("m_viewTemplateId").map(|x| (VIEW_TEMPLATE, Val::Elem(x))));
            if class == "DBViewPlan" {
                v.extend(r.int("m_genElemId").map(|x| (VIEW_LEVEL, Val::Elem(x))));
            }
            // (drafting views keep none: architecture)
            if !v.iter().any(|x| x.0 == VIEW_DISCIPLINE) {
                v.push((VIEW_DISCIPLINE, Val::Int(1)));
            }
            if sheet && r.list("m_revNumMap").is_empty() {
                v.extend([-1007412, -1007414, -1007415, -1007416, -1007417].map(|p| (p, Val::Text("".into()))));
                v.push((REVISION_ISSUED, Val::Int(0)));
            }
        } else if class == "RoomElem" {
            // a room, a space (in a zone) or an area (of a scheme)
            e.cat = if r.int("m_areaSchemeId").unwrap_or(-1) > 0 { -2003200 } else if r.int("m_zoneSchemeId").unwrap_or(-1) > 0 { -2003600 } else { -2000160 };
            v.extend(r.int("m_levelId").map(|x| (SPACE_LEVEL, Val::Elem(x))));
            v.extend(r.float("m_upperOffset").map(|x| (SPACE_OFFSET, Val::Num(x))));
            v.extend(r.int("m_zoneElementId").map(|x| (SPACE_ZONE, Val::Elem(x))));
            v.extend(r.int("m_bOccupiable").map(|x| (OCCUPIABLE, Val::Int(x))));
            v.extend(r.int("m_bPlenum").map(|x| (PLENUM, Val::Int(x))));
        } else if class == "Level" || class == "Grid" {
            e.ty = r.int("m_attrId").unwrap_or(-1);
            v.extend(text(r, "m_text").map(|x| (DATUM_NAME, x)));
            v.extend(r.int("m_isBuildingStory").map(|x| (STORY, Val::Int(x))));
            let plane = tr.objs.iter().filter(|o| class == "Level" && s.name(o.tag) == "Plane").find_map(|o| o.fs("m_origin")?.get(2).copied());
            v.extend(plane.map(|z| (ELEVATION, Val::Num(z))));
        } else if class == "RvtLinkInstance" {
            if r.int("m_parentInstanceId").unwrap_or(-1) != -1 {
                return;
            }
            e.ty = tr.objs.iter().find_map(|o| o.int("m_symbolId")).unwrap_or(-1);
            v.extend(text(r, "m_name").map(|x| (LINK_NAME, x)));
        } else if class == "LevelAttributes" {
            v.extend(r.int("m_baseElevation").map(|x| (LEVEL_BASE, Val::Int(x))));
        } else if class == "FilledRegion" {
            e.ty = r.int("m_attrId").unwrap_or(-1);
        } else if class == "ZoneElement" {
            v.push((SPACE_ZONE, if r.int("m_bDefault") == Some(1) { Val::Text(if self.ids.french { "Par défaut" } else { "Default" }.into()) } else { Val::Unread }));
        } else if class == "DBViewType" {
            v.extend(r.int("m_systemFamilyIdx").map(|x| (VIEW_FAMILY, Val::Int(x))));
        } else if s.isa(t, "Family") {
            v.extend(text(r, "m_omniClassCode").map(|x| (OMNICLASS, x)));
        } else if class == "PipeSegment" {
            v.extend(r.int("m_scheduleTypeId").map(|x| (PIPE_SCHEDULE, Val::Elem(x))));
            v.extend(r.int("m_materialId").map(|x| (PIPE_MATERIAL, Val::Elem(x))));
        } else if class == "RefTableElem" {
            v.extend(text(r, "m_name").map(|x| (KEY_NAME, x)));
            self.keys.extend(r.int("m_scheduleId").map(|k| (k, tr.id)));
        }
        if s.isa(t, "Symbol") && at("m_Profile").is_some_and(|o| s.name(o.tag).contains("Circ")) {
            self.round.insert(tr.id);
        }
        // (stored first, computed after: the first of a parameter is its value)
        v.sort_by_key(|x| x.0);
        v.dedup_by_key(|x| x.0);
        e.vals = v.into();
        self.elems.insert(tr.id, e);
    }

    /// The elements of a category (their types left out), by identifier.
    pub fn of_category(&self, cat: i64) -> Vec<i64> {
let mut l: Vec<i64> = self
            .elems
            .iter()
            .filter(|(_, e)| self.category(e) == cat)
            // (Revit counts nothing of a legend)
            .filter(|(_, e)| self.stored(self.type_of(e.owner), VIEW_FAMILY) != Some(&Val::Int(LEGEND)))
            .map(|x| *x.0).collect();
        l.sort_unstable();
        l
    }

    fn category(&self, e: &Elem) -> i64 {
        match e.cat {
            0 if e.ty > 0 => self.families.get(&self.ids.parent(e.ty)).copied().unwrap_or(0),
            c => c,
        }
    }

    /// The rows of key schedule `id`.
    pub fn keys_of(&self, id: i64) -> Vec<i64> {
        let mut l: Vec<i64> = self.keys.iter().filter(|k| k.0 == id).map(|k| k.1).collect();
        l.sort_unstable();
        l
    }

    /// The type of element `id` (-1: none).
    fn type_of(&self, id: i64) -> i64 {
        self.elems.get(&id).map_or(-1, |e| e.ty)
    }

    pub fn space(&self, id: i64) -> i64 {
        self.elems.get(&id).map_or(-1, |e| e.space)
    }

    pub fn room(&self, id: i64) -> i64 {
        self.elems.get(&id).map_or(-1, |e| e.room)
    }

    fn stored(&self, id: i64, p: i64) -> Option<&Val> {
        let v = &self.elems.get(&id)?.vals;
        v.binary_search_by_key(&p, |x| x.0).ok().map(|i| &v[i].1)
    }

    fn num(&self, id: i64, p: i64) -> Option<f64> {
        match self.stored(id, p)? {
            Val::Num(x) => Some(*x),
            _ => None,
        }
    }

    /// Whether element `id` or its type has parameter `p`.
    pub fn has(&self, id: i64, p: i64) -> bool {
        self.stored(id, p).is_some() || self.stored(self.type_of(id), p).is_some()
    }

    /// The value of parameter `p` of element `id`: what it holds, else its type, else what
    /// Revit computes.
    pub fn value(&self, ann: &Annots, id: i64, p: i64) -> Known {
        use Known::*;
        let Some(e) = self.elems.get(&id) else { return Empty };
        let ty = e.ty;
        let insulation = matches!(e.cat, -2008122 | -2008123);
        // (a fitting's connectors have the class of its system, others may have one of their family's)
        let own = self.stored(id, p).filter(|v| **v != Val::Unread || !FITTINGS.contains(&self.category(e)));
        let some = |v: Option<Val>| v.map_or(Empty, Is);
        match p {
            TYPE | VIEW_TYPE => return some((ty > 0).then_some(Val::Elem(ty))),
            FAMILY => return some(self.ids.family_name(ty).map(|n| Val::Text(n.into()))),
            // (what an insulation says of its element)
            INSULATED_PIPE_SIZE | INSULATED_DUCT_SIZE if insulation => return some(self.stored(e.of, SIZE).cloned()),
            LENGTH if insulation => return Is(self.num(e.of, LENGTH).map_or(Val::NotComputed, Val::Num)),
            SYSTEM_CLASS if insulation => return self.value(ann, e.of, p),
            SYSTEM_NAME if own.is_none() => return some(self.system_names(id)),
            // (a curve's: its system's)
            SYSTEM_CLASS if own.is_none() => {
                let types = if matches!(e.cat, SYSTEM_OF_PIPES | SYSTEM_OF_DUCTS) { vec![ty] } else { self.system_types(id) };
                let class = types.first().and_then(|t| self.stored(*t, p)).cloned();
                let cat = self.category(e);
                return some(class.or_else(|| (e.connects && (PIPED.contains(&cat) || DUCTED.contains(&cat))).then_some(Val::Undefined)));
            }
            DUCT_SYSTEM_TYPE | PIPE_SYSTEM_TYPE if own.is_none_or(|v| *v == Val::Elem(-1)) || self.system_types(id).is_empty() => {
                let cats: &[i64] = if p == PIPE_SYSTEM_TYPE { &PIPED } else { &DUCTED };
                return match self.system_types(id)[..] {
                    _ if own.is_some() && CURVES.contains(&e.cat) => Is(Val::Undefined),
                    _ if !cats.contains(&self.category(e)) || !e.connects && !insulation => Empty,
                    [t] => Is(Val::Elem(t)),
                    [] if insulation => Empty,
                    _ => Is(Val::Undefined),
                };
            }
            PIPE_FLOW | FIXTURE_UNITS | PIPE_PRESSURE | FLUID | FLUID_TEMPERATURE | FLUID_DENSITY => return self.fluid(id, e, p),
            AIR_FLOW if e.cat == SYSTEM_OF_DUCTS => return Unknown,
            DUCT_PRESSURE if e.cat == SYSTEM_OF_DUCTS => return if self.calculated(ty) < 3 { Is(Val::NotComputed) } else { Unknown },
            // a round duct has a diameter, the others a width and a height
            WIDTH | HEIGHT if self.round.contains(&ty) => return Empty,
            DIAMETER if e.cat == -2008000 => return some(self.stored(id, WIDTH).filter(|_| self.round.contains(&ty)).cloned()),
            // (Revit computes none of a fitting's insulation)
            AREA | INSULATION_VOLUME if insulation && self.num(e.of, LENGTH).is_none() => return Is(Val::NotComputed),
            AREA => {
                if let Some(a) = self.area(id, e, ty) {
                    return Is(Val::Num(a));
                }
            }
            INSULATION_VOLUME => {
                let thick = self.num(id, PIPE_INSULATION).or_else(|| self.num(id, DUCT_INSULATION));
                return self.area(id, e, ty).zip(thick).map_or(Unknown, |(a, t)| Is(Val::Num(a * t)));
            }
            PIPE_SCHEDULE | PIPE_MATERIAL if e.cat == PIPES || e.cat == PLACEHOLDER_PIPES => return Is(self.stored(e.of, p).cloned().unwrap_or(Val::Elem(-1))),
            OMNICLASS => return some(self.stored(self.ids.parent(ty), p).cloned()),
            VIEW_FAMILY => return some(self.stored(ty, p).cloned()),
            VIEW_SHEET_NUMBER | VIEW_SHEET_NAME => {
                let of = if p == VIEW_SHEET_NUMBER { SHEET_NUMBER } else { SHEET_NAME };
                return some(self.sheets.get(&id).and_then(|s| self.stored(*s, of)).cloned());
            }
            SPACE_AREA | SPACE_PERIMETER => {
                use crate::rvt_annot::Enclosure::*;
                return match ann.enclosure(id) {
                    Some(Open) => Is(Val::Open),
                    Some(Redundant) => Is(Val::Redundant),
                    Some(Area(a)) if p == SPACE_AREA => Is(Val::Num(a)),
                    _ => Unknown,
                };
            }
            SPACE_VOLUME => return if self.volumes { Unknown } else { Is(Val::NotComputed) },
            _ => {}
        }
        match own.or_else(|| self.stored(ty, p)) {
            Some(Val::Unread) => Unknown,
            Some(v) => Is(v.clone()),
            None if p > 0 || own_kind(p).is_some() => Empty,
            None => Unknown,
        }
    }

    /// How far Revit computes the flows and pressures of a type of system: [`CALCULATED`].
    fn calculated(&self, ty: i64) -> i64 {
        match self.stored(ty, CALCULATED) {
            Some(Val::Int(x)) => *x,
            _ => 3,
        }
    }

    /// The fluid of pipe system or pipe `id`, its flow, its pressure: only a pressurised one has
    /// them, one whose type has its calculations off has none computed.
    fn fluid(&self, id: i64, e: &Elem, p: i64) -> Known {
        let system = e.cat == SYSTEM_OF_PIPES;
        let types = self.system_types(id);
        let Some(&ty) = (if system { Some(&e.ty) } else { types.first() }) else { return Known::Unknown };
        let Some(Val::Int(class)) = self.stored(id, CONNECTED).or_else(|| self.stored(ty, SYSTEM_CLASS)) else { return Known::Unknown };
        let (sanitary, hot_or_cold) = (*class == 16, matches!(class, 19 | 20));
        let pressurised = matches!(class, 7 | 8) || hot_or_cold;
        let has = match p {
            PIPE_FLOW => pressurised || sanitary && system,
            FIXTURE_UNITS => sanitary || hot_or_cold,
            _ => pressurised,
        };
        if !has {
            return Known::Empty;
        }
        let known = |v: Option<Val>| v.map_or(Known::Unknown, Known::Is);
        match p {
            FLUID | FLUID_TEMPERATURE => known(self.stored(ty, p).cloned()),
            FLUID_DENSITY => {
                let (Some(Val::Elem(f)), Some(t)) = (self.stored(ty, FLUID), self.num(ty, FLUID_TEMPERATURE)) else { return Known::Unknown };
                known(self.fluids.get(f).and_then(|l| l.iter().find(|x| (x.0 - t).abs() < 0.01)).map(|x| Val::Num(x.1)))
            }
            _ if self.calculated(ty) == 0 => Known::Is(Val::NotComputed),
            _ => known(self.stored(id, p).cloned()),
        }
    }

    /// The surface of a duct or a pipe, of its insulation: round it at its outside, over its length.
    fn area(&self, id: i64, e: &Elem, ty: i64) -> Option<f64> {
        let round = |id: i64, ty: i64| self.elems.get(&id).is_some_and(|x| x.cat == PIPES || x.cat == PLACEHOLDER_PIPES) || self.round.contains(&ty);
        let around = |w: f64, h: f64, round: bool| if round { std::f64::consts::PI * w } else { 2.0 * (w + h) };
        let thick = self.num(id, PIPE_INSULATION).or_else(|| self.num(id, DUCT_INSULATION));
        if let Some(t) = thick {
            let w = self.num(e.of, OUTER_DIAMETER).or_else(|| self.num(e.of, WIDTH))?;
            let length = self.num(e.of, LENGTH)?;
            return Some(around(w + 2.0 * t, self.num(e.of, HEIGHT)? + 2.0 * t, round(e.of, self.type_of(e.of))) * length);
        }
        let length = self.num(id, LENGTH)?;
        Some(around(self.num(id, WIDTH)?, self.num(id, HEIGHT)?, round(id, ty)) * length)
    }

    fn system_names(&self, id: i64) -> Option<Val> {
        let mut n: Vec<&str> = self.ids.systems(id).iter().filter_map(|s| self.ids.name(*s)).collect();
        n.dedup();
        (!n.is_empty()).then(|| Val::Text(n.join(",").into()))
    }

    /// The types of the systems element `id` is in (a system's own).
    fn system_types(&self, id: i64) -> Vec<i64> {
        let mut l: Vec<i64> = self.ids.systems(id).iter().map(|s| self.ids.parent(*s)).filter(|t| *t > 0).collect();
        l.sort_unstable();
        l.dedup();
        l
    }

    /// Value `v` of parameter `p` as Revit writes it, in number format `fmt` (a schedule
    /// field's) or the project's; none for a value this cannot write.
    pub fn text(&self, ann: &Annots, p: i64, v: &Val, fmt: Option<(Fmt, bool)>) -> Option<String> {
        let (fr, kind) = (self.ids.french, self.kinds.get(&p).copied().or_else(|| own_kind(p)));
        let say = |french: &str, english: &str| if fr { french } else { english }.to_string();
        Some(match (v, kind) {
            (Val::Text(s), _) => s.to_string(),
            (Val::NotComputed, _) => say("Non calculée", "Not Computed"),
            (Val::Undefined, _) => say("Non défini", "Undefined"),
            (Val::Open, _) => say("Non fermée", "Not Enclosed"),
            (Val::Redundant, _) => say("Espace superflu", "Redundant Space"),
            (Val::Int(c), _) if p == SYSTEM_CLASS => system_class(*c, fr)?.into(),
            (Val::Int(c), _) if p == VIEW_FAMILY => {
                // (as schedules name it, not as the project browser)
                let (_, _, fr, en) = crate::rvt_browser::family(*c)?;
                say(if *c == 0x6f { "Plan du plafond" } else { fr }, en)
            }
            (Val::Int(c), _) if p == VIEW_DISCIPLINE => match c {
                1 => say("Architecture", "Architectural"),
                2 => say("Structure", "Structural"),
                4 => say("Génie climatique", "Mechanical"),
                8 => say("Electricité", "Electrical"),
                16 => say("Plomberie", "Plumbing"),
                4095 => say("Coordination", "Coordination"),
                _ => return None,
            },
            (Val::Int(0), _) if p == LEVEL_BASE => say("Point de base du projet", "Project Base Point"),
            (Val::Int(1), _) if p == LEVEL_BASE => say("Point topographique", "Survey Point"),
            (Val::Zero, _) if p == PRESSURE_CLASS => say("Norme", "Standard"),
            (Val::Int(c), _) if p == VIEW_DETAIL => match c {
                1 => say("Faible", "Coarse"),
                2 => say("Moyen", "Medium"),
                3 => say("Elevé", "Fine"),
                _ => return None,
            },
            (Val::Num(x), Some(Kind::Number(k))) => ann.quantity(k, *x, fmt)?,
            (Val::Zero, Some(Kind::Number(k))) => ann.quantity(k, 0.0, fmt)?,
            (Val::Zero, Some(Kind::Text | Kind::Elem)) => String::new(),
            (Val::Int(_) | Val::Zero, Some(Kind::YesNo)) => match (*v != Val::Zero && *v != Val::Int(0), fr) {
                (true, true) => "Oui",
                (true, false) => "Yes",
                (false, true) => "Non",
                (false, false) => "No",
            }
            .into(),
            (Val::Int(x), Some(Kind::Int)) => x.to_string(),
            (Val::Zero, Some(Kind::Int)) => "0".into(),
            (Val::Elem(-1), _) if p == PIPE_MATERIAL || p == MATERIAL => say("<Par catégorie>", "<By Category>"),
            (Val::Elem(-1), _) if matches!(p, PIPE_SCHEDULE | VIEW_TEMPLATE | SCOPE_BOX | -1012102 | -1012103) => say("Aucun(e)", "None"),
            (Val::Elem(z), _) if p == SPACE_ZONE => match self.stored(*z, SPACE_ZONE)? {
                Val::Text(s) => s.to_string(),
                _ => return None,
            },
            (Val::Elem(e), _) if *e > 0 => self.ids.name(*e)?.into(),
            (Val::Elem(_), _) => String::new(),
            _ => return None,
        })
    }
}

/// How Revit names a system's classification (`m_basicSystemType`).
fn system_class(c: i64, french: bool) -> Option<&'static str> {
    let (fr, en) = match c {
        1 => ("Soufflage", "Supply Air"),
        2 => ("Reprise", "Return Air"),
        3 => ("Extraction d'air", "Exhaust Air"),
        7 => ("Alimentation hydraulique", "Hydronic Supply"),
        8 => ("Retour hydraulique", "Hydronic Return"),
        16 => ("Sanitaire", "Sanitary"),
        17 => ("Aération", "Vent"),
        19 => ("Eau chaude sanitaire", "Domestic Hot Water"),
        20 => ("Eau froide sanitaire", "Domestic Cold Water"),
        22 => ("Autre", "Other"),
        23 => ("Système sous eau de protection contre les incendies", "Fire Protection Wet"),
        24 => ("Système sous air de protection contre les incendies", "Fire Protection Dry"),
        _ => return None,
    };
    Some(if french { fr } else { en })
}
