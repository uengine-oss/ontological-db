//! Expression evaluation for the write path.
//!
//! Read queries compile expressions into SQL. Write clauses (`CREATE`, `SET`,
//! `MERGE`) need values *in Rust* to build property payloads, so they get this
//! small evaluator over already-bound rows.

use super::ast::*;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

pub type Env = HashMap<String, Value>;

pub fn eval(e: &Expr, env: &Env, params: &Value) -> Result<Value, String> {
    Ok(match e {
        Expr::Lit(Lit::Int(i)) => json!(i),
        Expr::Lit(Lit::Float(f)) => json!(f),
        Expr::Lit(Lit::Str(s)) => json!(s),
        Expr::Lit(Lit::Bool(b)) => json!(b),
        Expr::Lit(Lit::Null) => Value::Null,
        Expr::Param(p) => params.get(p).cloned().unwrap_or(Value::Null),
        // A path is carried with its nodes; its value is its relationships (D47).
        Expr::Var(v) => match env.get(v) {
            Some(p) if is_carried_path(p) => p["_og_rels"].clone(),
            // A list of carried paths (`collect(p)`, D48): their values.
            Some(Value::Array(xs)) if is_carried_path_list(xs) => {
                Value::Array(xs.iter().map(|p| p["_og_rels"].clone()).collect())
            }
            other => other.cloned().unwrap_or(Value::Null),
        },
        // A key of a map, node or relationship (all objects here); of null,
        // null. Of anything else a type error, as in Neo4j and on the read
        // path (D48) — this was null.
        Expr::Prop(base, p) => prop_of(eval(base, env, params)?, p)?,
        Expr::List(xs) => {
            Value::Array(xs.iter().map(|x| eval(x, env, params)).collect::<Result<_, _>>()?)
        }
        Expr::Map(kv) => {
            let mut m = Map::new();
            for (k, v) in kv {
                m.insert(k.clone(), eval(v, env, params)?);
            }
            Value::Object(m)
        }
        Expr::Neg(a) => match eval(a, env, params)? {
            Value::Number(n) => match n.as_i64() {
                // -(-9223372036854775808) has no integer (D45): an error, as on
                // the read path, not the float it became.
                Some(i) => json!(i.checked_neg().ok_or_else(|| int_overflow("unary -"))?),
                None => n.as_f64().map(|f| json!(-f)).unwrap_or(Value::Null),
            },
            Value::Null => Value::Null,
            // As the read path says it (D38): `-'a'` is an error, not null.
            other => return Err(format!("{TYPE_ERROR}: cannot apply unary - to {}", kind(&other))),
        },
        // Three-valued, as Cypher (and the compiled SQL) has it: NOT null is null.
        Expr::Not(a) => match eval(a, env, params)? {
            Value::Null => Value::Null,
            v => json!(!truthy(&v)),
        },
        Expr::IsNull(a, want) => json!(eval(a, env, params)?.is_null() == *want),
        // `n:Label` on a bound node: the node's type (from its id, as the read
        // path takes it) must be each label's type or one of its subtypes. A
        // row holds no catalog, so this asks it. Before, this was an error
        // that eval_or_null turned into null: `RETURN n:Z` after a write was
        // null and `WITH n WHERE n:Z` dropped every row.
        Expr::HasLabel(a, labels) => match eval(a, env, params)? {
            Value::Null => Value::Null,
            v => match v.get("_id").and_then(Value::as_i64) {
                Some(id) => json!(has_labels(id, labels)?),
                None => return Err(format!("{TYPE_ERROR}: label predicate on {}", kind(&v))),
            },
        },
        Expr::PatternPred(..) => return Err("pattern predicate is not constant-foldable".into()),
        // Both need the graph, and this evaluator has only the row it was given.
        Expr::PatternComp { .. } => {
            return Err("pattern comprehension is not constant-foldable".into())
        }
        Expr::Binary(op, l, r) => {
            let a = eval(l, env, params)?;
            let b = eval(r, env, params)?;
            binary(*op, &a, &b)?
        }
        Expr::Case { operand, whens, else_ } => {
            let subject = match operand {
                Some(o) => Some(eval(o, env, params)?),
                None => None,
            };
            for (cond, val) in whens {
                let hit = match &subject {
                    Some(s) => *s == eval(cond, env, params)?,
                    None => truthy(&eval(cond, env, params)?),
                };
                if hit {
                    return eval(val, env, params);
                }
            }
            match else_ {
                Some(e) => eval(e, env, params)?,
                None => Value::Null,
            }
        }
        Expr::Func { name, args, .. }
            if args.len() == 1
                && (name.eq_ignore_ascii_case("nodes") || name.eq_ignore_ascii_case("relationships"))
                && matches!(&args[0], Expr::Var(v) if env.get(v).is_some_and(is_carried_path)) =>
        {
            let Expr::Var(v) = &args[0] else { unreachable!() };
            path_elements(&env[v], name.eq_ignore_ascii_case("relationships"))
        }
        // Of anything else but null, an error, as on the read path (D48: the
        // value came back, or null).
        Expr::Func { name, args, .. }
            if args.len() == 1 && (name.eq_ignore_ascii_case("nodes") || name.eq_ignore_ascii_case("relationships")) =>
        {
            match eval(&args[0], env, params)? {
                Value::Null => Value::Null,
                v => return Err(format!("{TYPE_ERROR}: {}() takes a path, not {}", name.to_ascii_lowercase(), kind(&v))),
            }
        }
        Expr::Func { name, args, .. } => {
            let a: Vec<Value> =
                args.iter().map(|x| eval(x, env, params)).collect::<Result<_, _>>()?;
            func(name, &a)?
        }
        // The write path evaluates over already-bound rows, so a list
        // comprehension here has a real list in hand and can just be folded.
        Expr::ListComp { var, source, filter, project } => {
            let src = eval(source, env, params)?;
            let Value::Array(items) = src else { return Ok(Value::Array(vec![])) };
            // The binder is scoped to the comprehension, and `eval` reads a
            // shared environment, so bind it in a copy rather than reaching
            // into the caller's row.
            let mut local = env.clone();
            let mut out = Vec::new();
            for item in items {
                local.insert(var.clone(), item.clone());
                let keep = match filter {
                    Some(f) => truthy(&eval(f, &local, params)?),
                    None => true,
                };
                if keep {
                    out.push(match project {
                        Some(p) => eval(p, &local, params)?,
                        None => item,
                    });
                }
            }
            Value::Array(out)
        }
        Expr::ListPred { kind, var, source, filter } => {
            let src = eval(source, env, params)?;
            let items = match src {
                Value::Array(xs) => xs,
                _ => vec![],
            };
            let mut local = env.clone();
            let mut hits = 0usize;
            let total = items.len();
            for item in items {
                local.insert(var.clone(), item);
                if truthy(&eval(filter, &local, params)?) {
                    hits += 1;
                }
            }
            json!(match kind {
                ListPredKind::Any => hits > 0,
                ListPredKind::None => hits == 0,
                ListPredKind::Single => hits == 1,
                ListPredKind::All => hits == total,
            })
        }
        Expr::MapProjection { var, items } => {
            let subject = env.get(var).cloned().unwrap_or(Value::Null);
            let mut out = Map::new();
            for item in items {
                match item {
                    MapProjItem::All => {
                        if let Value::Object(o) = &subject {
                            for (k, v) in o {
                                // The identity fields are ours, not the user's
                                // properties — `.*` must not hand them back.
                                if !is_identity(&subject, k) {
                                    out.insert(k.clone(), v.clone());
                                }
                            }
                        }
                    }
                    MapProjItem::Prop(p) => {
                        out.insert(p.clone(), subject.get(p).cloned().unwrap_or(Value::Null));
                    }
                    MapProjItem::Entry(k, e) => {
                        out.insert(k.clone(), eval(e, env, params)?);
                    }
                }
            }
            Value::Object(out)
        }
        Expr::Star => Value::Null,
    })
}

