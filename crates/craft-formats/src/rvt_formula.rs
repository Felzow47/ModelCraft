//! The formulas of Revit family parameters and the families' size tables: a nested family at
//! sizes its host gives it, for which the file keeps no type.

use crate::rvt_browser::Schema;
use crate::rvt_geom::{Obj, Tree, G};
use std::collections::HashMap;

/// A size table (`FamilySizeTableManager`), in Revit's internal units: its columns' names, its
/// rows (NaN where a cell holds no number). The columns after the first (the rows' names) are
/// the keys, in order, then the values.
#[derive(Debug, Default, Clone)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<f64>>,
}

/// The size tables of a `Family` element, by name.
pub fn tables(tr: &Tree, s: &Schema) -> HashMap<String, Table> {
    let text = |o: &Obj, k: &str| match o.get(k) {
        Some(G::S(t)) => t.clone(),
        _ => String::new(),
    };
    let managers = tr.objs.iter().filter(|o| s.name(o.tag) == "FamilySizeTableManager");
    managers
        .flat_map(|m| m.list("m_mapSizeTables"))
        .filter_map(|e| {
            let t = e.obj("second")?;
            let columns = t.list("m_columns");
            // to feet, radians: the unit the column is shown in (a plain number has none)
            let unit = |c: &Obj| match (c.int("m_unitType"), c.int("m_displayUnitType")) {
                (Some(4), _) => 1.0,
                (_, Some(0)) => 1.0 / 0.3048,
                (_, Some(1)) => 1.0 / 30.48,
                (_, Some(2)) => 1.0 / 304.8,
                (_, Some(5 | 6)) => 1.0 / 12.0,
                (_, Some(15)) => std::f64::consts::PI / 180.0,
                _ => 1.0,
            };
            let units: Vec<f64> = columns.iter().map(unit).collect();
            let row = |r: &Obj| match r.get("m_rowValues") {
                Some(G::Ps(v)) => v.iter().zip(&units).map(|(c, u)| c.and_then(|i| tr.objs.get(i)?.float("m_value")).map_or(f64::NAN, |x| x * u)).collect(),
                _ => Vec::new(),
            };
            Some((text(e, "first"), Table { columns: columns.iter().map(|c| text(c, "m_name")).collect(), rows: t.list("m_cellValues").iter().map(row).collect() }))
        })
        .collect()
}

/// A parameter's formula. Yes is 1, no is 0.
#[derive(Debug, Clone)]
pub enum Expr {
    Num(f64),
    Param(i64),
    Neg(Box<Expr>),
    Binary(i64, Box<[Expr; 2]>),
    Call(i64, Vec<Expr>),
    /// `size_lookup`: table, column, value when no row has the keys, keys.
    Lookup(String, String, Vec<Expr>),
}

impl Expr {
    /// The formula at object `i` of a family type's element; `strings`: the type's text
    /// parameters (a table's name).
    pub fn read(tr: &Tree, s: &Schema, i: usize, strings: &HashMap<i64, String>) -> Option<Expr> {
        let o = tr.objs.get(i)?;
        let sub = |i: Option<usize>| Expr::read(tr, s, i?, strings);
        Some(match s.name(o.tag) {
            "NumberConstantExpression" => Expr::Num(o.float("m_value")?),
            "ParameterExpression" => Expr::Param(o.int("m_paramId")?),
            "ParenExpression" => sub(pointers(o).first().copied())?,
            "UnaryOperatorExpression" => Expr::Neg(Box::new(sub(pointers(o).first().copied())?)),
            "BinaryOperatorExpression" => match pointers(o)[..] {
                [a, b] => Expr::Binary(o.int("m_binaryOperator")?, Box::new([sub(Some(a))?, sub(Some(b))?])),
                _ => return None,
            },
            "FunctionExpression" => {
                let (f, a) = (o.int("m_function")?, pointers(o));
                if f == 21 {
                    let text = |i: usize| {
                        let o = tr.objs.get(i)?;
                        match o.get("m_value") {
                            Some(G::S(t)) => Some(t.clone()),
                            _ => strings.get(&o.int("m_paramId")?).cloned(),
                        }
                    };
                    let rest: Option<Vec<Expr>> = a.get(2..)?.iter().map(|&i| sub(Some(i))).collect();
                    return Some(Expr::Lookup(text(a[0])?, text(a[1])?, rest?));
                }
                let a: Option<Vec<Expr>> = a.into_iter().map(|i| sub(Some(i))).collect();
                Expr::Call(f, a?)
            }
            _ => return None,
        })
    }

