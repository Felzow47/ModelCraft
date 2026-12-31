//! The rows of a schedule, computed from the elements it lists as Revit does when it opens it
//! (the file keeps at most those last shown, maybe stale).
use crate::rvt_annot::{Annots, Fmt};
use crate::rvt_browser::sort_key;
use crate::rvt_geom::{Obj, Tree, G};
use crate::rvt_params::{Known, Params, Val};
use std::cmp::Ordering;

/// What a schedule's field shows.
#[derive(Clone, Debug, Default)]
struct Field {
    id: i64,
    hidden: bool,
    heading: String,
    /// Where its values come from (`m_sourceType`): 0 the element, 1 its type, 2 the count, 5 a
    /// formula, 7 its room, 16 its space, 20 several parameters…
    source: i64,
    /// Added up in the footers and the grand total (`m_displayType`).
    total: bool,
    /// The parameters it shows: one, or several combined, each with its prefix, suffix and the
    /// separator after it.
    parts: Vec<(String, i64, String, String)>,
    /// Its own number format.
    fmt: Option<(Fmt, bool)>,
}

/// A schedule's definition (`ScheduleSchema`).
#[derive(Clone, Debug, Default)]
pub(crate) struct Spec {
    pub category: i64,
    fields: Vec<Field>,
    /// Field, kind (1 has the parameter, 2 equals, 3 does not, 8 contains, 9 does not), value.
    filters: Vec<(i64, i64, Option<Val>)>,
    /// Field, descending, what its groups show ([`HEADER`]…).
    sorts: Vec<(i64, bool, i64)>,
    /// A row for each element, else for each group of the sort fields.
    itemized: bool,
    /// Its grand total's title and whether it counts the elements.
    total: Option<(String, bool)>,
    /// A key schedule: its rows are its own.
    keys: bool,
}

/// What the groups of a sort field show (`ScheduleSortField.m_groupingFlags`).
const HEADER: i64 = 2;
const FOOTER: i64 = 4;
const BLANK: i64 = 16;
const FOOTER_TITLE: i64 = 32;
const FOOTER_COUNT: i64 = 64;

fn text_of(o: &Obj, k: &str) -> Option<String> {
    match o.get(k)? {
        G::S(s) => Some(s.clone()),
        _ => None,
    }
}

impl Spec {
    pub fn of(sc: &Obj, tr: &Tree) -> Option<Spec> {
        let ids: Vec<i64> = sc.list("m_fieldIds").iter().map(|o| o.int("m_id").unwrap_or(-1)).collect();
        let objs = |k: &str| sc.ptrs(k).into_iter().filter_map(|i| tr.objs.get(i)).collect::<Vec<_>>();
        let on = |k: &str| sc.int(k).is_some_and(|v| v != 0);
        let field_of = |o: &Obj| o.obj("m_fieldId").and_then(|x| x.int("m_id")).unwrap_or(-1);
        let fields = objs("m_pFields")
            .iter()
            .enumerate()
            .map(|(k, f)| Field {
                id: ids.get(k).copied().unwrap_or(-1),
                hidden: f.int("m_hidden").unwrap_or(0) != 0,
                heading: text_of(f, "m_columnHeading").unwrap_or_default(),
                source: f.int("m_sourceType").unwrap_or(0),
                total: f.int("m_displayType") == Some(1),
                parts: match f.list("m_combineParameters") {
                    [] => vec![(String::new(), f.int("m_paramElemId").unwrap_or(-1), String::new(), String::new())],
                    l => l.iter().map(|c| (text_of(c, "m_prefix").unwrap_or_default(), c.int("m_paramId").unwrap_or(-1), text_of(c, "m_suffix").unwrap_or_default(), text_of(c, "m_separator").unwrap_or_default())).collect(),
                },
                fmt: f.ptr("m_pFormatOptions").and_then(|i| tr.objs.get(i)).and_then(|o| Fmt::of(o).map(|x| (x, o.int("m_unitSymbol").is_some_and(|s| s != 0)))),
            })
            .collect();
        // (`m_storageType`: 1 an integer, 2 a number, 3 a text, 4 an element)
        let value = |v: &Obj| match v.int("m_storageType")? {
            1 => v.int("m_int").map(Val::Int),
            2 => v.float("m_dbl").map(Val::Num),
            3 => v.obj("m_str").and_then(|x| text_of(x, "m_str")).map(|s| Val::Text(s.into())),
            4 => v.int("m_elemId").map(Val::Elem),
            _ => None,
        };
        Some(Spec {
            category: sc.int("m_categoryId")?,
            fields,
            filters: objs("m_filterArr").iter().map(|f| (field_of(f), f.int("m_filterType").unwrap_or(-1), f.obj("m_value").and_then(value))).collect(),
            sorts: objs("m_sortFieldArr").iter().map(|f| (field_of(f), f.int("m_sortOrder").unwrap_or(0) != 0, f.int("m_groupingFlags").unwrap_or(0))).collect(),
            itemized: on("m_bInstanceSchedule"),
            total: on("m_showGrandTotal").then(|| (text_of(sc, "m_grandTotalTitle").filter(|_| on("m_showGrandTotalTitle")).unwrap_or_default(), on("m_showGrandTotalCount"))),
            keys: on("m_bRefTable"),
        })
    }