/// `eval` as the write path's clauses use it: a type error stays an error
/// (the caller raises it, as the read path does), any other failure — a
/// function this evaluator lacks, a label test — is null, as it always was.
pub fn eval_or_null(e: &Expr, env: &Env, params: &Value) -> Result<Value, String> {
    match eval(e, env, params) {
        Ok(v) => Ok(v),
        Err(m) if m.starts_with(TYPE_ERROR) || m.starts_with(INT_OVERFLOW) => Err(m),
        Err(_) => Ok(Value::Null),
    }
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// The prefix of every type error the evaluator raises. The read path raises
/// the same text (through a failing cast, D34); the write path's callers turn
/// an error with this prefix into an SQL error instead of a null (D38).
pub const TYPE_ERROR: &str = "Cypher type error";

/// The prefix of an integer overflow (D45): SQLSTATE 22003 on both paths.
/// The read path's typed SQL computes with PostgreSQL's own int8 operators,
/// whose error names the operation but not the operands, so neither path
/// names them: the same query fails with the same message either way.
pub const INT_OVERFLOW: &str = "Cypher integer overflow";

/// The message of an integer overflow in `what` (`+`, `unary -`, `abs()`,
/// `toInteger()`, `sum()`); see `value_fn::overflow_net` for the read path.
pub fn int_overflow(what: &str) -> String {
    format!("{INT_OVERFLOW} in {what}")
}

/// A value's type under the names `jsonb_typeof` gives — the names the read
/// path's error messages use.
fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `v.p`: a key of a map, node or relationship (all objects here); of null,
/// null; of anything else a type error (D48).
fn prop_of(v: Value, p: &str) -> Result<Value, String> {
    match v {
        Value::Object(mut o) => Ok(o.remove(p).unwrap_or(Value::Null)),
        Value::Null => Ok(Value::Null),
        other => Err(prop_type_error(p, kind(&other))),
    }
}

/// `x.p` on a value that has no properties (D48). The read path writes the
/// same text in SQL (`compile.rs`, `prop_of_value`).
pub fn prop_type_error(p: &str, kind: &str) -> String {
    format!("{TYPE_ERROR}: cannot read property '{p}' of a value of type {kind} (expected a map, node or relationship)")
}

fn type_error(op: BinOp, a: &Value, b: &Value) -> String {
    let sym = match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
        _ => "^",
    };
    format!("{TYPE_ERROR}: cannot apply {sym} to {} and {}", kind(a), kind(b))
}

