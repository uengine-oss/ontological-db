//! `WITH` and `RETURN` after a write clause (D38, E40/E41).
//!
//! The read path compiles a projection into SQL. After a write the rows are
//! Rust values — the bindings the write clauses updated — so the projection is
//! evaluated here: grouping and aggregates, DISTINCT, ORDER BY, SKIP, LIMIT,
//! with the same answers the compiled SQL gives. Before this, an aggregate was
//! folded over every row whatever the grouping keys (`RETURN n.g, count(*)`
//! was one row), `sum` of integers was a float, and DISTINCT, ORDER BY, SKIP
//! and LIMIT were ignored, after `WITH` as after `RETURN`.
//!
//! Rows arrive one at a time (`push`), as the write clauses produce them, so
//! a `RETURN` still sees each row as it was when that row was written; the
//! result is formed at `finish`.

use super::ast::*;
use super::eval::{self, Env, TYPE_ERROR};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const AGGS: &[&str] = &["count", "sum", "avg", "min", "max", "collect", "stdev", "percentile"];

fn is_agg_call(e: &Expr) -> bool {
    matches!(e, Expr::Func { name, .. } if AGGS.contains(&name.to_ascii_lowercase().as_str()))
}

/// The name an aggregate call's result is bound to while the item around it
/// is evaluated: not a name a query can write.
fn agg_var(k: usize) -> String {
    format!("\u{1}agg{k}")
}

/// `e` with every aggregate call replaced by a variable holding its result;
/// the calls are appended to `calls`.
fn lift_aggs(e: &Expr, calls: &mut Vec<Expr>) -> Expr {
    if is_agg_call(e) {
        calls.push(e.clone());
        return Expr::Var(agg_var(calls.len() - 1));
    }
    let b = |x: &Expr, calls: &mut Vec<Expr>| Box::new(lift_aggs(x, calls));
    match e {
        Expr::Prop(x, p) => Expr::Prop(b(x, calls), p.clone()),
        Expr::Binary(op, l, r) => Expr::Binary(*op, b(l, calls), b(r, calls)),
        Expr::Not(x) => Expr::Not(b(x, calls)),
        Expr::Neg(x) => Expr::Neg(b(x, calls)),
        Expr::IsNull(x, w) => Expr::IsNull(b(x, calls), *w),
        Expr::Func { name, args, distinct } => Expr::Func {
            name: name.clone(),
            args: args.iter().map(|a| lift_aggs(a, calls)).collect(),
            distinct: *distinct,
        },
        Expr::List(xs) => Expr::List(xs.iter().map(|x| lift_aggs(x, calls)).collect()),
        Expr::Map(kv) => Expr::Map(kv.iter().map(|(k, v)| (k.clone(), lift_aggs(v, calls))).collect()),
        Expr::Case { operand, whens, else_ } => Expr::Case {
            operand: operand.as_ref().map(|o| b(o, calls)),
            whens: whens.iter().map(|(w, t)| (lift_aggs(w, calls), lift_aggs(t, calls))).collect(),
            else_: else_.as_ref().map(|x| b(x, calls)),
        },
        other => other.clone(),
    }
}

struct Group {
    keys: Vec<Value>,
    env: Env,
    args: Vec<Vec<Value>>,
}

pub struct Projector<'a> {
    proj: &'a Projection,
    names: Vec<String>,
    /// Items with their aggregate calls lifted out (aggregating projections).
    items: Vec<Expr>,
    order: Vec<Expr>,
    calls: Vec<Expr>,
    aggregating: bool,
    /// Non-aggregating: each row's item values and its sort keys.
    rows: Vec<(Map<String, Value>, Vec<Value>)>,
    groups: Vec<Group>,
    index: HashMap<String, usize>,
    /// A `WITH`: a path variable passes on as carried, with its nodes (D47).
    keep_paths: bool,
}

impl<'a> Projector<'a> {
    pub fn new(proj: &'a Projection) -> Self {
        let aggregating = proj.items.iter().any(|i| i.expr.is_aggregate());
        let names = proj
            .items
            .iter()
            .map(|i| i.name())
            .collect();
        let mut calls = Vec::new();
        let (items, order) = if aggregating {
            let items = proj.items.iter().map(|i| lift_aggs(&i.expr, &mut calls)).collect();
            let order = proj.order.iter().map(|o| lift_aggs(&o.expr, &mut calls)).collect();
            (items, order)
        } else {
            (Vec::new(), proj.order.iter().map(|o| o.expr.clone()).collect())
        };
        Projector {
            proj,
            names,
            items,
            order,
            calls,
            aggregating,
            rows: Vec::new(),
            groups: Vec::new(),
            index: HashMap::new(),
            keep_paths: false,
        }
    }