    /// The stored columns (of `count`) whose field the schedule no longer has, as their own
    /// headings (`cells`: row, column, text) tell.
    pub fn stale_columns(&self, count: usize, cells: &[(usize, usize, String)]) -> Vec<usize> {
        let mut shown = self.fields.iter().filter(|f| !f.hidden).peekable();
        let mut extra = count.saturating_sub(shown.clone().count());
        (0..count)
            .filter(|&c| {
                let stale = extra > 0 && shown.peek().is_none_or(|f| !cells.iter().any(|x| x.1 == c && x.2 == f.heading));
                if stale {
                    extra -= 1;
                } else {
                    shown.next();
                }
                stale
            })
            .collect()
    }

    /// How many of a body's stored rows (`cells`: row, column, text) are headings: down to the
    /// first by which each shown column has had its own.
    pub fn heading_rows(&self, cells: &[(usize, usize, String)]) -> usize {
        let shown = self.fields.iter().filter(|f| !f.hidden).enumerate().filter(|(_, f)| !f.heading.is_empty());
        shown.filter_map(|(k, f)| cells.iter().filter(|c| c.1 == k && c.2 == f.heading).map(|c| c.0 + 1).min()).max().unwrap_or(0)
    }

    /// The rows under the headings of schedule `view`, in its shown columns, and whether every
    /// value in them is known (the others are left empty). None when what it lists is not known:
    /// its category, a value it filters by.
    pub fn rows(&self, view: i64, params: &Params, ann: &Annots) -> Option<(Vec<Vec<String>>, bool)> {
        let elems = if self.keys { params.keys_of(view) } else { params.of_category(self.category) };
        let field = |id: i64| self.fields.iter().position(|f| f.id == id);
        if elems.is_empty() && !self.keys {
            // (nothing of its category at all: maybe not read)
            return None;
        }
        let mut list: Vec<Row> = Vec::new();
        for e in elems {
            let mut keep = true;
            for (f, kind, want) in &self.filters {
                keep &= self.fields.get(field(*f)?)?.keeps(params, ann, e, *kind, want.as_ref())?;
            }
            if keep {
                list.push(self.fields.iter().map(|f| f.cell(params, ann, e)).collect());
            }
        }
        let known = list.iter().flat_map(|r| r.iter().zip(&self.fields)).all(|(c, f)| f.hidden || c.value != Known::Unknown);
        let sorts: Vec<(usize, bool, i64)> = self.sorts.iter().filter_map(|s| Some((field(s.0)?, s.1, s.2))).collect();
        list.sort_by(|a, b| {
            let mut keys = sorts.iter().map(|(k, down, _)| if *down { b[*k].order(&a[*k]) } else { a[*k].order(&b[*k]) });
            keys.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
        });
        Some((self.lay_out(&list, &sorts, params, ann), known))
    }