/// Integer arithmetic for two integers, as Cypher does it (D36): `n.c + 1`
/// read back by `RETURN` is 2, not 2.0, and a SET of it keeps an `int8`
/// column `int8` — a float here promoted the column to `float8`. Division
/// truncates. None when an operand is not a 64-bit integer (a JSON number
/// past i64 is no Cypher integer: the float arithmetic below takes it, on
/// the read path too). Overflow is an error (D45; it was a float, silently
/// rounded: 9223372036854775807 + 1 gave 9223372036854776000).
fn int_arith(op: BinOp, a: &Value, b: &Value) -> Option<Result<Value, String>> {
    use BinOp::*;
    let (Value::Number(x), Value::Number(y)) = (a, b) else { return None };
    let (x, y) = (x.as_i64()?, y.as_i64()?);
    let r = match op {
        Add => x.checked_add(y),
        Sub => x.checked_sub(y),
        Mul => x.checked_mul(y),
        Div | Mod if y == 0 => return Some(Ok(Value::Null)),
        Div => x.checked_div(y),
        // i64::MIN % -1 is 0; only the division overflows.
        Mod => Some(x.checked_rem(y).unwrap_or(0)),
        _ => return None,
    };
    let sym = match op {
        Add => "+",
        Sub => "-",
        Mul => "*",
        _ => "/",
    };
    Some(r.map(|i| json!(i)).ok_or_else(|| int_overflow(sym)))
}

/// How a value reads inside a string concatenation: a string as itself, a
/// number or boolean as its literal (`'a' + 1.0` is "a1.0", `'a' + true` is
/// "atrue", as in Neo4j).
fn concat_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) if n.is_f64() => n.as_f64().map(float_str),
        Value::Number(_) | Value::Bool(_) => Some(v.to_string()),
        _ => None,
    }
}

/// `a op b` with Cypher's value semantics (D38) — the same answers as the
/// read path's compiled SQL:
/// * arithmetic on null is null — also `[1] + null`;
/// * numbers: integers stay integers (`/` truncates), anything with a float
///   is a float, `^` is always a float; division or modulo by zero is null;
/// * `+` also appends to and concatenates lists, and concatenates a string
///   with a string, number or boolean;
/// * every other pairing is a type error (`1 + true` was "1true");
/// * comparisons with null are null, values of different types are unequal
///   and do not order (null), numbers compare by value (`1 = 1.0`).
fn binary(op: BinOp, a: &Value, b: &Value) -> Result<Value, String> {
    use BinOp::*;
    if matches!(op, Add | Sub | Mul | Div | Mod | Pow) {
        if a.is_null() || b.is_null() {
            // Arithmetic on null is null. `n.c + 1` with c unset used to give
            // the string "1" (D36).
            return Ok(Value::Null);
        }
        if let (Value::Number(x), Value::Number(y)) = (a, b) {
            if op != Pow {
                if let Some(v) = int_arith(op, a, b) {
                    return v;
                }
            }
            let (x, y) = (x.as_f64().unwrap_or(f64::NAN), y.as_f64().unwrap_or(f64::NAN));
            return Ok(match op {
                Add => json!(x + y),
                Sub => json!(x - y),
                Mul => json!(x * y),
                Div | Mod if y == 0.0 => Value::Null,
                Div => json!(x / y),
                Mod => json!(x % y),
                _ => json!(x.powf(y)),
            });
        }
        if op == Add {
            match (a, b) {
                (Value::Array(x), Value::Array(y)) => {
                    return Ok(Value::Array(x.iter().chain(y).cloned().collect()))
                }
                (Value::Array(x), y) => return Ok(Value::Array(x.iter().chain([y]).cloned().collect())),
                (x, Value::Array(y)) => {
                    return Ok(Value::Array([x].into_iter().chain(y).cloned().collect()))
                }
                _ => {}
            }
            if a.is_string() || b.is_string() {
                if let (Some(x), Some(y)) = (concat_text(a), concat_text(b)) {
                    return Ok(json!(x + &y));
                }
            }
        }
        return Err(type_error(op, a, b));
    }
    Ok(match op {
        Eq | Ne => match cypher_eq(a, b) {
            Some(t) => json!(t == (op == Eq)),
            None => Value::Null,
        },
        Lt | Le | Gt | Ge => match cypher_cmp(a, b) {
            Some(o) => json!(match op {
                Lt => o.is_lt(),
                Le => o.is_le(),
                Gt => o.is_gt(),
                _ => o.is_ge(),
            }),
            None => Value::Null,
        },
        // Three-valued: false AND null is false, true AND null is null.
        And | Or | Xor => {
            let (x, y) = (bool_of(a), bool_of(b));
            match op {
                And if x == Some(false) || y == Some(false) => json!(false),
                Or if x == Some(true) || y == Some(true) => json!(true),
                _ => match (x, y) {
                    (Some(x), Some(y)) => json!(match op {
                        And => x && y,
                        Or => x || y,
                        _ => x != y,
                    }),
                    _ => Value::Null,
                },
            }
        }
        Concat => json!(format!("{}{}", as_str(a), as_str(b))),
        StartsWith => json!(as_str(a).starts_with(&as_str(b))),
        EndsWith => json!(as_str(a).ends_with(&as_str(b))),
        Contains => json!(as_str(a).contains(&as_str(b))),
        Regex => json!(false),
        In => match b {
            Value::Array(xs) => json!(xs.contains(a)),
            _ => json!(false),
        },
        Add | Sub | Mul | Div | Mod | Pow => unreachable!("handled above"),
    })
}