    /// For a `WITH`, whose rows are bindings: a path variable it names keeps
    /// its nodes for `nodes(p)` further on (D47).
    pub fn for_with(proj: &'a Projection) -> Self {
        Projector { keep_paths: true, ..Self::new(proj) }
    }

    /// An item's value: a path variable as it is carried when `keep_paths`.
    fn item_value(e: &Expr, env: &Env, params: &Value, keep_paths: bool) -> Result<Value, String> {
        match e {
            Expr::Var(v)
                if keep_paths
                    && env.get(v).is_some_and(|x| {
                        eval::is_carried_path(x) || matches!(x, Value::Array(xs) if eval::is_carried_path_list(xs))
                    }) =>
            {
                Ok(env[v].clone())
            }
            _ => eval::eval_or_null(e, env, params),
        }
    }

    /// Whether this projection needs every row before it can pass any on:
    /// aggregates, DISTINCT, ORDER BY, SKIP, LIMIT. A `WITH` without them is
    /// applied row by row instead.
    pub fn is_barrier(proj: &Projection) -> bool {
        proj.distinct
            || !proj.order.is_empty()
            || proj.skip.is_some()
            || proj.limit.is_some()
            || proj.items.iter().any(|i| i.expr.is_aggregate())
    }

    /// One row's projection, without aggregates: `WITH a, b.x AS y` (and `*`).
    pub fn project_row(proj: &Projection, env: &Env, params: &Value) -> Result<Map<String, Value>, String> {
        Self::project_row_as(proj, env, params, true)
    }

    fn project_row_as(proj: &Projection, env: &Env, params: &Value, keep_paths: bool) -> Result<Map<String, Value>, String> {
        let mut out = Map::new();
        for item in &proj.items {
            if matches!(item.expr, Expr::Star) {
                for (k, v) in env {
                    out.insert(k.clone(), v.clone());
                }
                continue;
            }
            let name = item.name();
            out.insert(name, Self::item_value(&item.expr, env, params, keep_paths)?);
        }
        Ok(out)
    }

    pub fn push(&mut self, env: &Env, params: &Value) -> Result<(), String> {
        if !self.aggregating {
            let row = Self::project_row_as(self.proj, env, params, self.keep_paths)?;
            let mut keys = Vec::with_capacity(self.order.len());
            if !self.order.is_empty() {
                // ORDER BY sees the row's variables and the projection's aliases.
                let mut scope = env.clone();
                for (k, v) in &row {
                    scope.insert(k.clone(), v.clone());
                }
                for o in &self.order {
                    keys.push(eval::eval_or_null(o, &scope, params)?);
                }
            }
            self.rows.push((row, keys));
            return Ok(());
        }
        let mut keys = Vec::new();
        for (item, lifted) in self.proj.items.iter().zip(&self.items) {
            if !item.expr.is_aggregate() {
                keys.push(Self::item_value(lifted, env, params, self.keep_paths)?);
            }
        }
        let id = Value::Array(keys.clone()).to_string();
        let g = match self.index.get(&id) {
            Some(&g) => g,
            None => {
                self.groups.push(Group { keys, env: env.clone(), args: vec![Vec::new(); self.calls.len()] });
                self.index.insert(id, self.groups.len() - 1);
                self.groups.len() - 1
            }
        };
        for (k, call) in self.calls.iter().enumerate() {
            let Expr::Func { args, .. } = call else { unreachable!() };
            let v = match args.first() {
                None | Some(Expr::Star) => json!(true),
                // `collect(p)` in a WITH collects the carried paths (D48).
                Some(a @ Expr::Var(_)) if self.keep_paths && is_collect(call) => {
                    Self::item_value(a, env, params, true)?
                }
                Some(a) => eval::eval_or_null(a, env, params)?,
            };
            self.groups[g].args[k].push(v);
        }
        Ok(())
    }