    /// The sorted rows with their groups' headers, footers and blank lines, and the grand total.
    fn lay_out(&self, list: &[Row], sorts: &[(usize, bool, i64)], params: &Params, ann: &Annots) -> Vec<Vec<String>> {
        let shown: Vec<usize> = (0..self.fields.len()).filter(|k| !self.fields[*k].hidden).collect();
        let line = |first: &str| (0..shown.len()).map(|k| if k == 0 { first.to_string() } else { String::new() }).collect::<Vec<_>>();
        let summed = |rows: &[Row], first: String| {
            let mut l: Vec<String> = shown.iter().map(|&k| if self.fields[k].total { self.fields[k].sum(rows, k, params, ann) } else { String::new() }).collect();
            if let Some(f) = l.first_mut().filter(|_| !first.is_empty()) {
                *f = first;
            }
            l
        };
        // the sort field from which row `i` differs from the one before
        let breaks = |i: usize| sorts.iter().position(|(k, ..)| list[i][*k].text != list[i - 1][*k].text);
        let mut out = Vec::new();
        let mut starts = vec![0; sorts.len()];
        let mut run = 0;
        for i in 0..list.len() {
            let from = if i == 0 { Some(0) } else { breaks(i) };
            if let Some(from) = from {
                for (k, ..) in sorts.iter().skip(from).filter(|s| s.2 & HEADER != 0) {
                    out.push(line(&list[i][*k].text));
                }
                starts[from.min(sorts.len())..].fill(i);
            }
            let next = if i + 1 == list.len() { Some(0) } else { breaks(i + 1) };
            if self.itemized {
                out.push(shown.iter().map(|&k| list[i][k].text.clone()).collect());
            } else if next.is_some() {
                out.push(shown.iter().map(|&k| self.fields[k].merged(&list[run..=i], k, params, ann)).collect());
                run = i + 1;
            }
            let Some(next) = next else { continue };
            for (l, (k, _, flags)) in sorts.iter().enumerate().skip(next).rev().filter(|(_, s)| s.2 & FOOTER != 0) {
                let group = &list[starts[l]..=i];
                let title = if flags & FOOTER_TITLE != 0 { list[i][*k].text.as_str() } else { "" };
                out.push(summed(group, counted(title, flags & FOOTER_COUNT != 0, group.len())));
            }
            if i + 1 < list.len() && sorts[next].2 & BLANK != 0 {
                out.push(line(""));
            }
        }
        if let Some((title, count)) = self.total.as_ref().filter(|_| !list.is_empty()) {
            out.push(summed(list, counted(title, *count, list.len())));
        }
        out
    }
}

/// A footer's text: its title and how many elements it counts.
fn counted(title: &str, count: bool, n: usize) -> String {
    match (title, count) {
        (t, false) => t.into(),
        ("", true) => n.to_string(),
        (t, true) => format!("{t}: {n}"),
    }
}

type Row = Vec<Cell>;

/// A cell: what it holds and how it is written.
#[derive(Clone, Debug)]
struct Cell {
    value: Known,
    text: String,
}

impl Cell {
    fn order(&self, o: &Cell) -> Ordering {
        match (&self.value, &o.value) {
            (Known::Is(Val::Num(a)), Known::Is(Val::Num(b))) => a.total_cmp(b),
            // (a choice, written as words, sorts by them)
            (Known::Is(Val::Int(a)), Known::Is(Val::Int(b))) if self.text.starts_with(|c: char| c == '-' || c.is_ascii_digit()) => a.cmp(b),
            // (whatever their case and accents, their numbers by value: "A 2" before "A 10")
            _ => sort_key(&self.text).cmp(&sort_key(&o.text)).then_with(|| self.text.cmp(&o.text)),
        }
    }
}

impl Field {
    /// Where its values are for element `e` (-1: it is in no room, no space).
    fn holder(&self, params: &Params, e: i64) -> i64 {
        match self.source {
            7 => params.room(e),
            10 => params.project,
            16 => params.space(e),
            _ => e,
        }
    }

    fn cell(&self, params: &Params, ann: &Annots, e: i64) -> Cell {
        let e = self.holder(params, e);
        let one = |p: i64| -> Cell {
            let value = params.value(ann, e, p);
            let text = match &value {
                Known::Is(v) => params.text(ann, p, v, self.fmt),
                Known::Empty => Some(String::new()),
                Known::Unknown => None,
            };
            match text {
                Some(text) => Cell { value, text },
                None => Cell { value: Known::Unknown, text: String::new() },
            }
        };
        match (self.source, &self.parts[..]) {
            (2, _) => Cell { value: Known::Is(Val::Int(1)), text: "1".into() },
            // shortcut: formulas are not worked out, their cells stay empty, until a schedule needs them
            (5, _) => Cell { value: Known::Unknown, text: String::new() },
            (_, [(_, p, ..)]) if self.source != 20 => one(*p),
            (_, parts) => {
                let mut text = String::new();
                for (k, (pre, p, suf, sep)) in parts.iter().enumerate() {
                    let c = one(*p);
                    if c.value == Known::Unknown {
                        return c;
                    }
                    if !c.text.is_empty() {
                        text += &format!("{pre}{}{suf}{}", c.text, if k + 1 < parts.len() { sep } else { "" });
                    }
                }
                Cell { value: Known::Is(Val::Text(text.as_str().into())), text }
            }
        }
    }