fn bool_of(v: &Value) -> Option<bool> {
    match v {
        Value::Null => None,
        other => Some(truthy(other)),
    }
}

/// Cypher equality: None when it is null (an operand is null, or a list or
/// map holds a null where the other does not decide it). Numbers compare by
/// value, so `1 = 1.0`; values of different types are unequal.
pub fn cypher_eq(a: &Value, b: &Value) -> Option<bool> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Number(x), Value::Number(y)) => Some(match (x.as_i64(), y.as_i64()) {
            (Some(i), Some(j)) => i == j,
            _ => x.as_f64() == y.as_f64(),
        }),
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                return Some(false);
            }
            let mut unknown = false;
            for (p, q) in x.iter().zip(y) {
                match cypher_eq(p, q) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            if unknown { None } else { Some(true) }
        }
        (Value::Object(x), Value::Object(y)) => {
            if x.len() != y.len() || x.keys().any(|k| !y.contains_key(k)) {
                return Some(false);
            }
            let mut unknown = false;
            for (k, p) in x {
                match cypher_eq(p, &y[k]) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            if unknown { None } else { Some(true) }
        }
        _ => Some(a == b),
    }
}

/// Cypher comparison (`<` and friends): numbers with numbers, strings with
/// strings, booleans with booleans (false < true). Anything else — another
/// pairing, a null, a list or a map — does not compare: None, which is null.
pub fn cypher_cmp(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(i), Some(j)) => Some(i.cmp(&j)),
            _ => x.as_f64()?.partial_cmp(&y.as_f64()?),
        },
        (Value::String(x), Value::String(y)) => Some(x.as_str().cmp(y.as_str())),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

/// Cypher's orderability, for ORDER BY and min/max over mixed values: maps
/// (and nodes, relationships) before lists before strings before booleans
/// before numbers, null last. Within a kind, by value; lists element by
/// element.
pub fn order_cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Object(_) => 0,
            Value::Array(_) => 1,
            Value::String(_) => 2,
            Value::Bool(_) => 3,
            Value::Number(_) => 4,
            Value::Null => 5,
        }
    }
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            for (p, q) in x.iter().zip(y) {
                let o = order_cmp(p, q);
                if o != Ordering::Equal {
                    return o;
                }
            }
            x.len().cmp(&y.len())
        }
        (Value::Object(_), Value::Object(_)) => a.to_string().cmp(&b.to_string()),
        _ => match rank(a).cmp(&rank(b)) {
            Ordering::Equal => cypher_cmp(a, b).unwrap_or(Ordering::Equal),
            o => o,
        },
    }
}

/// The key order jsonb keeps an object in — shorter keys first, then by
/// bytes — so `keys()` lists them in the same order on both paths (D38).
fn jsonb_key_order(a: &&String, b: &&String) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| a.as_bytes().cmp(b.as_bytes()))
}

/// A float as text, as it prints in a result and as the read path writes it
/// (the jsonb numeric's text): its shortest digits, no exponent, a fraction
/// always — 2.0, 0.00000015, 100000000000000000.0 (D45: serde wrote 1e17,
/// 1.5e-7).
pub fn float_str(f: f64) -> String {
    if f == 0.0 {
        // jsonb's numeric has no negative zero: -0.0 prints 0.0.
        return "0.0".into();
    }
    let s = f.to_string();
    if s.contains('.') || !f.is_finite() {
        s
    } else {
        s + ".0"
    }
}