    pub fn finish(mut self, params: &Value) -> Result<Vec<Map<String, Value>>, String> {
        let mut rows: Vec<(Map<String, Value>, Vec<Value>)> = if self.aggregating {
            // Aggregating over no grouping keys gives one row even over no
            // rows: `count(*)` is 0, `collect` is [].
            let grouped = self.proj.items.iter().any(|i| !i.expr.is_aggregate());
            if self.groups.is_empty() && !grouped {
                self.groups.push(Group { keys: Vec::new(), env: Env::new(), args: vec![Vec::new(); self.calls.len()] });
            }
            let mut out = Vec::with_capacity(self.groups.len());
            for g in std::mem::take(&mut self.groups) {
                let mut scope = g.env;
                for (k, (call, args)) in self.calls.iter().zip(g.args).enumerate() {
                    scope.insert(agg_var(k), fold(call, args)?);
                }
                let mut row = Map::new();
                let mut keys = g.keys.into_iter();
                for ((item, lifted), name) in self.proj.items.iter().zip(&self.items).zip(&self.names) {
                    let v = if item.expr.is_aggregate() {
                        Self::item_value(lifted, &scope, params, self.keep_paths)?
                    } else {
                        keys.next().unwrap_or(Value::Null)
                    };
                    row.insert(name.clone(), v);
                }
                let mut sort = Vec::with_capacity(self.order.len());
                if !self.order.is_empty() {
                    for (k, v) in &row {
                        scope.insert(k.clone(), v.clone());
                    }
                    for (o, orig) in self.order.iter().zip(&self.proj.order) {
                        // `ORDER BY n.g` after `RETURN n.g, count(*)` names an
                        // item by its expression, not by an alias.
                        let same = self.proj.items.iter().position(|i| {
                            format!("{:?}", i.expr) == format!("{:?}", orig.expr)
                        });
                        sort.push(match same {
                            Some(i) => row.get(&self.names[i]).cloned().unwrap_or(Value::Null),
                            None => eval::eval_or_null(o, &scope, params)?,
                        });
                    }
                }
                out.push((row, sort));
            }
            out
        } else {
            std::mem::take(&mut self.rows)
        };

        if self.proj.distinct {
            let mut seen = std::collections::HashSet::new();
            rows.retain(|(r, _)| seen.insert(Value::Object(r.clone()).to_string()));
        }
        if !self.proj.order.is_empty() {
            let desc: Vec<bool> = self.proj.order.iter().map(|o| o.desc).collect();
            // A stable sort: rows equal on every key keep their order.
            rows.sort_by(|(_, a), (_, b)| {
                for ((x, y), d) in a.iter().zip(b).zip(&desc) {
                    let o = eval::order_cmp(x, y);
                    let o = if *d { o.reverse() } else { o };
                    if o != std::cmp::Ordering::Equal {
                        return o;
                    }
                }
                std::cmp::Ordering::Equal
            });
        }
        let count = |e: &Option<Expr>, what: &str| -> Result<Option<usize>, String> {
            let Some(e) = e else { return Ok(None) };
            match eval::eval_or_null(e, &Env::new(), params)? {
                Value::Number(n) if n.as_u64().is_some() => Ok(n.as_u64().map(|n| n as usize)),
                other => Err(format!("{what} expects a non-negative integer, got {other}")),
            }
        };
        let skip = count(&self.proj.skip, "SKIP")?.unwrap_or(0);
        let limit = count(&self.proj.limit, "LIMIT")?;
        Ok(rows
            .into_iter()
            .skip(skip)
            .take(limit.unwrap_or(usize::MAX))
            .map(|(r, _)| r)
            .collect())
    }
}

/// One aggregate over the values its argument took in a group, as the read
/// path's SQL computes it (D38, E41): nulls are skipped; `sum` of integers is
/// an integer, of anything with a float a float, of nothing 0; `avg` is a
/// float (null over nothing); `min`/`max` keep the value's type and order
/// mixed values as Cypher does (strings, then booleans, then numbers; lists
/// and maps take no part, as on the read path); `count(*)` counts rows.
fn is_collect(call: &Expr) -> bool {
    matches!(call, Expr::Func { name, .. } if name.eq_ignore_ascii_case("collect"))
}