    /// Whether element `e` passes a filter on this field; none when that is not known.
    fn keeps(&self, params: &Params, ann: &Annots, e: i64, kind: i64, want: Option<&Val>) -> Option<bool> {
        if kind == 1 {
            return Some(params.has(self.holder(params, e), self.parts.first()?.1));
        }
        let c = self.cell(params, ann, e);
        let same = |want: &Val| match (&c.value, want) {
            (Known::Unknown, _) => None,
            (_, Val::Text(w)) => Some(c.text == **w),
            (Known::Is(Val::Zero), w) => Some(matches!(w, Val::Int(0)) || *w == Val::Num(0.0)),
            (Known::Is(v), w) => Some(v == w),
            (Known::Empty, _) => Some(false),
        };
        let within = |want: &Val| match (&c.value, want) {
            (Known::Unknown, _) => None,
            (_, Val::Text(w)) => Some(c.text.contains(&**w)),
            _ => None,
        };
        match kind {
            2 => same(want?),
            3 => same(want?).map(|x| !x),
            8 => within(want?),
            9 => within(want?).map(|x| !x),
            _ => None,
        }
    }

    /// Its total over `rows` (column `k`), empty when one of its values is not known.
    fn sum(&self, rows: &[Row], k: usize, params: &Params, ann: &Annots) -> String {
        let mut sum = 0.0;
        for r in rows {
            sum += match &r[k].value {
                Known::Is(Val::Num(x)) => *x,
                Known::Is(Val::Int(x)) => *x as f64,
                Known::Empty | Known::Is(Val::Zero | Val::NotComputed) => 0.0,
                _ => return String::new(),
            };
        }
        if self.source == 2 {
            return format!("{sum}");
        }
        params.text(ann, self.parts[0].1, &Val::Num(sum), self.fmt).unwrap_or_default()
    }

    /// What it shows for several elements in one row.
    fn merged(&self, rows: &[Row], k: usize, params: &Params, ann: &Annots) -> String {
        if self.total || self.source == 2 {
            return self.sum(rows, k, params, ann);
        }
        if rows.iter().any(|r| r[k].value == Known::Unknown) {
            return String::new();
        }
        let first = &rows[0][k].text;
        if rows.iter().all(|r| r[k].text == *first) {
            return first.clone();
        }
        if params.ids.french { "<multiples>" } else { "<varies>" }.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_of_a_schedule() {
        let f = |id, total| Field { id, total, source: if total { 2 } else { 0 }, parts: vec![(String::new(), id, String::new(), String::new())], ..Default::default() };
        let mut s = Spec { fields: vec![f(1, false), f(2, false), f(3, true)], itemized: true, total: Some(("Total".into(), true)), ..Default::default() };
        let cell = |t: &str| Cell { value: Known::Is(Val::Text(t.into())), text: t.into() };
        let one = || Cell { value: Known::Is(Val::Int(1)), text: "1".into() };
        let list: Vec<Row> = [("a", "x"), ("a", "y"), ("b", "y")].iter().map(|(a, b)| vec![cell(a), cell(b), one()]).collect();
        let lay = |s: &Spec, flags| s.lay_out(&list, &[(0, false, flags)], &Params::default(), &Annots::default()).iter().map(|r| r.join("|")).collect::<Vec<_>>();
        assert_eq!(lay(&s, HEADER | FOOTER | FOOTER_TITLE | FOOTER_COUNT | BLANK), ["a||", "a|x|1", "a|y|1", "a: 2||2", "||", "b||", "b|y|1", "b: 1||1", "Total: 3||3"]);
        // a row for each group
        s.itemized = false;
        assert_eq!(lay(&s, 0), ["a|<varies>|2", "b|y|1", "Total: 3||3"]);
        // a stored column whose field is gone
        s.fields.iter_mut().zip(["A", "B", "C"]).for_each(|(f, h)| f.heading = h.into());
        let stored: Vec<(usize, usize, String)> = ["A", "Old", "B", "C"].iter().enumerate().map(|(k, h)| (0, k, h.to_string())).collect();
        assert_eq!((s.stale_columns(4, &stored), s.stale_columns(3, &stored)), (vec![1], vec![]));
        assert_eq!([cell("A 2").order(&cell("a 10")), cell("b").order(&cell("A"))], [Ordering::Less, Ordering::Greater]);
    }
}