fn as_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => n.as_f64().map(float_str).unwrap_or_default(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Transaction time as ISO-8601, read from PostgreSQL rather than the wall
/// clock so a write clause and the surrounding SQL agree on "now".
fn now_iso() -> String {
    // Neo4j 의 datetime() 은 ISO 8601 이고, 읽기 경로도 그렇게 낸다.
    // `now()::text` 는 `2026-08-31 06:09:44+00` 처럼 공백 구분이라
    // 같은 함수가 쓰기냐 읽기냐에 따라 다른 형식을 내게 된다.
    crate::spiu::one::<String>("SELECT to_jsonb(now()) #>> '{}'", &[])
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn now_epoch() -> i64 {
    crate::spiu::one::<i64>("SELECT extract(epoch from now())::int8", &[])
        .ok()
        .flatten()
        .unwrap_or(0)
}

fn random_uuid() -> String {
    crate::spiu::one::<String>("SELECT gen_random_uuid()::text", &[])
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Is `k` one of the identity fields of an entity value (not a plain map)?
/// The same four names the read path takes off (D38).
thread_local! {
    /// (node type, sorted labels) -> answer, for the statement being run;
    /// emptied by `clear_label_cache` when a statement starts.
    static LABEL_CACHE: std::cell::RefCell<std::collections::HashMap<(i32, Vec<String>), bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

thread_local! {
    /// node type -> its labels() list, for the statement being run; emptied
    /// with LABEL_CACHE.
    static LABELS_OF: std::cell::RefCell<std::collections::HashMap<i32, Value>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// labels() of the node `id`: its type and supertypes, in the order and form
/// the read path writes (og_supertypes, og_type_name).
fn node_labels(id: i64) -> Result<Value, String> {
    let tid = ((id >> 36) & 262143) as i32;
    if let Some(v) = LABELS_OF.with(|c| c.borrow().get(&tid).cloned()) {
        return Ok(v);
    }
    let v = crate::spiu::one::<pgrx::JsonB>(
        "SELECT to_jsonb(ARRAY(SELECT og_type_name(t) FROM unnest(og_supertypes($1)) AS t))",
        &[tid.into()],
    )
    .map_err(|e| format!("labels() failed: {e}"))?
    .map(|j| j.0)
    .unwrap_or(Value::Null);
    LABELS_OF.with(|c| c.borrow_mut().insert(tid, v.clone()));
    Ok(v)
}

/// Forget the label answers of the last statement.
pub fn clear_label_cache() {
    LABEL_CACHE.with(|c| c.borrow_mut().clear());
    LABELS_OF.with(|c| c.borrow_mut().clear());
}

/// Whether the node `id` carries every label in `labels` (its type is each
/// label's type or a subtype of it), in the node's own graph. One catalog
/// query per (type, labels) per statement.
pub(crate) fn has_labels(id: i64, labels: &[String]) -> Result<bool, String> {
    let tid = ((id >> 36) & 262143) as i32;
    let mut want: Vec<String> = labels.to_vec();
    want.sort();
    want.dedup();
    let key = (tid, want);
    if let Some(b) = LABEL_CACHE.with(|c| c.borrow().get(&key).copied()) {
        return Ok(b);
    }
    let (tid, want) = key;
    let n = want.len() as i64;
    let b = crate::spiu::one::<bool>(
        "SELECT COALESCE(bool_and($1 = ANY(og_subtypes(t.type_id))), false)
                AND count(DISTINCT t.name) = $3
           FROM og_catalog.type s
           JOIN og_catalog.type t ON t.graph_id = s.graph_id AND t.name = ANY($2)
          WHERE s.type_id = $1",
        &[tid.into(), want.clone().into(), n.into()],
    )
    .map(|b| b.unwrap_or(false))
    .map_err(|e| format!("label predicate failed: {e}"))?;
    LABEL_CACHE.with(|c| c.borrow_mut().insert((tid, want), b));
    Ok(b)
}

/// A path variable's binding on the write path: its relationships (the
/// path's value) and its node ids, as the read part's SQL carries them
/// (`Compiler::path_carried_sql`, D47).
pub fn is_carried_path(v: &Value) -> bool {
    matches!(v, Value::Object(m) if m.len() == 2 && m.contains_key("_og_rels") && m.contains_key("_og_nodes"))
}

/// A list of carried paths: what a `WITH` makes of `collect(p)`, so that
/// `UNWIND` of it gives paths that still have their nodes (D48).
pub fn is_carried_path_list(xs: &[Value]) -> bool {
    !xs.is_empty() && xs.iter().all(is_carried_path)
}

/// `nodes(p)` / `relationships(p)` of a carried path: each element as the
/// read path gives it, read as the calling role (`element_value`).
fn path_elements(p: &Value, rels: bool) -> Value {
    let key = if rels { "_og_rels" } else { "_og_nodes" };
    let Value::Array(xs) = &p[key] else { return Value::Null };
    Value::Array(
        xs.iter()
            .map(|x| match x.as_i64() {
                Some(id) => super::node_read::element_value(id, crate::id::id_type(id), rels).unwrap_or(Value::Null),
                // A virtual relationship's value is already the relationship.
                None => x.clone(),
            })
            .collect(),
    )
}

fn is_identity(v: &Value, k: &str) -> bool {
    matches!(k, "_id" | "_type" | "_src" | "_dst") && v.get("_id").is_some()
}

/// `toInteger(v)`: an integer as itself (through f64 it lost digits past
/// 2^53), a float or a numeric string truncated toward zero; null for what
/// is no number. A value outside the 64-bit range is an overflow (D45: it
/// was clamped to i64::MAX).
fn to_integer(v: &Value) -> Result<Value, String> {
    if let Some(i) = v.as_i64() {
        return Ok(json!(i));
    }
    // A boolean is 1 or 0 and a list, a map, a node a type error, as in
    // Neo4j (D47: null here, an SQL error on the read path).
    match v {
        Value::Bool(b) => return Ok(json!(*b as i64)),
        Value::Array(_) | Value::Object(_) => return Err(num_fn_error("toInteger()", v)),
        _ => {}
    }
    if let Value::String(s) = v {
        if let Ok(i) = s.trim().parse::<i64>() {
            return Ok(json!(i));
        }
    }
    let Some(f) = num(v).filter(|f| !f.is_nan()) else { return Ok(Value::Null) };
    let t = f.trunc();
    // [-2^63, 2^63): both bounds are exact doubles.
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&t) {
        return Err(int_overflow("toInteger()"));
    }
    Ok(json!(t as i64))
}

/// The type error of a numeric function given what it does not take (D47):
/// the same words on the read path (`og__arith`).
pub fn num_fn_error(f: &str, v: &Value) -> String {
    format!("{TYPE_ERROR}: cannot apply {f} to {}", kind(v))
}

/// The argument of `abs`, `ceil`, `floor`, `round`, `sqrt`, `sign`: a
/// number, or null for null. Anything else — a numeric string included — is
/// a type error, as in Neo4j (D47: a string was read as a number here and was
/// null or an SQL error on the read path).
fn number_arg(f: &str, v: &Value) -> Result<Option<f64>, String> {
    match v {
        Value::Null => Ok(None),
        Value::Number(n) => Ok(n.as_f64()),
        _ => Err(num_fn_error(f, v)),
    }
}

/// `toFloat(v)`: a number as a float, a string parsed (null when it is no
/// number); a float with no real value — `'1e400'`, `'NaN'` — is null, as
/// every float result is (D45). A boolean, list, map or node is a type
/// error, as in Neo4j (D47).
fn to_float(v: &Value) -> Result<Value, String> {
    match v {
        Value::Null => Ok(Value::Null),
        Value::Number(n) => Ok(n.as_f64().map(|f| json!(f)).unwrap_or(Value::Null)),
        Value::String(s) => Ok(s.trim().parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| json!(f)).unwrap_or(Value::Null)),
        _ => Err(num_fn_error("toFloat()", v)),
    }
}

fn func(name: &str, a: &[Value]) -> Result<Value, String> {
    Ok(match name.to_ascii_lowercase().as_str() {
        "toupper" | "upper" => json!(as_str(&a[0]).to_uppercase()),
        "tolower" | "lower" => json!(as_str(&a[0]).to_lowercase()),
        "trim" => json!(as_str(&a[0]).trim()),
        "tostring" => json!(as_str(&a[0])),
        "tointeger" => to_integer(&a[0])?,
        "tofloat" => to_float(&a[0])?,
        "coalesce" => a.iter().find(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
        "size" | "length" => match &a[0] {
            Value::Array(xs) => json!(xs.len()),
            Value::String(s) => json!(s.chars().count()),
            _ => Value::Null,
        },
        // An integer's is an integer, as the read path's abs(int8) (E45).
        "abs" => match a[0].as_i64() {
            Some(i) if !a[0].is_f64() => json!(i.checked_abs().ok_or_else(|| int_overflow("abs()"))?),
            _ => number_arg("abs()", &a[0])?.map(|f| json!(f.abs())).unwrap_or(Value::Null),
        },
        // Floats, as on the read path; round halves away from zero there too
        // (numeric round) (E45: these were null after a write clause).
        "round" => number_arg("round()", &a[0])?.map(|f| json!(f.round())).unwrap_or(Value::Null),
        "ceil" => number_arg("ceil()", &a[0])?.map(|f| json!(f.ceil())).unwrap_or(Value::Null),
        "floor" => number_arg("floor()", &a[0])?.map(|f| json!(f.floor())).unwrap_or(Value::Null),
        "sqrt" => number_arg("sqrt()", &a[0])?.filter(|f| *f >= 0.0).map(|f| json!(f.sqrt())).unwrap_or(Value::Null),
        // An integer, -1, 0 or 1, as in Neo4j (D47: unknown here and on the
        // read path).
        "sign" => number_arg("sign()", &a[0])?
            .map(|f| json!(if f > 0.0 { 1 } else if f < 0.0 { -1 } else { 0 }))
            .unwrap_or(Value::Null),
        // `xs[i]` (negative from the end) and `m[k]`, `head`, `last`: what the
        // read path answers, so a RETURN after a write can use them (D38).
        "element_at" => match (&a[0], a.get(1)) {
            (Value::Array(xs), Some(Value::Number(i))) => i
                .as_i64()
                .and_then(|i| usize::try_from(if i < 0 { xs.len() as i64 + i } else { i }).ok())
                .and_then(|i| xs.get(i).cloned())
                .unwrap_or(Value::Null),
            (Value::Object(m), Some(Value::String(k))) => m.get(k).cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        },
        "head" => a[0].get(0).cloned().unwrap_or(Value::Null),
        "last" => match &a[0] {
            Value::Array(xs) => xs.last().cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        },
        "id" => a[0].get("_id").cloned().unwrap_or(Value::Null),
        "elementid" => a[0]
            .get("_id")
            .map(|v| json!(v.to_string()))
            .unwrap_or(Value::Null),
        "type" => a[0].get("_type").cloned().unwrap_or(Value::Null),
        // Cypher's labels() is a list. On the write path the bound row carries
        // only the concrete type name, so the list is that one name — enough for
        // `x IN labels(n)` inside ON MATCH SET, which is where this is reached.
        // Cypher's labels() is a list: the node's type and every supertype,
        // as the read path gives it (before, only the concrete type: a Dog
        // under Animal was ["Dog"] here and ["Animal", "Dog"] when read).
        "labels" => match (a[0].get("_id").and_then(Value::as_i64), a[0].get("_src")) {
            (Some(id), None) => node_labels(id)?,
            _ => match a[0].get("_type") {
                Some(t) => json!([t]),
                None => Value::Null,
            },
        },
        // The property names, not the identity fields (D38: `_id`, `_type`
        // were listed), in the order the read path lists them.
        "keys" => match &a[0] {
            Value::Object(o) => {
                let mut ks: Vec<&String> = o.keys().filter(|k| !is_identity(&a[0], k)).collect();
                ks.sort_by(jsonb_key_order);
                json!(ks)
            }
            _ => Value::Null,
        },
        // A node or relationship carries our identity fields (`_id`, `_type`,
        // `_src`, …) beside its properties, as the read path's properties()
        // leaves them out (D36: `SET … RETURN properties(n)` was null).
        "properties" => match &a[0] {
            Value::Object(o) => Value::Object(
                o.iter().filter(|(k, _)| !is_identity(&a[0], k)).map(|(k, v)| (k.clone(), v.clone())).collect(),
            ),
            _ => Value::Null,
        },
        // `SET n.created_at = datetime()` is the single most common write-clause
        // function there is. Returning null here — which is what happened before
        // — loses the value silently, which is worse than refusing it.
        "timestamp" => json!(now_epoch()),
        // 쓰기 절의 SET 값은 SQL 로 컴파일되지 않고 여기서 평가된다.
        // 없으면 `ON CREATE SET n.id = randomUUID()` 가 조용히 null 이 된다.
        "randomuuid" => json!(random_uuid()),
        // With an argument the value is that instant, not now — `CREATE (:T {at: datetime('…')})`
        // used to store the time of the write.
        "datetime" | "date" | "localdatetime" if !a.is_empty() => {
            let Some(text) = a[0].as_str() else {
                return Err(format!("{name}() in a write clause takes a string, e.g. {name}('2026-11-10')"));
            };
            let lname = name.to_ascii_lowercase();
            let cast = match lname.as_str() { "date" => "date", "localdatetime" => "timestamp", _ => "timestamptz" };
            crate::spiu::one::<String>(&format!("SELECT to_jsonb(($1)::{cast}) #>> '{{}}'"), &[text.into()])
                .map_err(|e| format!("{name}('{text}'): {e}"))?
                .map(Value::String)
                .unwrap_or(Value::Null)
        }
        "datetime" => json!(now_iso()),
        "date" => json!(now_iso().get(..10).unwrap_or_default()),
        other => return Err(format!("function '{other}' is not available in a write clause")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(op: BinOp, x: Value, y: Value) -> Value {
        binary(op, &x, &y).unwrap()
    }

    #[test]
    fn integer_arithmetic_stays_integer() {
        assert_eq!(b(BinOp::Add, json!(1), json!(2)), json!(3));
        assert!(b(BinOp::Add, json!(1), json!(2)).is_i64());
        assert_eq!(b(BinOp::Div, json!(7), json!(2)), json!(3));
        assert_eq!(b(BinOp::Mod, json!(7), json!(4)), json!(3));
        assert_eq!(b(BinOp::Div, json!(7), json!(0)), Value::Null);
        assert_eq!(b(BinOp::Add, json!(1.5), json!(1)), json!(2.5));
        assert_eq!(b(BinOp::Div, json!(7), json!(2.0)), json!(3.5));
        // overflow is an error (D45), not a float
        assert_eq!(binary(BinOp::Add, &json!(i64::MAX), &json!(1)).unwrap_err(), "Cypher integer overflow in +");
        assert_eq!(binary(BinOp::Mul, &json!(i64::MIN), &json!(-1)).unwrap_err(), "Cypher integer overflow in *");
        assert_eq!(binary(BinOp::Div, &json!(i64::MIN), &json!(-1)).unwrap_err(), "Cypher integer overflow in /");
        assert_eq!(b(BinOp::Mod, json!(i64::MIN), json!(-1)), json!(0));
        // past i64 a JSON number is a float
        assert!(b(BinOp::Add, json!(u64::MAX), json!(1)).is_f64());
        // float overflow is null, underflow 0.0
        assert_eq!(b(BinOp::Mul, json!(1e308), json!(10)), Value::Null);
        assert_eq!(b(BinOp::Mul, json!(1e-308), json!(1e-308)).to_string(), "0.0");
    }

    #[test]
    fn property_of_a_non_map_is_a_type_error() {
        let p = |v: Value| prop_of(v, "k");
        assert_eq!(p(json!({"k": 1})), Ok(json!(1)));
        assert_eq!(p(json!({"j": 1})), Ok(Value::Null));
        assert_eq!(p(Value::Null), Ok(Value::Null));
        for v in [json!("s"), json!(1), json!(1.5), json!(true), json!([{"k": 1}])] {
            assert!(p(v).unwrap_err().starts_with(TYPE_ERROR));
        }
        assert_eq!(
            p(json!("s")).unwrap_err(),
            "Cypher type error: cannot read property 'k' of a value of type string (expected a map, node or relationship)"
        );
    }

    #[test]
    fn arithmetic_on_null_is_null() {
        assert_eq!(b(BinOp::Add, Value::Null, json!(1)), Value::Null);
        assert_eq!(b(BinOp::Mul, json!(2), Value::Null), Value::Null);
        assert_eq!(b(BinOp::Add, json!([1]), Value::Null), Value::Null);
        assert_eq!(b(BinOp::Add, json!("a"), json!("b")), json!("ab"));
        assert_eq!(b(BinOp::Add, json!([1]), json!([2])), json!([1, 2]));
    }

    #[test]
    fn value_semantics_d38() {
        // `^` is always a float
        assert!(b(BinOp::Pow, json!(2), json!(3)).is_f64());
        assert_eq!(b(BinOp::Pow, json!(2), json!(3)).to_string(), "8.0");
        // string concatenation takes numbers and booleans
        assert_eq!(b(BinOp::Add, json!("a"), json!(true)), json!("atrue"));
        assert_eq!(b(BinOp::Add, json!(1.0), json!("a")), json!("1.0a"));
        // everything else is a type error
        let e = binary(BinOp::Add, &json!(1), &json!(true)).unwrap_err();
        assert_eq!(e, "Cypher type error: cannot apply + to number and boolean");
        assert!(binary(BinOp::Sub, &json!("a"), &json!(1)).is_err());
        assert!(binary(BinOp::Add, &json!({"k": 1}), &json!("a")).is_err());
        // comparisons
        assert_eq!(b(BinOp::Eq, json!(1), json!(1.0)), json!(true));
        assert_eq!(b(BinOp::Eq, json!(1), json!("1")), json!(false));
        assert_eq!(b(BinOp::Eq, json!(1), Value::Null), Value::Null);
        assert_eq!(b(BinOp::Lt, json!(1), json!("a")), Value::Null);
        assert_eq!(b(BinOp::Lt, json!("10"), json!("9")), json!(true));
        assert_eq!(b(BinOp::Lt, json!(false), json!(true)), json!(true));
        assert_eq!(b(BinOp::And, json!(false), Value::Null), json!(false));
        assert_eq!(b(BinOp::Or, json!(false), Value::Null), Value::Null);
    }

    #[test]
    fn float_text_d45() {
        assert_eq!(float_str(2.0), "2.0");
        assert_eq!(float_str(1e17), "100000000000000000.0");
        assert_eq!(float_str(1.5e-7), "0.00000015");
        assert_eq!(float_str(-0.0), "0.0");
        assert_eq!(b(BinOp::Add, json!("a"), json!(1e17)), json!("a100000000000000000.0"));
    }

    #[test]
    fn to_integer_d45() {
        assert_eq!(to_integer(&json!(2.7)).unwrap(), json!(2));
        assert_eq!(to_integer(&json!(-2.7)).unwrap(), json!(-2));
        assert_eq!(to_integer(&json!("2.7")).unwrap(), json!(2));
        assert_eq!(to_integer(&json!(9007199254740993i64)).unwrap(), json!(9007199254740993i64));
        assert_eq!(to_integer(&json!("x")).unwrap(), Value::Null);
        assert_eq!(to_integer(&json!(1e19)).unwrap_err(), "Cypher integer overflow in toInteger()");
        assert_eq!(to_integer(&json!(-9.3e18)).unwrap_err(), "Cypher integer overflow in toInteger()");
    }

    #[test]
    fn float_arithmetic_e45() {
        // The f64 the read path's float8 computes; abs, round, ceil, floor
        // and sqrt are checked by test 48 (`func` links PostgreSQL symbols
        // this test binary does not have).
        assert_eq!(b(BinOp::Add, json!(0.1), json!(0.2)).to_string(), "0.30000000000000004");
        assert_eq!(b(BinOp::Mod, json!(1), json!(0.1)).to_string(), "0.09999999999999995");
    }
}