fn fold(call: &Expr, args: Vec<Value>) -> Result<Value, String> {
    let Expr::Func { name, args: fargs, distinct } = call else { unreachable!() };
    let f = name.to_ascii_lowercase();
    if f == "count" && matches!(fargs.first(), None | Some(Expr::Star)) {
        return Ok(json!(args.len()));
    }
    let mut values: Vec<Value> = args.into_iter().filter(|v| !v.is_null()).collect();
    if *distinct {
        // Order of first appearance, which is what `collect(DISTINCT x)`
        // returns. serde_json's map is a BTreeMap, so the text is canonical.
        let mut seen = std::collections::HashSet::new();
        values.retain(|v| seen.insert(v.to_string()));
    }
    let numbers = |values: &[Value]| -> Result<(), String> {
        match values.iter().find(|v| !v.is_number()) {
            Some(v) => Err(format!(
                "{TYPE_ERROR}: cannot apply {f} to {}",
                match v {
                    Value::String(_) => "string",
                    Value::Bool(_) => "boolean",
                    Value::Array(_) => "array",
                    _ => "object",
                }
            )),
            None => Ok(()),
        }
    };
    Ok(match f.as_str() {
        "count" => json!(values.len()),
        "collect" => Value::Array(values),
        "sum" => {
            numbers(&values)?;
            // Integers exactly, in i128 so that the order of the rows cannot
            // matter: only a total outside i64 is an overflow (D45; it was a
            // float, silently rounded), as og__sum has it.
            let ints: Option<Vec<i64>> =
                values.iter().map(|v| if v.is_f64() { None } else { v.as_i64() }).collect();
            match ints {
                Some(xs) => {
                    let total: i128 = xs.into_iter().map(i128::from).sum();
                    json!(i64::try_from(total).map_err(|_| eval::int_overflow("sum()"))?)
                }
                // A float sum past f64 is infinite: null, as `1e308 * 10`.
                None => json!(values.iter().filter_map(Value::as_f64).sum::<f64>()),
            }
        }
        "avg" => {
            numbers(&values)?;
            if values.is_empty() {
                Value::Null
            } else {
                json!(values.iter().filter_map(Value::as_f64).sum::<f64>() / values.len() as f64)
            }
        }
        "min" | "max" => {
            let candidates = values.into_iter().filter(|v| !v.is_array() && !v.is_object());
            let pick = if f == "min" {
                candidates.min_by(eval::order_cmp)
            } else {
                candidates.max_by(eval::order_cmp)
            };
            pick.unwrap_or(Value::Null)
        }
        _ => Value::Null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agg(name: &str, distinct: bool, args: Vec<Value>) -> Value {
        let call = Expr::Func { name: name.into(), args: vec![Expr::Var("x".into())], distinct };
        fold(&call, args).unwrap()
    }

    #[test]
    fn aggregates_keep_cypher_types() {
        assert_eq!(agg("sum", false, vec![json!(1), json!(2)]).to_string(), "3");
        assert_eq!(agg("sum", false, vec![json!(1), json!(2.5)]).to_string(), "3.5");
        assert_eq!(agg("sum", false, vec![]).to_string(), "0");
        assert_eq!(agg("avg", false, vec![json!(1), json!(3)]).to_string(), "2.0");
        assert_eq!(agg("avg", false, vec![]), Value::Null);
        assert_eq!(agg("min", false, vec![json!(1), json!("a"), json!(0.5)]), json!("a"));
        assert_eq!(agg("max", false, vec![json!(1), json!("a"), json!(true)]), json!(1));
        assert_eq!(agg("count", true, vec![json!(1), json!(1), Value::Null]), json!(1));
        let call = Expr::Func { name: "sum".into(), args: vec![Expr::Var("x".into())], distinct: false };
        assert!(fold(&call, vec![json!("a")]).unwrap_err().starts_with(TYPE_ERROR));
        // D45: a partial sum past i64 is fine, a total past it an overflow
        assert_eq!(agg("sum", false, vec![json!(i64::MAX), json!(1), json!(-2)]), json!(i64::MAX - 1));
        assert_eq!(fold(&call, vec![json!(i64::MAX), json!(1)]).unwrap_err(), "Cypher integer overflow in sum()");
        assert_eq!(agg("sum", false, vec![json!(1e308), json!(1e308)]), Value::Null);
    }
}