    /// Its value, the parameters' given by `of`. None: something it needs is not known.
    pub fn value(&self, of: &dyn Fn(i64) -> Option<f64>, tables: &HashMap<String, Table>) -> Option<f64> {
        let same = |a: f64, b: f64| (a - b).abs() < 1e-6 * a.abs().max(1.0);
        let yes = |b: bool| if b { 1.0 } else { 0.0 };
        let v = match self {
            Expr::Num(x) => *x,
            Expr::Param(p) => of(*p)?,
            Expr::Neg(a) => -a.value(of, tables)?,
            Expr::Binary(op, ab) => {
                let (a, b) = (ab[0].value(of, tables)?, ab[1].value(of, tables)?);
                match op {
                    1 => a + b,
                    2 => a - b,
                    3 => a * b,
                    4 => a / b,
                    5 => a.powf(b),
                    6 => yes(same(a, b)),
                    7 => yes(a > b),
                    8 => yes(a < b),
                    _ => return None,
                }
            }
            // (`if`: the side not taken may have no value)
            Expr::Call(10, a) if a.len() == 3 => a[if a[0].value(of, tables)? != 0.0 { 1 } else { 2 }].value(of, tables)?,
            Expr::Call(f, a) => {
                let a: Option<Vec<f64>> = a.iter().map(|x| x.value(of, tables)).collect();
                let a = a?;
                match (f, &a[..]) {
                    (1, [x]) => x.sin(),
                    (2, [x]) => x.cos(),
                    (3, [x]) => x.tan(),
                    (4, [x]) => x.asin(),
                    (9, [x]) => x.sqrt(),
                    (11, _) => yes(a.iter().any(|x| *x != 0.0)),
                    (12, _) => yes(a.iter().all(|x| *x != 0.0)),
                    (13, [x]) => yes(*x == 0.0),
                    (14, [x]) => x.abs(),
                    _ => return None,
                }
            }
            Expr::Lookup(table, column, a) => {
                let keys: Option<Vec<f64>> = a[1..].iter().map(|x| x.value(of, tables)).collect();
                let (keys, t) = (keys?, tables.get(table)?);
                let c = t.columns.iter().position(|n| n == column)?;
                let row = t.rows.iter().find(|r| keys.iter().enumerate().all(|(i, k)| r.get(i + 1).is_some_and(|x| same(*x, *k))));
                match row.and_then(|r| r.get(c)).filter(|x| x.is_finite()) {
                    Some(x) => *x,
                    None => a[0].value(of, tables)?,
                }
            }
        };
        v.is_finite().then_some(v)
    }
}

/// The objects an expression points to, in order.
fn pointers(o: &Obj) -> Vec<usize> {
    let mut out = Vec::new();
    for (_, g) in &o.fields {
        match g {
            G::P(Some(i)) => out.push(*i),
            G::Ps(v) => out.extend(v.iter().flatten()),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formula_with_a_size_table() {
        // if(DN > 1, 2 * size_lookup(T, "L", 9, DN), 0)
        let p = || Expr::Param(1);
        let e = Expr::Call(
            10,
            vec![Expr::Binary(7, Box::new([p(), Expr::Num(1.0)])), Expr::Binary(3, Box::new([Expr::Num(2.0), Expr::Lookup("T".into(), "L".into(), vec![Expr::Num(9.0), p()])])), Expr::Num(0.0)],
        );
        let t = Table { columns: ["", "DN", "L"].map(String::from).to_vec(), rows: vec![vec![f64::NAN, 2.0, 5.0], vec![f64::NAN, 3.0, 6.0]] };
        let tables = [("T".to_string(), t)].into_iter().collect();
        let at = |dn: f64| e.value(&|q| (q == 1).then_some(dn), &tables);
        assert_eq!([at(3.0), at(4.0), at(0.5)], [Some(12.0), Some(18.0), Some(0.0)]);
        assert_eq!(e.value(&|_| None, &tables), None);
    }
}
