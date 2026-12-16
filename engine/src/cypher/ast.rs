//! Cypher abstract syntax tree — spec 003.

#[derive(Debug, Clone, PartialEq)]
pub enum Dir {
    Out,
    In,
    Both,
}

#[derive(Debug, Clone)]
pub struct NodePat {
    pub var: Option<String>,
    pub labels: Vec<String>,
    pub props: Vec<(String, Expr)>,
}

#[derive(Debug, Clone)]
pub struct RelPat {
    pub var: Option<String>,
    pub types: Vec<String>,
    pub dir: Dir,
    pub props: Vec<(String, Expr)>,
    /// `*min..max` — `None` means a single hop. The upper bound is `None`
    /// when the query wrote none (`*`, `*n..`): the compiler resolves it from
    /// `og.max_var_length` and reports when the walk was cut there.
    pub range: Option<(u32, Option<u32>)>,
}

#[derive(Debug, Clone)]
pub enum PatElem {
    Node(NodePat),
    Rel(RelPat),
}

#[derive(Debug, Clone)]
pub struct Pattern {
    /// Optional path variable: `p = (a)-[r]->(b)`
    pub path_var: Option<String>,
    pub elems: Vec<PatElem>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Lit {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
    Null,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Xor,
    In,
    StartsWith,
    EndsWith,
    Contains,
    Regex,
    Concat,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Lit(Lit),
    Param(String),
    Var(String),
    Prop(Box<Expr>, String),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    IsNull(Box<Expr>, bool),
    /// `n:Label` used as a predicate — `WHERE (n:Aggregate AND …)`.
    /// Distinct from a pattern's label, which constrains the match itself.
    HasLabel(Box<Expr>, Vec<String>),
    /// A pattern used as a predicate — `WHERE NOT (us)-[:IMPLEMENTS]->(:BC)`.
    /// True when at least one match exists, correlated to the enclosing query.
    PatternPred(Box<Pattern>),
    /// `[(r)-[:HAS_EXAMPLE]->(e:EXAMPLE) WHERE p | e.name]` — a pattern
    /// comprehension. Same correlated match as `PatternPred`, but it collects a
    /// projection per match instead of answering yes or no. `project` defaults to
    /// the last node the pattern bound, which is what Cypher does.
    PatternComp { pattern: Box<Pattern>, filter: Option<Box<Expr>>, project: Option<Box<Expr>> },
    Func { name: String, args: Vec<Expr>, distinct: bool },
    List(Vec<Expr>),
    Map(Vec<(String, Expr)>),
    Case { operand: Option<Box<Expr>>, whens: Vec<(Expr, Expr)>, else_: Option<Box<Expr>> },
    /// `[x IN list WHERE pred | projection]` — the `WHERE` and the `|` half are
    /// each optional, so this also covers the plain map form `[x IN list | e]`.
    ListComp {
        var: String,
        source: Box<Expr>,
        filter: Option<Box<Expr>>,
        project: Option<Box<Expr>>,
    },
    /// `any(x IN list WHERE pred)` and its siblings.
    ListPred { kind: ListPredKind, var: String, source: Box<Expr>, filter: Box<Expr> },
    /// Map projection — `n { .name, .age, total: count(x), .* }`.
    MapProjection { var: String, items: Vec<MapProjItem> },
    /// `labels(n)` style pseudo-property used by RETURN projection
    Star,
}

#[derive(Debug, Clone)]
pub enum MapProjItem {
    /// `.name` — that property of the projected element.
    Prop(String),
    /// `.*` — every property it has.
    All,
    /// `key: expr` — a computed entry.
    Entry(String, Expr),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListPredKind {
    Any,
    All,
    None,
    Single,
}

#[derive(Debug, Clone)]
pub struct ReturnItem {
    pub expr: Expr,
    pub alias: Option<String>,
    /// The expression as the query wrote it, for an item without `AS`.
    pub text: Option<String>,
}

impl ReturnItem {
    /// The item's result column name: its alias, else the expression as
    /// written — `RETURN toString(1.0e17)` names its column
    /// `toString(1.0e17)`, as Neo4j does (D47; it was rebuilt from the parsed
    /// expression: `toString(100000000000000000)`, and `expr` for an
    /// operator).
    pub fn name(&self) -> String {
        self.alias.clone().or_else(|| self.text.clone()).unwrap_or_else(|| self.expr.default_alias())
    }
}

#[derive(Debug, Clone)]
pub struct OrderItem {
    pub expr: Expr,
    pub desc: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Projection {
    pub items: Vec<ReturnItem>,
    pub distinct: bool,
    pub order: Vec<OrderItem>,
    pub skip: Option<Expr>,
    pub limit: Option<Expr>,
}

#[derive(Debug, Clone)]
pub enum SetOp {
    /// `SET a.name = expr`
    Prop { var: String, prop: String, value: Expr },
    /// `SET a += {..}` / `SET a = {..}`
    Map { var: String, value: Expr, merge: bool },
    /// `SET a:Label`
    Label { var: String, labels: Vec<String> },
}

#[derive(Debug, Clone)]
pub enum Clause {
    Match { patterns: Vec<Pattern>, optional: bool, where_: Option<Expr> },
    Unwind { expr: Expr, alias: String },
    With { proj: Projection, where_: Option<Expr> },
    Return(Projection),
    Create(Vec<Pattern>),
    Merge { pattern: Pattern, on_create: Vec<SetOp>, on_match: Vec<SetOp> },
    Set(Vec<SetOp>),
    Remove(Vec<SetOp>),
    Delete { exprs: Vec<Expr>, detach: bool },
    /// `CALL ns.proc(args) YIELD a, b AS c` — the Neo4j procedure surface.
    /// Procedures are resolved by their Neo4j name against a fixed registry;
    /// there is no user-defined procedure mechanism (see `compat::procs`).
    Call { name: String, args: Vec<Expr>, yields: Vec<(String, String)> },
    /// Index and constraint DDL. Cypher applications send these at startup, so
    /// accepting them is part of speaking Cypher, not an extra.
    Ddl(Ddl),
}

#[derive(Debug, Clone)]
pub enum Ddl {
    CreateIndex {
        name: Option<String>,
        kind: IndexKind,
        /// `true` for `FOR ()-[r:T]-()`, the relationship form.
        on_relationship: bool,
        label: String,
        props: Vec<String>,
        options: Vec<(String, Expr)>,
        if_not_exists: bool,
    },
    CreateConstraint {
        name: Option<String>,
        label: String,
        props: Vec<String>,
        kind: ConstraintKind,
        if_not_exists: bool,
    },
    Drop { name: String, if_exists: bool, constraint: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexKind {
    /// Plain lookup index — Neo4j's `RANGE`/`TEXT`/`POINT`/default all land here.
    Btree,
    Vector,
    Fulltext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintKind {
    Unique,
    NotNull,
    NodeKey,
}

#[derive(Debug, Clone)]
pub struct Query {
    pub clauses: Vec<Clause>,
    /// `UNION` / `UNION ALL` continuation
    pub union: Option<(bool, Box<Query>)>,
}

impl Expr {
    pub fn is_aggregate(&self) -> bool {
        match self {
            Expr::Func { name, args, .. } => {
                const AGGS: &[&str] =
                    &["count", "sum", "avg", "min", "max", "collect", "stdev", "percentile"];
                AGGS.contains(&name.to_ascii_lowercase().as_str())
                    || args.iter().any(|a| a.is_aggregate())
            }
            Expr::Binary(_, a, b) => a.is_aggregate() || b.is_aggregate(),
            Expr::Not(a) | Expr::Neg(a) | Expr::IsNull(a, _) | Expr::HasLabel(a, _) => a.is_aggregate(),
            Expr::PatternPred(_) => false,
            Expr::PatternComp { .. } => false,
            Expr::List(xs) => xs.iter().any(|x| x.is_aggregate()),
            Expr::Map(kv) => kv.iter().any(|(_, v)| v.is_aggregate()),
            Expr::Case { operand, whens, else_ } => {
                operand.as_ref().is_some_and(|o| o.is_aggregate())
                    || whens.iter().any(|(a, b)| a.is_aggregate() || b.is_aggregate())
                    || else_.as_ref().is_some_and(|e| e.is_aggregate())
            }
            // `[x IN collect(y) WHERE …]`: the aggregate sits inside the list
            // expression, and the projection still has to group.
            Expr::ListComp { source, filter, project, .. } => {
                source.is_aggregate()
                    || filter.as_ref().is_some_and(|f| f.is_aggregate())
                    || project.as_ref().is_some_and(|p| p.is_aggregate())
            }
            Expr::ListPred { source, filter, .. } => source.is_aggregate() || filter.is_aggregate(),
            Expr::MapProjection { items, .. } => items
                .iter()
                .any(|i| matches!(i, MapProjItem::Entry(_, e) if e.is_aggregate())),
            Expr::Prop(b, _) => b.is_aggregate(),
            _ => false,
        }
    }

    /// Best-effort display name for an un-aliased RETURN item, matching
    /// openCypher's column naming.
    pub fn default_alias(&self) -> String {
        match self {
            Expr::Var(v) => v.clone(),
            Expr::Prop(b, p) => match &**b {
                Expr::Var(v) => format!("{v}.{p}"),
                _ => p.clone(),
            },
            Expr::Func { name, args, .. } => {
                let inner =
                    args.iter().map(|a| a.default_alias()).collect::<Vec<_>>().join(", ");
                format!("{name}({inner})")
            }
            Expr::Lit(Lit::Str(s)) => format!("\"{s}\""),
            Expr::Lit(Lit::Int(i)) => i.to_string(),
            Expr::Lit(Lit::Float(f)) => f.to_string(),
            Expr::Lit(Lit::Bool(b)) => b.to_string(),
            Expr::Lit(Lit::Null) => "NULL".into(),
            Expr::Param(p) => format!("${p}"),
            Expr::Star => "*".into(),
            _ => "expr".into(),
        }
    }
}

/// `ORDER BY` after a projection (D47). The sort keys are read in the
/// projection's scope: a projected name means the projected value, also where
/// it has the name of a variable bound before (`RETURN n.name AS n ORDER BY
/// n` sorts on the name). Other variables bound before stay visible, except
/// after DISTINCT or an aggregation, where only what was projected is left —
/// an expression written as one of the items counts as projected (`RETURN
/// DISTINCT n.name ORDER BY n.name`), as in Neo4j.
impl Projection {
    fn order_alias(&self, name: &str) -> Option<&Expr> {
        self.items.iter().find_map(|i| match &i.expr {
            Expr::Star => None,
            e => (i.name() == name).then_some(e),
        })
    }

    /// `e` (an ORDER BY key) with each projected name that stands for another
    /// expression replaced by that expression, so that it can be read against
    /// the variables bound before the projection. `None` when nothing is
    /// replaced.
    pub fn order_inlined(&self, e: &Expr) -> Option<Expr> {
        let mut changed = false;
        let out = map_free_vars(e, &mut Vec::new(), &mut |v| match self.order_alias(v) {
            Some(Expr::Var(w)) if w == v => None,
            Some(x) => {
                changed = true;
                Some(x.clone())
            }
            None => None,
        });
        changed.then_some(out)
    }

    /// The error Neo4j gives for an ORDER BY after DISTINCT or an
    /// aggregation that reads a variable the projection did not keep.
    pub fn check_order_scope(&self) -> Result<(), String> {
        let aggregating = self.items.iter().any(|i| i.expr.is_aggregate());
        if self.order.is_empty()
            || !(self.distinct || aggregating)
            || self.items.iter().any(|i| matches!(i.expr, Expr::Star))
        {
            return Ok(());
        }
        let projected: Vec<String> = self.items.iter().map(|i| format!("{:?}", i.expr)).collect();
        let mut bad: Vec<String> = Vec::new();
        for o in &self.order {
            order_scope_walk(&o.expr, &projected, self, &mut Vec::new(), &mut bad);
        }
        match bad.first() {
            None => Ok(()),
            Some(v) => Err(format!(
                "In a WITH/RETURN with DISTINCT or an aggregation, it is not possible to access \
                 variables declared before the WITH/RETURN: {v}"
            )),
        }
    }
}

fn order_scope_walk(e: &Expr, projected: &[String], proj: &Projection, locals: &mut Vec<String>, bad: &mut Vec<String>) {
    // An aggregate call reads the rows of its group, not one row.
    let agg_call = matches!(e, Expr::Func { name, .. }
        if Expr::Func { name: name.clone(), args: vec![], distinct: false }.is_aggregate());
    if agg_call || projected.contains(&format!("{e:?}")) {
        return;
    }
    match e {
        Expr::Var(v) => {
            if !locals.contains(v) && proj.order_alias(v).is_none() {
                bad.push(v.clone());
            }
        }
        Expr::Prop(b, _) | Expr::Not(b) | Expr::Neg(b) | Expr::IsNull(b, _) | Expr::HasLabel(b, _) => order_scope_walk(b, projected, proj, locals, bad),
        Expr::Binary(_, a, b) => {
            order_scope_walk(a, projected, proj, locals, bad);
            order_scope_walk(b, projected, proj, locals, bad);
        }
        Expr::Func { args, .. } | Expr::List(args) => args.iter().for_each(|a| order_scope_walk(a, projected, proj, locals, bad)),
        Expr::Map(kv) => kv.iter().for_each(|(_, v)| order_scope_walk(v, projected, proj, locals, bad)),
        Expr::Case { operand, whens, else_ } => {
            operand.iter().for_each(|o| order_scope_walk(o, projected, proj, locals, bad));
            whens.iter().for_each(|(a, b)| {
                order_scope_walk(a, projected, proj, locals, bad);
                order_scope_walk(b, projected, proj, locals, bad);
            });
            else_.iter().for_each(|x| order_scope_walk(x, projected, proj, locals, bad));
        }
        Expr::ListComp { var, source, filter, project } => {
            order_scope_walk(source, projected, proj, locals, bad);
            locals.push(var.clone());
            filter.iter().for_each(|f| order_scope_walk(f, projected, proj, locals, bad));
            project.iter().for_each(|p| order_scope_walk(p, projected, proj, locals, bad));
            locals.pop();
        }
        Expr::ListPred { var, source, filter, .. } => {
            order_scope_walk(source, projected, proj, locals, bad);
            locals.push(var.clone());
            order_scope_walk(filter, projected, proj, locals, bad);
            locals.pop();
        }
        Expr::MapProjection { var, items } => {
            if !locals.contains(var) && proj.order_alias(var).is_none() {
                bad.push(var.clone());
            }
            for it in items {
                if let MapProjItem::Entry(_, x) = it {
                    order_scope_walk(x, projected, proj, locals, bad);
                }
            }
        }
        _ => {}
    }
}

/// `e` with each free variable `v` for which `f(v)` gives an expression
/// replaced by it. Variables a list comprehension or predicate binds are not
/// free inside it; patterns are left as they are.
fn map_free_vars(e: &Expr, locals: &mut Vec<String>, f: &mut dyn FnMut(&str) -> Option<Expr>) -> Expr {
    match e {
        Expr::Var(v) if !locals.contains(v) => match f(v) {
            Some(x) => x,
            None => e.clone(),
        },
        Expr::Prop(b, p) => Expr::Prop(Box::new(map_free_vars(b, locals, f)), p.clone()),
        Expr::Binary(op, a, b) => {
            let a = Box::new(map_free_vars(a, locals, f));
            Expr::Binary(*op, a, Box::new(map_free_vars(b, locals, f)))
        }
        Expr::Not(a) => Expr::Not(Box::new(map_free_vars(a, locals, f))),
        Expr::Neg(a) => Expr::Neg(Box::new(map_free_vars(a, locals, f))),
        Expr::IsNull(a, n) => Expr::IsNull(Box::new(map_free_vars(a, locals, f)), *n),
        Expr::HasLabel(a, l) => Expr::HasLabel(Box::new(map_free_vars(a, locals, f)), l.clone()),
        Expr::Func { name, args, distinct } => Expr::Func {
            name: name.clone(),
            args: args.iter().map(|a| map_free_vars(a, locals, f)).collect(),
            distinct: *distinct,
        },
        Expr::List(xs) => Expr::List(xs.iter().map(|a| map_free_vars(a, locals, f)).collect()),
        Expr::Map(kv) => Expr::Map(kv.iter().map(|(k, v)| (k.clone(), map_free_vars(v, locals, f))).collect()),
        Expr::Case { operand, whens, else_ } => Expr::Case {
            operand: operand.as_ref().map(|o| Box::new(map_free_vars(o, locals, f))),
            whens: whens.iter().map(|(a, b)| (map_free_vars(a, locals, f), map_free_vars(b, locals, f))).collect(),
            else_: else_.as_ref().map(|x| Box::new(map_free_vars(x, locals, f))),
        },
        Expr::ListComp { var, source, filter, project } => {
            let source = Box::new(map_free_vars(source, locals, f));
            locals.push(var.clone());
            let filter = filter.as_ref().map(|x| Box::new(map_free_vars(x, locals, f)));
            let project = project.as_ref().map(|x| Box::new(map_free_vars(x, locals, f)));
            locals.pop();
            Expr::ListComp { var: var.clone(), source, filter, project }
        }
        Expr::ListPred { kind, var, source, filter } => {
            let source = Box::new(map_free_vars(source, locals, f));
            locals.push(var.clone());
            let filter = Box::new(map_free_vars(filter, locals, f));
            locals.pop();
            Expr::ListPred { kind: *kind, var: var.clone(), source, filter }
        }
        Expr::MapProjection { var, items } if !locals.contains(var) => {
            // `n {.x}` where `n` is a projected name: only another variable
            // can stand in for it.
            let var = match f(var) {
                Some(Expr::Var(w)) => w,
                _ => var.clone(),
            };
            let items = items
                .iter()
                .map(|it| match it {
                    MapProjItem::Entry(k, x) => MapProjItem::Entry(k.clone(), map_free_vars(x, locals, f)),
                    other => other.clone(),
                })
                .collect();
            Expr::MapProjection { var, items }
        }
        _ => e.clone(),
    }
}
