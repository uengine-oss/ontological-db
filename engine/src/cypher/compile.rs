//! Cypher → SQL compiler — spec 003 FR-010..FR-016.
//!
//! The output is ordinary SQL over ordinary relations. That is the whole point:
//! PostgreSQL's cost-based optimiser gets to choose the join order, the scan
//! methods and the parallelism for the graph pattern, using real statistics on
//! real tables. Apache AGE hides the pattern inside an opaque function pipeline
//! and forfeits all of that.
//!
//! Label predicates are resolved at *compile* time through the interval index
//! (spec 002), so a `MATCH (v:Vehicle)` never pays a per-row hierarchy walk.

use super::ast::*;
use super::views;
use crate::catalog::types;
use std::collections::HashMap;

/// The bound jsonb parameter holding user `$params`.
pub const PARAM: &str = "$1";

/// Is enumerating trails to `max` hops more work than the answer is big?
///
/// Reachability is not free: `og_reach` is a Rust set-returning function, so
/// unlike `og_vlp` it does not inline into the surrounding plan and it pays SPI
/// setup per level — measured at a few tenths of a millisecond. Below the point
/// where trail enumeration explodes, that overhead is the whole query, and
/// rewriting makes it slower. Above it, the same overhead is invisible next to
/// a factor of a thousand.
///
/// The crossover is where the number of walks passes the number of nodes there
/// are to find: `Σ degreeⁱ > |V|`. Both terms come from the planner's own
/// statistics — a catalog lookup, not a scan — so this costs nothing to ask.
/// An unanalysed database has no statistics to answer with, and falls back to
/// depth alone.
fn prefer_reachability(max: u32) -> bool {
    /// Estimated walks past which `og_reach`'s fixed cost is repaid.
    ///
    /// Fitted to measurement rather than derived, and deliberately low. The two
    /// failure modes are not symmetric: enumerating when we should not have
    /// runs out of time or memory — 2.7 s at twenty hops on a lattice, 90 s at
    /// thirty — while reaching when we should not have costs a bounded fraction
    /// of a millisecond. A rule this cheap should err toward the bounded loss.
    const WALKS: f64 = 512.0;
    /// Degree cannot be estimated on an unanalysed table, so depth alone decides.
    const DEEP: u32 = 4;

    let est = crate::spiu::two::<f32, f32>(
        "SELECT (SELECT reltuples FROM pg_class WHERE oid = 'og_data.og_node'::regclass),
                (SELECT reltuples FROM pg_class WHERE oid = 'og_data.og_edge'::regclass)",
        &[],
    );
    let (nodes, edges) = match est {
        Ok((Some(n), Some(e))) if n > 0.0 && e > 0.0 => (n as f64, e as f64),
        _ => return max >= DEEP,
    };
    // Average out-degree over the whole graph. A per-relation-type figure would
    // be sharper, but this decision only has to be right about an order of
    // magnitude, and it must not cost a scan to make.
    let degree = (edges / nodes).max(1.0);

    // An earlier version compared the walk count against |V| instead, on the
    // reasoning that enumeration is affordable while it produces fewer rows
    // than there are nodes to find. That is wrong wherever many walks land on
    // the same node: on a 1000x1000 lattice ten hops is 2,046 walks against a
    // million nodes — "affordable" by that rule — but only 66 nodes are
    // reachable, and enumerating cost 3.83 ms against 0.30 ms. Degree alone
    // cannot see that overlap, so the rule no longer pretends to; it asks only
    // whether enough walks are coming to pay for the switch.
    let mut walks = 0.0f64;
    let mut level = 1.0f64;
    for _ in 0..max {
        level *= degree;
        walks += level;
        if walks > WALKS || !walks.is_finite() {
            return true;
        }
    }
    false
}

/// The most rows an anchor may be expected to have for its hops to be fenced.
///
/// Measured on 50,000 nodes of out-degree 20 (2026-12-10, D26 follow-up),
/// fenced against unfenced, anchors sharing one indexed value: 2 hops win at
/// 5 and 10 anchors and lose 1.6× at 50 (29 vs 18 ms); 3 hops win at 5 (114
/// vs 140 ms), break even at 10 (206 vs 208), lose at 20 (403 vs 328) and 3×
/// at 500 (1.9 s vs 0.6 s).
const FENCE_ANCHOR_ROWS: f64 = 10.0;

/// Graph-wide average out-degree from the planner's statistics (as
/// `prefer_reachability`), None without them.
fn avg_out_degree() -> Option<f64> {
    let est = crate::spiu::two::<f32, f32>(
        "SELECT (SELECT reltuples FROM pg_class WHERE oid = 'og_data.og_node'::regclass),
                (SELECT reltuples FROM pg_class WHERE oid = 'og_data.og_edge'::regclass)",
        &[],
    );
    match est {
        Ok((Some(n), Some(e))) if n > 0.0 && e > 0.0 => Some(((e as f64) / (n as f64)).max(1.0)),
        _ => None,
    }
}

fn fixed_hops(p: &Pattern) -> i32 {
    p.elems.iter().filter(|e| matches!(e, PatElem::Rel(r) if r.range.is_none())).count() as i32
}

/// The most rows a chain of fixed hops may fan out to from one anchor row
/// and still be fenced. Past it the planner's hash join wins: at 160,000
/// rows (4 hops, degree 20) the fenced plan probed the last node per row
/// (172 ms) where the unfenced one hashed it (113 ms).
const FENCE_ROWS: f64 = 20_000.0;

/// Where a pattern's first node is known to be few, recorded without reading
/// anything: the estimate is made only if a pattern with a fenceable chain
/// starts there (`Compiler::fence_chain`).
#[derive(Clone)]
enum AnchorBase {
    /// `id(v) = …` / `id(v) IN …` in the clause's WHERE: one row.
    Id,
    /// Inline properties on a labelled node (`(a:P {k: v})`), per label.
    Labels(Vec<String>, Vec<(String, Expr)>),
    /// Inline properties on a variable already bound to a type.
    Typed(i32, Vec<(String, Expr)>),
}

/// An anchor base and the number of fixed hops from it to the node in
/// question: expected rows = base rows × degree^hops.
#[derive(Clone)]
struct Anchor {
    base: std::rc::Rc<AnchorBase>,
    hops: i32,
}

/// Aggregates whose value does not change when a row is duplicated, provided
/// their argument is spelled `DISTINCT`. `min`/`max` need no such qualifier.
fn blind_expr(e: &Expr) -> bool {
    match e {
        Expr::Func { name, args, distinct } => {
            let n = name.to_ascii_lowercase();
            let ok = match n.as_str() {
                "min" | "max" => true,
                "count" | "collect" => *distinct && !matches!(args.first(), Some(Expr::Star)),
                // sum/avg/stdev and anything user-defined: duplicates move them.
                _ => !e.is_aggregate(),
            };
            ok && args.iter().all(blind_expr)
        }
        Expr::Binary(_, a, b) => blind_expr(a) && blind_expr(b),
        Expr::Not(a) | Expr::Neg(a) | Expr::IsNull(a, _) | Expr::HasLabel(a, _) => blind_expr(a),
        Expr::PatternPred(_) => false,
        Expr::List(xs) => xs.iter().all(blind_expr),
        Expr::Map(kv) => kv.iter().all(|(_, v)| blind_expr(v)),
        _ => !e.is_aggregate(),
    }
}

#[derive(Debug, Clone)]
pub enum Bind {
    Node { alias: String, tid: Option<i32> },
    Rel { alias: Option<String>, tid: Option<i32>, id_expr: String },
    /// A path: its relationships (the path's value, a jsonb array of their
    /// ids) and, for a pattern's path variable, the jsonb array of its node
    /// ids in order (D47). None: a variable-length relationship variable.
    Path { hops_expr: String, nodes_expr: Option<String> },
    Scalar { sql: String },
}

pub struct Compiler {
    pub graph: String,
    pub gid: i32,
    binds: HashMap<String, Bind>,
    from: Vec<String>,
    wheres: Vec<String>,
    ctes: Vec<String>,
    n: usize,
    /// Edge-id expressions of the single hops joined so far in the current
    /// MATCH clause — see `begin_match_clause`.
    rel_ids: Vec<String>,
    /// Emitted for EXPLAIN-style diagnostics and the agent surface (spec 008).
    pub notes: Vec<String>,
    /// Set while an OPTIONAL MATCH is being compiled. See `OptionalScope`.
    optional: Option<OptionalScope>,
    /// True when the query cannot observe how many *paths* reach a node, only
    /// which nodes are reached — see [`Compiler::multiplicity_blind`].
    reachability_only: bool,
    /// The type each node alias was bound to — a virtual relationship joins on
    /// the endpoints' columns, so it has to know whose columns they are.
    alias_tid: HashMap<String, Option<i32>>,
    /// `WITH` columns (by their SQL) that carry a node a pattern of this
    /// statement bound: its `_id` is a node of this graph the role was shown
    /// — see `bind_node`.
    carried_nodes: std::collections::HashSet<String>,
    /// Node storage tables of this graph that have row-level security on,
    /// looked up once per compile. See [`Compiler::visible`].
    rls_nodes: Option<Vec<(i32, String)>>,
    /// `UNWIND $param AS r`: r's SQL (`uw1.v`) and the parameter's SQL. A
    /// property of r matched against a typed column also yields the whole
    /// list as a constant array — see [`Compiler::unwound_list_filter`].
    unwind_params: HashMap<String, (String, String)>,
    /// MERGE lookup slots (D47): parameter name → the literal it stands for
    /// in this row. See [`Compiler::merge_slot`].
    pub merge_slots: HashMap<String, Expr>,
    /// How many slots were compiled as the parameter, and how many as their
    /// literal (the SQL then holds this row's value and is not reusable).
    pub merge_slot_uses: (usize, usize),
    /// `og.max_var_length`, the upper bound of `*` / `*n..` (part of the
    /// plan-cache key, see `cypher::compile_cached`).
    max_var_length: u32,
    /// Whether this database has the helpers that report a walk cut at
    /// `og.max_var_length` (`og__vl_more`, `og__reach`); looked up once.
    have_cut_probe: Option<bool>,
    /// Whether og__trails / og__reach exist; see `have_rls_walkers`.
    have_rls_walkers: Option<bool>,
    /// Unlabelled node patterns read through [`Compiler::unlabelled_union`]:
    /// alias → what the query reads of the node. Filled while the query is
    /// compiled (property reads go through `&self`, hence the cell) and turned
    /// into SQL when the statement is assembled, because the FROM entry is
    /// written before the RETURN that decides which columns it needs.
    unlabelled: std::cell::RefCell<HashMap<String, UnlabelledNeeds>>,
    /// Declared properties per type (`views::view_properties`), read once per
    /// compile: every property read asks for them, and since D33 a comparison
    /// asks several times (two catalog queries each).
    type_props: std::cell::RefCell<HashMap<i32, std::rc::Rc<std::collections::BTreeMap<String, (String, String)>>>>,
    /// This graph's stored node and relationship types, looked up once per
    /// compile, or kept from an earlier one (D48).
    unlabelled_types: Option<std::rc::Rc<Vec<StoredNodeType>>>,
    /// Relationship-id expressions of untyped hops whose two ends this
    /// compile has bound to nodes the role can see (D48): the relationship is
    /// read by id from its type's table without `og_edge`'s check.
    seen_edges: std::collections::HashSet<String>,
    /// The graph's node and relationship types stored in tables here, for
    /// reading elements by id in the statement itself (D48).
    stored_all: Option<std::rc::Rc<Vec<StoredNodeType>>>,
    /// For a path a pattern bound, keyed by its node ids' SQL: how `nodes(p)`
    /// reads its nodes' values (D48), and when the path is null (an
    /// unmatched OPTIONAL MATCH).
    path_value_parts: HashMap<String, (Vec<PathPart>, Option<String>)>,
    /// A variable-length hop's relationship list (`bind_rel_list`) → its
    /// length, which `size(r)` reads without reading the relationships.
    rel_list_sizes: HashMap<String, String>,
    /// Variables the current MATCH's `WHERE` pins to explicit ids
    /// (`id(n) = …`) — see [`Compiler::unlabelled_is_lookup`].
    pinned_vars: Vec<String>,
    /// Set by `compile_pattern` for the node it is binding: read it per id
    /// (`og_node` + `og_node_json`), not through the union.
    unlabelled_lookup: bool,
    /// The schema version to pass `og__node_json` / `og__node_prop`, and
    /// `og__edge_json` / `og__edge_prop` (D45), or None where this database
    /// lacks them; looked up once — see `node_reader`.
    node_reader: std::cell::Cell<Option<(Option<i64>, Option<i64>)>>,
    /// Whether og__arith, og__sum, og__float_json and og__type_error exist
    /// (D44); looked up once — see `value_fns`.
    value_fns: std::cell::Cell<Option<bool>>,
    /// Whether declared floats compute through og__float_op (D45); looked
    /// up once — see `float_fns`.
    float_fns: std::cell::Cell<Option<bool>>,
    /// Node variables bound by a pattern that starts at a known anchor, with
    /// where they come from — see [`Compiler::anchors`].
    anchored_vars: Vec<(String, Vec<Anchor>)>,
    /// Set by `compile_pattern` while it joins the hops of an anchored
    /// pattern: each fixed hop is fenced (`OFFSET 0`), see `join_rel`.
    hop_fence: bool,
    /// Unlabelled nodes read per id through `og_node` (alias → whether that
    /// read checks row-level security). Joined on an id a hop produced, such
    /// a node is always there — see [`Compiler::regroup_optional`].
    id_lookups: HashMap<String, bool>,
    /// Scalar bindings whose type is known at compile time, by their SQL.
    /// `None`: a value a procedure yields as a plain SQL scalar (text, a
    /// number), not jsonb like every other scalar binding (D34). `Some(t)`: a
    /// `WITH` column — jsonb, as every column crossing the horizon is — whose
    /// expression had SQL type `t` (`int8`, `text` or `bool`), so it holds only
    /// values of that type or null (D41).
    sql_typed_scalars: HashMap<String, Option<&'static str>>,
    /// Set by `bind_node` when it put a bound variable's lookup ahead of the
    /// open OPTIONAL clause's joins rather than at the end of `from` (D39).
    rebound_ahead: bool,
    /// This graph's types and their parents, read once per compile when a
    /// type name, `labels()` or a label check needs them — see
    /// [`Compiler::graph_types`]. `Some(None)`: too many to read whole.
    graph_types: std::cell::RefCell<Option<Option<std::rc::Rc<GraphTypes>>>>,
    /// The schema version this compile is under: given by `compile_cached`,
    /// which read it for its cache key, or read when first needed (D45).
    epoch: std::cell::Cell<Option<i64>>,
    /// Set while a projection hands its rows on rather than returning them
    /// (`WITH`, the write path's bindings): a path variable is projected with
    /// its nodes (`path_carried_sql`), and its column is named here (D47).
    carry_paths: bool,
    carried_path_cols: Vec<String>,
    /// Columns a carrying projection filled with `collect(p)` of a path
    /// variable: lists of carried paths (D48).
    carried_path_list_cols: Vec<String>,
    /// A variable bound to such a list: its SQL (the list of the paths'
    /// values) → the column with the carried paths, which `UNWIND` unwinds.
    carried_lists: HashMap<String, String>,
    /// Set just before compiling an expression whose value is used only as
    /// a filter (a WHERE, through its ANDs): there null and false are alike,
    /// so a comparison may take the form an index serves (D48). Read and
    /// cleared by `expr`.
    filter_pos: bool,
}

/// The types of one graph with their parents, as `labeling::graph_hierarchy`
/// reads them: what subtype, supertype and name questions of a compile are
/// answered from instead of a catalog query each (D44). The same answers as
/// `og_subtypes` / `og_supertypes` (ascending type ids) and `og_type_name`.
pub(crate) struct GraphTypes {
    names: HashMap<i32, String>,
    /// Relationship types (kind `r`), ascending.
    rel_types: Vec<i32>,
    parents: HashMap<i32, Vec<i32>>,
    children: HashMap<i32, Vec<i32>>,
    /// `supertypes` answers so far: a type's are its own and its parents'.
    sups: std::cell::RefCell<HashMap<i32, std::rc::Rc<Vec<i32>>>>,
}

impl GraphTypes {
    fn from_rows(rows: Vec<(i32, String, bool, Option<i32>)>) -> Self {
        let mut names = HashMap::new();
        let mut rel_types = Vec::new();
        let mut edges = Vec::new();
        for (t, name, rel, parent) in rows {
            if !names.contains_key(&t) && rel {
                rel_types.push(t);
            }
            names.insert(t, name);
            if let Some(p) = parent {
                edges.push((t, p));
            }
        }
        rel_types.sort_unstable();
        let mut parents: HashMap<i32, Vec<i32>> = HashMap::new();
        let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
        // A parent outside this graph has no labels here, as in `load_dag`.
        for (t, p) in edges.into_iter().filter(|(_, p)| names.contains_key(p)) {
            parents.entry(t).or_default().push(p);
            children.entry(p).or_default().push(t);
        }
        GraphTypes { names, rel_types, parents, children, sups: Default::default() }
    }

    /// `t` and its descendants, ascending; empty for a type not of this graph.
    fn subtypes(&self, t: i32) -> Vec<i32> {
        if !self.names.contains_key(&t) {
            return Vec::new();
        }
        let next = &self.children;
        let mut seen = std::collections::HashSet::from([t]);
        let mut stack = vec![t];
        while let Some(x) = stack.pop() {
            for y in next.get(&x).into_iter().flatten() {
                if seen.insert(*y) {
                    stack.push(*y);
                }
            }
        }
        let mut out: Vec<i32> = seen.into_iter().collect();
        out.sort_unstable();
        out
    }

    fn knows(&self, t: i32) -> bool {
        self.names.contains_key(&t)
    }

    /// `t` and its ancestors, ascending; empty for a type not of this graph.
    fn supertypes(&self, t: i32) -> std::rc::Rc<Vec<i32>> {
        if let Some(s) = self.sups.borrow().get(&t) {
            return s.clone();
        }
        let s = std::rc::Rc::new(if !self.names.contains_key(&t) {
            Vec::new()
        } else {
            let mut v = vec![t];
            for p in self.parents.get(&t).into_iter().flatten() {
                v.extend(self.supertypes(*p).iter().copied());
            }
            v.sort_unstable();
            v.dedup();
            v
        });
        self.sups.borrow_mut().insert(t, s.clone());
        s
    }

    fn is_subtype(&self, sub: i32, sup: i32) -> bool {
        self.supertypes(sub).binary_search(&sup).is_ok()
    }

    /// `labels()` of a node of type `t`: its supertypes' names.
    fn labels(&self, t: i32) -> serde_json::Value {
        serde_json::Value::Array(
            self.supertypes(t)
                .iter()
                .map(|a| serde_json::Value::String(self.names[a].clone()))
                .collect(),
        )
    }
}

/// A graph's types as read under one schema version (D45): kept between
/// compiles, so the type names and labels a compile writes in cost no
/// catalog query while the schema stands still.
struct KeptGraphTypes {
    epoch: i64,
    /// Read in a transaction that changed the graph's schema: good only
    /// while it lasts (the version is a sequence and does not roll back).
    xid: Option<pgrx::pg_sys::TransactionId>,
    g: std::rc::Rc<GraphTypes>,
}

impl KeptGraphTypes {
    fn usable(&self, epoch: i64) -> bool {
        self.epoch == epoch
            && match self.xid {
                None => true,
                Some(x) => unsafe { pgrx::pg_sys::TransactionIdIsCurrentTransactionId(x) },
            }
    }
}

/// A piece of a path's nodes, for `nodes(p)` (D48): a node a pattern bound
/// (its alias), or the nodes a variable-length hop from `start` (an alias)
/// walked to its end.
#[derive(Clone)]
enum PathPart {
    Node(String),
    Walk { start: String, hop: String, rel: RelPat },
}

/// A graph's node and relationship types stored in tables here, as read
/// under one schema version (D48): see [`Compiler::stored_of_kind`].
struct KeptStoredTypes {
    epoch: i64,
    xid: Option<pgrx::pg_sys::TransactionId>,
    v: std::rc::Rc<Vec<StoredNodeType>>,
}

thread_local! {
    /// graph id → its stored types, as [`Compiler::stored_of_kind`] last read them (D48 vpl; the unlabelled list kept by D48 cxl is `KEPT_STORED_TYPES`).
    static KEPT_STORED_ALL: std::cell::RefCell<HashMap<i32, KeptStoredTypes>> =
        std::cell::RefCell::new(HashMap::new());
}

thread_local! {
    /// graph id → its types, as [`Compiler::graph_types`] last read them.
    static KEPT_GRAPH_TYPES: std::cell::RefCell<HashMap<i32, KeptGraphTypes>> =
        std::cell::RefCell::new(HashMap::new());
    /// Graphs found to have more types than [`Compiler::graph_types`] reads
    /// whole. Only picks the path: a stale entry costs speed, never an answer.
    static OVERSIZED_GRAPHS: std::cell::RefCell<std::collections::HashSet<i32>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// A catalog answer about one graph as read under one schema version (D48),
/// kept between compiles as [`KeptGraphTypes`] is.
struct Kept<T> {
    epoch: i64,
    xid: Option<pgrx::pg_sys::TransactionId>,
    v: T,
}

impl<T: Clone> Kept<T> {
    /// The answer kept for `gid` under `epoch`, if any.
    fn get(
        map: &'static std::thread::LocalKey<std::cell::RefCell<HashMap<i32, Kept<T>>>>,
        gid: i32,
        epoch: i64,
    ) -> Option<T> {
        map.with(|k| k.borrow().get(&gid).filter(|e| e.usable(epoch)).map(|e| e.v.clone()))
    }

    /// Keep `v`, read under `epoch`: not while a change of the graph is in
    /// flight, and only for its transaction when read in one that changed
    /// the graph's schema (the version is a sequence and does not roll back).
    fn keep(
        map: &'static std::thread::LocalKey<std::cell::RefCell<HashMap<i32, Kept<T>>>>,
        gid: i32,
        epoch: i64,
        v: T,
    ) {
        if crate::catalog::schema_lock::schema_change_in_flight(gid) {
            return;
        }
        let xid = schema_changed_in_this_transaction(gid).then(|| unsafe { pgrx::pg_sys::GetCurrentTransactionId() });
        map.with(|k| {
            let mut k = k.borrow_mut();
            if k.len() >= 64 {
                k.clear();
            }
            k.insert(gid, Kept { epoch, xid, v });
        });
    }

    fn usable(&self, epoch: i64) -> bool {
        self.epoch == epoch
            && match self.xid {
                None => true,
                Some(x) => unsafe { pgrx::pg_sys::TransactionIdIsCurrentTransactionId(x) },
            }
    }
}

thread_local! {
    /// graph id → its stored types, as [`Compiler::stored_types`] last read them.
    static KEPT_STORED_TYPES: std::cell::RefCell<HashMap<i32, Kept<std::rc::Rc<Vec<StoredNodeType>>>>> =
        std::cell::RefCell::new(HashMap::new());
    /// graph id → [`Compiler::temporal_types`], likewise.
    static KEPT_TEMPORAL: std::cell::RefCell<HashMap<i32, Kept<std::rc::Rc<(Vec<i32>, Vec<i32>)>>>> =
        std::cell::RefCell::new(HashMap::new());
    /// graph id → [`Compiler::rls_node_tables`], likewise.
    static KEPT_RLS_TABLES: std::cell::RefCell<HashMap<i32, Kept<Vec<(i32, String)>>>> =
        std::cell::RefCell::new(HashMap::new());
}

thread_local! {
    /// `Compiler::float_fns` per graph: (schema version, answer).
    static FLOAT_FNS: std::cell::RefCell<std::collections::HashMap<i32, (i64, bool)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Rows of `labeling::graph_hierarchy` a compile reads whole (D44).
const GRAPH_TYPES_MAX: usize = 2048;

/// What a query reads of one unlabelled node binding.
#[derive(Default, Clone)]
struct UnlabelledNeeds {
    /// Property names, in first-use order; the i-th is column `og_p{i}`.
    props: Vec<String>,
    /// The whole node as jsonb (column `og_j`).
    whole: bool,
    /// `labels(n)` (column `og_l`) — a constant per branch.
    labels: bool,
    /// Properties read as a number (`true`, numeric) or a string (`false`,
    /// text) — NULL when the value is anything else; the i-th is column
    /// `og_v{i}` (D41).
    views: Vec<(String, bool)>,
}

/// A node type whose rows live in a table of this database — what `og_node`
/// holds ids of.
#[derive(Clone)]
pub(crate) struct StoredNodeType {
    tid: i32,
    name: String,
    table: String,
    has_ext: bool,
    /// (property name, physical column, column is json/jsonb), declared on
    /// this type and present in its table — exactly what `og_node_json` maps.
    props: Vec<(String, String, bool)>,
    /// Columns of an integer type (`'i'`, always a JSON number) or of text
    /// or varchar (`'s'`, always a JSON string) — what a branch can read a
    /// property at without building its jsonb first (D41) — or a float
    /// (`'f'`, written with its fraction, E45).
    col_kinds: Vec<(String, char)>,
    /// A relationship type (its table `og_data.e_N`, with `src` and `dst`):
    /// listed only by [`stored_types_beside`], for `og__edge_json` (D45).
    edge: bool,
}

/// The joins and predicates of one OPTIONAL MATCH.
///
/// An optional pattern's predicates cannot go in `WHERE`: `A LEFT JOIN B ON
/// true WHERE b.x = a.y` throws away exactly the rows the LEFT JOIN was there
/// to keep, turning OPTIONAL MATCH back into MATCH. They belong in the `ON` of
/// the join that introduced the alias they constrain, so they are collected
/// here and placed when the clause closes.
#[derive(Default)]
struct OptionalScope {
    /// (alias, index into `from`) for each join this clause added, in order.
    joins: Vec<(String, usize)>,
    preds: Vec<String>,
}

pub struct Compiled {
    pub sql: String,
    pub columns: Vec<String>,
}

type CResult<T> = Result<T, String>;

impl Compiler {
    pub fn new(graph: &str) -> Self {
        Compiler {
            graph: graph.to_string(),
            gid: types::graph_id(graph),
            binds: HashMap::new(),
            from: Vec::new(),
            wheres: Vec::new(),
            ctes: Vec::new(),
            n: 0,
            rel_ids: Vec::new(),
            notes: Vec::new(),
            optional: None,
            reachability_only: false,
            alias_tid: HashMap::new(),
            carried_nodes: Default::default(),
            rls_nodes: None,
            unwind_params: HashMap::new(),
            merge_slots: HashMap::new(),
            merge_slot_uses: (0, 0),
            max_var_length: crate::cypher::max_var_length(),
            have_cut_probe: None,
            have_rls_walkers: None,
            unlabelled: std::cell::RefCell::new(HashMap::new()),
            type_props: std::cell::RefCell::new(HashMap::new()),
            unlabelled_types: None,
            stored_all: None,
            path_value_parts: HashMap::new(),
            rel_list_sizes: HashMap::new(),
            seen_edges: Default::default(),
            pinned_vars: Vec::new(),
            unlabelled_lookup: false,
            node_reader: std::cell::Cell::new(None),
            value_fns: std::cell::Cell::new(None),
            float_fns: std::cell::Cell::new(None),
            anchored_vars: Vec::new(),
            hop_fence: false,
            id_lookups: HashMap::new(),
            sql_typed_scalars: Default::default(),
            rebound_ahead: false,
            graph_types: std::cell::RefCell::new(None),
            epoch: std::cell::Cell::new(None),
            carry_paths: false,
            carried_path_cols: Vec::new(),
            carried_path_list_cols: Vec::new(),
            carried_lists: HashMap::new(),
            filter_pos: false,
        }
    }

    /// The extension SQL keeps its version and is only brought up to date by a
    /// migration, so a database installed before the cut report existed has
    /// the new library and none of its SQL helpers. It compiles as before:
    /// the same bound, no report.
    fn have_cut_probe(&mut self) -> bool {
        if let Some(b) = self.have_cut_probe {
            return b;
        }
        let b = pgrx::spi::Spi::get_one::<bool>(
            "SELECT to_regprocedure('og__vl_more(int8,int8[],int4[],\"char\",int4)') IS NOT NULL \
                AND to_regprocedure('og__reach(int8,int4[],\"char\",int4,int4,bool)') IS NOT NULL",
        )
        .ok()
        .flatten()
        .unwrap_or(false);
        self.have_cut_probe = Some(b);
        b
    }

    /// og__trails and og__reach, the walkers that apply row-level security
    /// themselves. Without them (SQL older than the library) a graph with RLS
    /// compiles to the recursive CTE, as before.
    fn have_rls_walkers(&mut self) -> bool {
        if let Some(b) = self.have_rls_walkers {
            return b;
        }
        let b = pgrx::spi::Spi::get_one::<bool>(
            "SELECT to_regprocedure('og__trails(int8,int4[],\"char\",int4,int4,bool)') IS NOT NULL \
                AND to_regprocedure('og__reach(int8,int4[],\"char\",int4,int4,bool)') IS NOT NULL",
        )
        .ok()
        .flatten()
        .unwrap_or(false);
        self.have_rls_walkers = Some(b);
        b
    }

    /// A predicate that is always true and, for a trail of the lateral walk
    /// `w` that stopped at the cap `max`, reports when it could have gone on
    /// (`og__vl_more`). Only trails at the cap pay anything, and after the
    /// first report in a statement only a function call.
    fn cut_probe(w: &str, max: u32, etype_pred: &str, dir_lit: &str) -> String {
        format!(
            "({w}.depth < {max} OR og__vl_more({w}.node, {w}.path, {etype_pred}, {dir_lit}::\"char\", {max}))"
        )
    }

    /// A node read per id (`og_node` row → its type's table) goes through
    /// `og__node_json` / `og__node_prop`, which run a statement prepared once
    /// per backend and type, instead of `og_node_json`, which plans one per
    /// call (D31). They take the schema version this SQL is compiled under, so
    /// a statement written from an older catalog is written again. A database
    /// whose SQL predates them (the extension keeps its version; only a
    /// migration adds them) compiles to `og_node_json` as before.
    /// The run-time value helpers of `value_fn` (D44). A database whose SQL
    /// predates them (only a migration adds them) compiles to the SQL forms,
    /// which give the same answers more slowly — and a type error through a
    /// failing cast. Looked up once per compile, so with the cached plan.
    fn value_fns(&self) -> bool {
        if let Some(b) = self.value_fns.get() {
            return b;
        }
        let b = !cfg!(test)
            && pgrx::spi::Spi::get_one::<bool>(
                "SELECT to_regprocedure('og__arith(jsonb,jsonb,int4)') IS NOT NULL \
                    AND to_regprocedure('og__float_json(float8)') IS NOT NULL \
                    AND to_regprocedure('og__type_error(text)') IS NOT NULL \
                    AND to_regprocedure('og__sum(jsonb,jsonb,int4)') IS NOT NULL \
                    AND to_regprocedure('og__sum(jsonb)') IS NOT NULL",
            )
            .ok()
            .flatten()
            .unwrap_or(false);
        self.value_fns.set(Some(b));
        b
    }

    /// Whether float arithmetic over declared values goes through
    /// og__float_op (D45), whose result is null where PostgreSQL's float8
    /// operators raise an overflow error — the write path's (and the run-time
    /// helpers') answer. Only in a graph without mapped or virtual types
    /// over a foreign source: a source database receives `+ - *` of floats
    /// (and an aggregate over them) as written, and no function of ours.
    /// There, and in a database whose SQL predates the helper (or the D44
    /// ones), the operators stay. A type mapped onto a plain table of this
    /// database (`og_map_table`, `og_map_relation` of a table) sends nothing
    /// anywhere, so it keeps the helper (D48; it raised the overflow error).
    /// A view counts as foreign: it may be over foreign tables.
    /// Kept per backend and graph under the schema version (a mapping bumps
    /// it, so the SQL is written again when one is added): the probe planned
    /// per compile cost 0.06 ms of a 0.18 ms compile.
    fn float_fns(&self) -> bool {
        if let Some(b) = self.float_fns.get() {
            return b;
        }
        // With the D44 helpers only: a database whose SQL predates them gets
        // the old SQL throughout.
        let b = self.value_fns() && {
            let epoch = super::schema_epoch();
            let gid = self.gid;
            match FLOAT_FNS.with(|m| m.borrow().get(&gid).copied()) {
                Some((e, b)) if e == epoch => b,
                _ => {
                    let b = pgrx::spi::Spi::get_one_with_args::<bool>(
                        "SELECT to_regprocedure('og__float_op(float8,float8,int4)') IS NOT NULL \
                            AND NOT EXISTS (SELECT 1 FROM og_catalog.mapping m \
                                              JOIN og_catalog.type t USING (type_id) WHERE t.graph_id = $1 \
                                               AND coalesce((SELECT c.relkind FROM pg_class c \
                                                              WHERE c.oid = to_regclass(m.source_table)), 'f') \
                                                   NOT IN ('r', 'p'))",
                        &[gid.into()],
                    )
                    .ok()
                    .flatten()
                    .unwrap_or(false);
                    FLOAT_FNS.with(|m| m.borrow_mut().insert(gid, (epoch, b)));
                    b
                }
            }
        };
        self.float_fns.set(Some(b));
        b
    }

    /// A float8 as the text it prints as in a result (D45): the C helper's
    /// JSON number where the database has it, the numeric round trip if not.
    fn float_text(&self, f: &str) -> String {
        if self.value_fns() {
            format!("(og__float_json({f}) #>> '{{}}')")
        } else {
            format!("({})::text", float_num(f))
        }
    }

    /// `l op r` of two float8s through og__float_op, or None where the
    /// operators stay (`float_fns`).
    fn float_op(&self, op: BinOp, l: &str, r: &str) -> Option<String> {
        use super::value_fn::*;
        let code = match op {
            BinOp::Add => OP_ADD,
            BinOp::Sub => OP_SUB,
            BinOp::Mul => OP_MUL,
            BinOp::Div => OP_DIV,
            BinOp::Pow => OP_POW,
            _ => return None,
        };
        self.float_fns().then(|| format!("og__float_op({l}, {r}, {code})"))
    }

    fn node_reader(&self) -> Option<i64> {
        self.readers().0
    }

    /// [`Compiler::node_reader`] for `og__edge_json` / `og__edge_prop`
    /// (D45): a database whose functions predate them reads relationships
    /// through `og_edge_json`, as before.
    fn edge_reader(&self) -> Option<i64> {
        self.readers().1
    }

    fn readers(&self) -> (Option<i64>, Option<i64>) {
        if let Some(v) = self.node_reader.get() {
            return v;
        }
        // One query for both pairs: the probe is part of every compile that
        // reads an element per id.
        let (node, edge) = pgrx::spi::Spi::get_two::<bool, bool>(
            "SELECT to_regprocedure('og__node_json(int8,int4,int8)') IS NOT NULL \
                AND to_regprocedure('og__node_prop(int8,int4,text,int8)') IS NOT NULL, \
                    to_regprocedure('og__edge_json(int8,int8)') IS NOT NULL \
                AND to_regprocedure('og__edge_prop(int8,text,int8)') IS NOT NULL",
        )
        .unwrap_or((None, None));
        let epoch = if node.unwrap_or(false) || edge.unwrap_or(false) { Some(self.epoch()) } else { None };
        let v = (epoch.filter(|_| node.unwrap_or(false)), epoch.filter(|_| edge.unwrap_or(false)));
        self.node_reader.set(Some(v));
        v
    }

    /// Node types of this graph whose storage table has row-level security
    /// enabled (`og_enable_rls`), with that table.
    fn rls_node_tables(&mut self) -> Vec<(i32, String)> {
        if let Some(v) = &self.rls_nodes {
            return v.clone();
        }
        let gid = self.gid;
        // Kept between compiles (D48): which tables have row-level security
        // is part of the schema version (og_enable_rls, and the event
        // trigger for a plain ALTER TABLE, advance it). `to_regclass` per
        // type made this 9 ms of every unlabelled compile at 300 types.
        let epoch = self.epoch();
        if let Some(v) = Kept::get(&KEPT_RLS_TABLES, gid, epoch) {
            self.rls_nodes = Some(v.clone());
            return v;
        }
        let v: Vec<(i32, String)> = pgrx::spi::Spi::connect(|client| {
            client
                .select(
                    "SELECT t.type_id, t.storage_table FROM og_catalog.type t \
                       JOIN pg_class c ON c.oid = to_regclass(t.storage_table) \
                      WHERE t.graph_id = $1 AND t.storage_table LIKE 'og\\_data.n\\_%' \
                        AND c.relkind = 'r' AND c.relrowsecurity \
                      ORDER BY t.type_id",
                    None,
                    &[gid.into()],
                )
                .map(|rows| {
                    rows.filter_map(|r| {
                        Some((r.get::<i32>(1).ok().flatten()?, r.get::<String>(2).ok().flatten()?))
                    })
                    .collect()
                })
                .unwrap_or_default()
        });
        Kept::keep(&KEPT_RLS_TABLES, gid, epoch, v.clone());
        self.rls_nodes = Some(v.clone());
        v
    }

    /// `temporal::temporal_tables` of this graph (`'n'` node, `'e'`
    /// relationship types), kept between compiles (D48): a type becomes
    /// temporal only by `og_enable_temporal`, which advances the schema
    /// version, as does any change of the hierarchy it is inherited through.
    fn temporal_types(&mut self, kind: char) -> Vec<i32> {
        let epoch = self.epoch();
        let both = match Kept::get(&KEPT_TEMPORAL, self.gid, epoch) {
            Some(v) => v,
            None => {
                let v = std::rc::Rc::new((
                    crate::temporal::temporal_tables(self.gid, 'n'),
                    crate::temporal::temporal_tables(self.gid, 'e'),
                ));
                Kept::keep(&KEPT_TEMPORAL, self.gid, epoch, v.clone());
                v
            }
        };
        if kind == 'e' { both.1.clone() } else { both.0.clone() }
    }

    /// A predicate that is true when the node `id_expr` (of type `type_expr`)
    /// is a row the current role can see in its type's storage table.
    ///
    /// Labelled patterns read the per-type views, so the table's policy already
    /// applies to them. Two places read node ids without going through those
    /// tables: an unlabelled pattern scans the shared `og_node`, and a
    /// variable-length hop walks the shared `og_adj`. Without this check a
    /// hidden node still matched there — the path through it came back with its
    /// properties null, and traversal went on past it. `None` when the graph
    /// has no type under RLS, so such graphs compile exactly as before.
    fn visible(&mut self, id_expr: &str, type_expr: &str) -> Option<String> {
        let tables = self.rls_node_tables();
        if tables.is_empty() {
            return None;
        }
        let arms: Vec<String> = tables
            .iter()
            .map(|(t, tbl)| {
                format!("WHEN {t} THEN EXISTS (SELECT 1 FROM {tbl} _rv WHERE _rv.id = {id_expr})")
            })
            .collect();
        Some(format!("(CASE {type_expr} {} ELSE true END)", arms.join(" ")))
    }

    /// Should the unlabelled node at `idx` of pattern `p` be read per id
    /// (`og_node` + `og_node_json`, the path before the union) rather than
    /// through the union of the graph's type tables?
    ///
    /// The union pays off when the node is *scanned*. When the node is
    /// reached from something else, or named by id, the result is usually a
    /// handful of rows and the union only costs: planning a branch per type,
    /// and — the planner prices each branch's json as nearly free — a hash
    /// join that builds every node's json to keep a few. Measured on graphs
    /// of 200 nodes per type, 5 rows reached by one hop from `(a:A {key:1})`
    /// (base engine → union, ms): 20 types 1.3 → 12.0, 50 types 1.2 → 28.6,
    /// 100 types 1.3 → 54.9, 300 types 1.3 → 172; on the 20,000-node
    /// one-type graph 2.0 → 2.6. `id(n) = X`: 20 types 0.8 → 1.8, 300 types
    /// 0.5 → 17.9. There is no type count at which the union wins for a
    /// small anchored result, so there is no threshold: these always take
    /// the per-id path, which is the base engine's plan (3,000 rows reached
    /// by one hop: about 290 ms either way).
    ///
    /// Per id when:
    /// - the node is pinned by id — `id(n) = …`, `elementId(n) = …`,
    ///   `id(n) IN […]` in this clause's WHERE, or `{_id: …}` inline;
    /// - another node of the same pattern anchors it: labelled, carrying
    ///   inline properties, bound before this pattern, or pinned by id — so the node is
    ///   reached by a hop (fixed or variable length) from a narrower start.
    ///
    /// A node alone in its pattern, or in a pattern of only bare unlabelled
    /// nodes (`(n)-[:K]->(m)`), is a scan and reads the union.
    fn unlabelled_is_lookup(
        &self,
        p: &Pattern,
        idx: usize,
        np: &NodePat,
        pre_bound: &[String],
    ) -> bool {
        if !np.labels.is_empty() {
            return false;
        }
        let pinned = |n: &NodePat| {
            n.props.iter().any(|(k, _)| k == "_id")
                || n.var.as_ref().is_some_and(|v| self.pinned_vars.contains(v))
        };
        if pinned(np) {
            return true;
        }
        p.elems.iter().enumerate().any(|(j, e)| match e {
            PatElem::Node(o) if j != idx => {
                !o.labels.is_empty()
                    || !o.props.is_empty()
                    || pinned(o)
                    || o.var.as_ref().is_some_and(|v| pre_bound.contains(v))
            }
            _ => false,
        })
    }

    fn is_unlabelled(&self, alias: &str) -> bool {
        self.unlabelled.borrow().contains_key(alias)
    }

    /// The jsonb column carrying property `prop` of an unlabelled binding,
    /// registering it so the union projects it.
    fn unlabelled_prop(&self, alias: &str, prop: &str) -> String {
        let mut m = self.unlabelled.borrow_mut();
        let needs = m.get_mut(alias).expect("unlabelled binding");
        let i = match needs.props.iter().position(|p| p == prop) {
            Some(i) => i,
            None => {
                needs.props.push(prop.to_string());
                needs.props.len() - 1
            }
        };
        format!("{alias}.og_p{i}")
    }

    /// Property `prop` of an unlabelled binding as a number (`num`) or a
    /// string, NULL when its value is anything else — registering the column
    /// `og_v{i}` the union projects for it (D41).
    fn unlabelled_view(&self, alias: &str, prop: &str, num: bool) -> String {
        let mut m = self.unlabelled.borrow_mut();
        let needs = m.get_mut(alias).expect("unlabelled binding");
        let i = match needs.views.iter().position(|(p, n)| p == prop && *n == num) {
            Some(i) => i,
            None => {
                needs.views.push((prop.to_string(), num));
                needs.views.len() - 1
            }
        };
        format!("{alias}.og_v{i}")
    }

    /// Node types of this graph stored in tables here — the types `og_node`
    /// has rows for. A mapped type (a view over a source table) and a virtual
    /// one (a foreign table) register no node ids, so they never matched an
    /// unlabelled pattern and are left out here too. Abstract types have no
    /// table.
    fn stored_node_types(&mut self) -> Vec<StoredNodeType> {
        self.stored_types().iter().filter(|t| !t.edge).cloned().collect()
    }

    /// The graph's node and relationship types stored in tables here, with
    /// their columns: read once per compile, and kept between compiles
    /// under the schema version by the rules the graph's types are kept by
    /// (`graph_types`, D45). Reading them was most of an unlabelled
    /// pattern's compile (0.4 ms of `MATCH ()-[r]->()`'s 0.67, 12 ms at 300
    /// types; D48). Everything listed is part of the schema version: a type,
    /// a declared property or a column the compiled SQL names is written
    /// under one, as that SQL is cached under it.
    fn stored_types(&mut self) -> std::rc::Rc<Vec<StoredNodeType>> {
        if let Some(v) = &self.unlabelled_types {
            return v.clone();
        }
        let epoch = self.epoch();
        let v = match Kept::get(&KEPT_STORED_TYPES, self.gid, epoch) {
            Some(v) => v,
            None => {
                let v: std::rc::Rc<Vec<StoredNodeType>> = std::rc::Rc::new(
                    query_stored_types("t.graph_id = $1", self.gid, true).into_iter().map(|(_, t)| t).collect(),
                );
                Kept::keep(&KEPT_STORED_TYPES, self.gid, epoch, v.clone());
                v
            }
        };
        self.unlabelled_types = Some(v.clone());
        v
    }

    /// Replace each unlabelled binding's placeholder with its relation.
    fn resolve_unlabelled(&mut self, sql: String) -> String {
        let pending: Vec<(String, UnlabelledNeeds)> = self
            .unlabelled
            .borrow()
            .iter()
            .filter(|(a, _)| sql.contains(&unlabelled_token(a)))
            .map(|(a, n)| (a.clone(), n.clone()))
            .collect();
        let mut sql = sql;
        for (alias, needs) in pending {
            let rel = self.unlabelled_union(&needs);
            sql = sql.replace(&unlabelled_token(&alias), &rel);
        }
        sql
    }

    /// An unlabelled node pattern as one `UNION ALL` over the graph's stored
    /// node types, each branch projecting only what the query reads:
    ///
    /// ```text
    /// (SELECT id, 2::int4 AS type_id, <json built from n_2's columns> AS og_j,
    ///         COALESCE(__ext -> 'name', to_jsonb(p_name)) AS og_p0 FROM og_data.n_2
    ///  UNION ALL
    ///  SELECT id, 3::int4, …, COALESCE(__ext -> 'name', to_jsonb(p_name)) FROM og_data.n_3)
    /// ```
    ///
    /// It used to scan `og_node` and call `og_node_json(id)` per row — a
    /// PL/pgSQL function running a dynamic statement each time, about 75µs a
    /// row. The branches give the same answer `og_node_json` gave: `_id`,
    /// `_type`, the type's own declared properties that are not null, then the
    /// `__ext` object on top. Columns nobody reads are not computed (a
    /// `count(n)` builds no json at all).
    ///
    /// Reading the storage tables as the calling role applies their row-level
    /// security directly, so the `visible()` probe the `og_node` scan needed is
    /// not needed here: a hidden row is simply not in its table's branch.
    fn unlabelled_union(&mut self, needs: &UnlabelledNeeds) -> String {
        let types = self.stored_node_types();
        // The listed tables and columns exist as of this transaction. If this
        // transaction changed the graph's schema and then rolls back, a plan
        // naming them would outlive them — the schema epoch is a sequence and
        // does not roll back — so such a plan is not cached.
        if schema_changed_in_this_transaction(self.gid) {
            views::mark_uncacheable();
        }
        self.notes.push(format!(
            "unlabelled node pattern read as UNION ALL over {} stored node type(s)",
            types.len()
        ));
        if types.is_empty() {
            let mut cols = vec!["NULL::int8 AS id".to_string(), "NULL::int4 AS type_id".into()];
            if needs.whole {
                cols.push("NULL::jsonb AS og_j".into());
            }
            if needs.labels {
                cols.push("NULL::jsonb AS og_l".into());
            }
            for i in 0..needs.props.len() {
                cols.push(format!("NULL::jsonb AS og_p{i}"));
            }
            for (i, (_, num)) in needs.views.iter().enumerate() {
                cols.push(format!("NULL::{} AS og_v{i}", if *num { "numeric" } else { "text" }));
            }
            return format!("(SELECT {} WHERE false)", cols.join(", "));
        }
        // Each branch's labels, written in once (D44).
        let labels: HashMap<i32, serde_json::Value> = if needs.labels {
            self.labels_of_types(&types.iter().map(|t| t.tid).collect::<Vec<_>>()).into_iter().collect()
        } else {
            HashMap::new()
        };
        let fj = self.value_fns();
        let branches: Vec<String> = types
            .iter()
            .map(|t| {
                let mut cols = vec!["id".to_string(), format!("{}::int4 AS type_id", t.tid)];
                if needs.whole {
                    cols.push(format!("{} AS og_j", stored_node_json(t)));
                }
                if needs.labels {
                    cols.push(format!("{}::jsonb AS og_l", sql_str(&labels[&t.tid].to_string())));
                }
                for (i, p) in needs.props.iter().enumerate() {
                    cols.push(format!("{} AS og_p{i}", stored_node_prop_as(t, p, fj)));
                }
                for (i, (p, num)) in needs.views.iter().enumerate() {
                    cols.push(format!("{} AS og_v{i}", stored_node_view(t, p, *num)));
                }
                // No WHERE in a branch: PostgreSQL flattens a UNION ALL into
                // an append relation only when its branches have none, and
                // only then does a condition on the outer query (`id(n) = 42`,
                // a join on the id) reach each table's index.
                format!("SELECT {} FROM {}", cols.join(", "), t.table)
            })
            .collect();
        format!("({})", branches.join("\n    UNION ALL "))
    }

    /// Compile one MATCH / OPTIONAL MATCH clause, including its `WHERE`.
    ///
    /// The `WHERE` of an OPTIONAL MATCH is part of the optional match, not a
    /// filter on the result, so it is compiled inside the same scope.
    pub fn compile_match(
        &mut self,
        patterns: &[Pattern],
        optional: bool,
        where_: Option<&Expr>,
    ) -> CResult<()> {
        self.begin_match_clause();
        if optional {
            self.optional = Some(OptionalScope::default());
            // A leading OPTIONAL MATCH has nothing to be optional against: give
            // it a one-row relation, so the whole pattern is one left join that
            // yields a single null row when nothing matches (and its anchor's
            // predicates have an ON to go to).
            if self.from.is_empty() {
                let o = self.fresh("opt");
                self.from.push(format!("(SELECT 1) {o}"));
            }
        }
        self.pinned_vars = where_.map(id_pinned_vars).unwrap_or_default();
        let result = (|slf: &mut Self| -> CResult<()> {
            for p in patterns {
                slf.compile_pattern(p, optional)?;
            }
            slf.pinned_vars.clear();
            if let Some(w) = where_ {
                slf.filter_pos = true;
                let sql = slf.expr(w, Some("bool"))?;
                slf.constrain(sql);
            }
            Ok(())
        })(self);
        if optional {
            self.close_optional();
        }
        result
    }

    /// `UNWIND expr AS alias` — one row per element of a list.
    ///
    /// Public because the write path needs it too: `UNWIND $rows AS row MATCH …
    /// SET …` is how a Neo4j application writes a batch, and that path builds
    /// its bindings through this compiler rather than re-implementing them.
    pub fn compile_unwind(&mut self, expr: &Expr, alias: &str) -> CResult<()> {
        // A parameter is read as `$1 ->> 'rows'` — text — and cast back to
        // jsonb below: the whole list printed and parsed again, once for the
        // UNWIND and once per `og__param_list` filter. On 60,000 rows that
        // was 100–200 ms of planning per statement (D30). An array is taken
        // as jsonb as it is; anything else goes the old way, so a null or
        // missing parameter still unwinds to nothing, a string holding JSON
        // is still parsed, and a scalar or a map still fails as before.
        // A list of carried paths unwinds to paths (D48).
        let raw_paths = match expr {
            Expr::Var(v) => self.carried_list_raw(v),
            _ => None,
        };
        let src = match expr {
            _ if raw_paths.is_some() => raw_paths.clone().unwrap_or_default(),
            Expr::Param(p) => {
                let k = sql_str(p);
                format!(
                    "(CASE jsonb_typeof({PARAM} -> {k}) WHEN 'array' THEN {PARAM} -> {k} \
                     ELSE ({PARAM} ->> {k})::jsonb END)"
                )
            }
            _ => self.expr(expr, None)?,
        };
        let a = self.fresh("uw");
        let joiner = if self.from.is_empty() { "" } else { "CROSS JOIN " };
        self.from
            .push(format!("{joiner}LATERAL jsonb_array_elements(({src})::jsonb) AS {a}(v)"));
        self.binds.insert(alias.to_string(), Bind::Scalar { sql: format!("{a}.v") });
        if raw_paths.is_some() {
            self.rebind_carried_path(alias);
        }
        // A database installed before og__param_list existed (the extension
        // keeps its version, so only a migration adds it) compiles as before.
        let have = || {
            pgrx::spi::Spi::get_one::<bool>(
                "SELECT to_regprocedure('og__param_list(jsonb,text)') IS NOT NULL",
            )
            .ok()
            .flatten()
            .unwrap_or(false)
        };
        if matches!(expr, Expr::Param(_)) && have() {
            self.unwind_params.insert(alias.to_string(), (format!("{a}.v"), src));
        } else {
            self.unwind_params.remove(alias);
        }
        Ok(())
    }

    /// `compile_unwind`, with `ord` bound to each element's position (from 0)
    /// in the list: the write path's read after a write numbers its rows so
    /// (D44) rather than sending a number inside every element.
    pub fn compile_unwind_numbered(&mut self, expr: &Expr, alias: &str, ord: &str) -> CResult<()> {
        self.compile_unwind(expr, alias)?;
        let a = match self.binds.get(alias) {
            Some(Bind::Scalar { sql }) => sql.trim_end_matches(".v").to_string(),
            _ => return Err("UNWIND did not bind its alias".into()),
        };
        let last = self.from.last_mut().ok_or("UNWIND added no source")?;
        let plain = format!(" AS {a}(v)");
        if !last.ends_with(&plain) {
            return Err("UNWIND source has an unexpected form".into());
        }
        last.truncate(last.len() - plain.len());
        last.push_str(&format!(" WITH ORDINALITY AS {a}(v, o)"));
        self.binds.insert(ord.to_string(), Bind::Scalar { sql: format!("to_jsonb({a}.o - 1)") });
        Ok(())
    }

    /// `col = r.key` where r comes from `UNWIND $param AS r`: the same match
    /// restated as `col = ANY(<every r.key>::type[])`. It is implied by the
    /// join, so it changes no result; what it adds is a filter on the column
    /// alone. og__param_list is immutable and its argument is the query
    /// parameter, so the planner folds the call into a constant array, and a
    /// foreign table receives it — a source database that only takes
    /// constant quals otherwise ships the whole table and the join runs here
    /// (Databricks, 1B rows: 66.8 s → about 1.7 s).
    ///
    /// Only for a typed column: an undeclared property is read out of jsonb
    /// and no source could use it anyway.
    fn unwound_list_filter(&self, col: &str, ty: Option<&str>, v: &Expr) -> Option<String> {
        let ty = ty?;
        if ty == "jsonb" {
            return None;
        }
        let Expr::Prop(base, key) = v else { return None };
        let Expr::Var(r) = &**base else { return None };
        let (bound, src) = self.unwind_params.get(r)?;
        match self.binds.get(r) {
            Some(Bind::Scalar { sql }) if sql == bound => {}
            _ => return None,
        }
        Some(format!(
            "({col} = ANY ((og__param_list(({src})::jsonb, {}))::{ty}[]))",
            sql_str(key)
        ))
    }

    /// Add a predicate, to wherever it belongs: the `ON` of an optional join
    /// while one is open, the query's `WHERE` otherwise.
    fn constrain(&mut self, sql: String) {
        match &mut self.optional {
            Some(scope) => scope.preds.push(sql),
            None => self.wheres.push(sql),
        }
    }

    /// Move one FROM entry to the end, keeping the optional scope's recorded
    /// indices pointing at the same joins.
    fn move_join_to_end(&mut self, idx: usize) {
        let entry = self.from.remove(idx);
        self.from.push(entry);
        let last = self.from.len() - 1;
        if let Some(scope) = &mut self.optional {
            for (_, i) in scope.joins.iter_mut() {
                if *i == idx {
                    *i = last;
                } else if *i > idx {
                    *i -= 1;
                }
            }
        }
    }

    /// Record a join the current optional clause added, so its predicates can
    /// find it later.
    fn note_optional_join(&mut self, alias: &str) {
        let idx = self.from.len() - 1;
        if let Some(scope) = &mut self.optional {
            scope.joins.push((alias.to_string(), idx));
        }
    }

    /// Place each collected predicate on the join that introduced the last
    /// alias it mentions. Joins are emitted in dependency order, so that join
    /// is the earliest point at which the predicate can be evaluated — and the
    /// only one where it filters the optional side without dropping the row.
    fn close_optional(&mut self) {
        let Some(scope) = self.optional.take() else { return };

        if self.regroup_optional(&scope) {
            return;
        }
        // The clause joined nothing — it names only variables bound before it
        // (`OPTIONAL MATCH (a) WHERE a.x = 7`, `OPTIONAL MATCH (a:Q)`). It
        // binds no new variable either, so matched or not it yields the row
        // as it is: its conditions decide nothing and are dropped (D32, E29).
        // In WHERE they dropped the row. The temporal guard is no match
        // condition and stays.
        if scope.joins.is_empty() {
            self.wheres
                .extend(scope.preds.into_iter().filter(|p| p.starts_with("og_require_current(")));
            return;
        }

        for pred in scope.preds {
            // A predicate naming nothing this clause joined — only variables
            // bound before it (`WHERE a.x = 7`, `(a {x: 7})`), a parameter, or
            // nothing (`WHERE false`) — is still part of the optional match:
            // it goes on the clause's first join, so a row that fails it gets
            // its one null row instead of being dropped (D29 follow-up). Only
            // the temporal guard, which is not a match condition, stays in
            // WHERE.
            let first = scope.joins.iter().map(|(_, idx)| *idx).min();
            let target = scope
                .joins
                .iter()
                .filter(|(alias, _)| mentions_alias(&pred, alias))
                .max_by_key(|(_, idx)| *idx)
                .map(|(_, idx)| *idx)
                .or(first.filter(|_| !pred.starts_with("og_require_current(")));
            match target {
                Some(idx) => {
                    let join = &mut self.from[idx];
                    if let Some(stripped) = join.strip_suffix(" ON true") {
                        *join = format!("{stripped} ON ({pred})");
                    } else {
                        *join = format!("{join} AND ({pred})");
                    }
                }
                // Nothing in this clause is constrained — it is a condition on
                // the outer query, and belongs where any other one does.
                None => self.wheres.push(pred),
            }
        }
    }

    /// Collapse a multi-join OPTIONAL MATCH into ONE left join.
    ///
    /// Placing each predicate on the join that introduced its last alias is
    /// correct only while the clause adds a single relation. With two or more,
    /// the leading one keeps `ON true` and never becomes correlated to the
    /// outer row:
    ///
    /// ```text
    /// A LEFT JOIN B ON true LEFT JOIN E ON (E.src = B.id AND E.dst = A.id)
    /// ```
    ///
    /// Every `B` survives for every `A`, so a row with no match still binds a
    /// `B` — an unrelated one. The clause has to be optional *as a whole*: the
    /// joins inside it are inner, and only its boundary to the outer query is
    /// left.
    ///
    /// ```text
    /// A LEFT JOIN (B CROSS JOIN LATERAL E) ON (E.dst = A.id)
    /// ```
    ///
    /// A hop is the same case: `A LEFT JOIN LATERAL adj ON true LEFT JOIN M ON
    /// (M.id = adj.nbr AND …)` keeps one row per neighbour that `M` rejects —
    /// another label, a property that does not match, a row the role cannot
    /// see under RLS — each with `M` null, so `count(*)` counted hidden
    /// neighbours (D29). Grouped, the hop's LATERAL leads the group and still
    /// sees the outer row (a LATERAL inside a join tree may refer to anything
    /// left of the join it is on the right of):
    ///
    /// ```text
    /// A LEFT JOIN (LATERAL adj JOIN M ON (M.id = adj.nbr AND …)) ON true
    /// ```
    ///
    /// Returns false when the shape is not one this can rewrite, leaving the
    /// caller's per-join placement in charge.
    fn regroup_optional(&mut self, scope: &OptionalScope) -> bool {
        if scope.joins.len() < 2 {
            return false;
        }
        // The group must be the trailing run of `from`, or the entries cannot
        // be lifted into parentheses without reordering the rest.
        let mut idxs: Vec<usize> = scope.joins.iter().map(|(_, i)| *i).collect();
        idxs.sort_unstable();
        idxs.dedup();
        let start = idxs[0];
        if idxs.len() != scope.joins.len()
            || idxs[idxs.len() - 1] != self.from.len() - 1
            || idxs.iter().enumerate().any(|(k, i)| *i != start + k)
            || start == 0
        {
            return false;
        }

        let group: Vec<&str> = scope.joins.iter().map(|(a, _)| a.as_str()).collect();
        let in_group = |sql: &str| -> bool { group.iter().any(|a| mentions_alias(sql, a)) };
        // Inside the parenthesised join only a LATERAL item can see the outer
        // query's aliases; an ON clause there cannot.
        if self.from[start..]
            .iter()
            .any(|e| !e.contains("LATERAL") && self.mentions_outside(e, &group))
        {
            return false;
        }

        let mut boundary: Vec<String> = Vec::new();
        let mut inner: Vec<(usize, String)> = Vec::new();
        for pred in &scope.preds {
            if self.mentions_outside(pred, &group) {
                boundary.push(pred.clone());
            } else if in_group(pred) {
                let idx = scope
                    .joins
                    .iter()
                    .filter(|(alias, _)| mentions_alias(pred, alias))
                    .max_by_key(|(_, i)| *i)
                    .map(|(_, i)| *i)
                    .unwrap();
                inner.push((idx, pred.clone()));
            } else {
                // Mentions nothing at all — a constant like `false`.
                inner.push((start, pred.clone()));
            }
        }
        // No predicate names the outer row (it is reached through a LATERAL,
        // or not at all): the boundary is `true`, and the group still has to
        // be one join, or a row the inner side rejects survives as nulls.
        let mut boundary = boundary;

        // Trailing nodes that cannot reject a row stay outside the group, as
        // the left joins they were: an unlabelled node read per id, on the id
        // a hop produced, is always there — under RLS only when the walk that
        // produced it checked visibility itself. Fewer relations inside the
        // group is less for the planner to order, and a single hop to such a
        // node compiles exactly as before.
        let mut end = self.from.len();
        while end - start > 1 {
            let idx = end - 1;
            let Some((alias, _)) = scope.joins.iter().find(|(_, i)| *i == idx) else { break };
            let Some(&checks_rls) = self.id_lookups.get(alias) else { break };
            let own: Vec<&String> =
                inner.iter().filter(|(i, _)| *i == idx).map(|(_, p)| p).collect();
            let src = match own.as_slice() {
                [p] => p
                    .strip_prefix(&format!("{alias}.id = "))
                    .and_then(|r| r.strip_suffix(".nbr").or_else(|| r.strip_suffix(".node"))),
                _ => None,
            };
            let walked = src.and_then(|s| scope.joins.iter().find(|(a, i)| a == s && *i < idx));
            let ok = match walked {
                Some((_, si)) => {
                    !checks_rls
                        || ["og__trails(", "og__reach(", "WITH RECURSIVE walk("]
                            .iter()
                            .any(|f| self.from[*si].contains(f))
                }
                None => false,
            };
            if !ok || boundary.iter().any(|p| mentions_alias(p, alias)) {
                break;
            }
            end = idx;
        }
        if end - start < 2 {
            return false;
        }

        let mut entries: Vec<String> = self.from[start..].to_vec();
        for (idx, pred) in inner {
            let e = &mut entries[idx - start];
            if let Some(stripped) = e.strip_suffix(" ON true") {
                *e = format!("{stripped} ON ({pred})");
            } else {
                *e = format!("{e} AND ({pred})");
            }
        }

        // Inside the group nothing is optional: strip the outer-facing join
        // keywords so the parenthesised expression is an inner join tree.
        // The head becomes a bare relation, so its own ON has to move out.
        // `ON false` is how an unmatchable label is expressed; under OPTIONAL
        // MATCH that must still yield NULLs, so it belongs on the left join's
        // boundary rather than being dropped.
        let head_raw = strip_join_prefix(&entries[0]);
        let head = if let Some(h) = head_raw.strip_suffix(" ON true") {
            h.to_string()
        } else if let Some(h) = head_raw.strip_suffix(" ON false") {
            boundary.push("false".into());
            h.to_string()
        } else if let Some(i) = head_raw.rfind(" ON ") {
            boundary.push(head_raw[i + 4..].to_string());
            head_raw[..i].to_string()
        } else {
            head_raw
        };
        let after = entries.split_off(end - start);
        let mut body = vec![head];
        for e in &entries[1..] {
            body.push(
                // `JOIN LATERAL … ON true`, not CROSS: a CROSS JOIN takes no
                // ON clause, and these entries carry one.
                e.replacen("LEFT JOIN LATERAL", "JOIN LATERAL", 1)
                    .replacen("LEFT JOIN", "JOIN", 1),
            );
        }

        let on = if boundary.is_empty() { "true".to_string() } else { boundary.join(" AND ") };
        self.from.truncate(start);
        self.from.push(format!("LEFT JOIN (\n    {}\n  ) ON ({on})", body.join("\n    ")));
        self.from.extend(after);
        true
    }

    /// Under OPTIONAL MATCH, a fixed hop to an unlabelled node read per id
    /// checks the neighbour's visibility itself (the ` AND …` returned, for
    /// the hop's WHERE) and the node's read drops the same check (D29). The
    /// node then cannot reject a row, so it stays out of the optional group
    /// (`regroup_optional`): a smaller join problem for the planner — two
    /// optional hops under RLS planned in 21.9 ms grouped with the check on
    /// the nodes, 3.1 ms with it on the hops. Empty when nothing moves.
    fn move_visibility_to_hop(&mut self, node: &str) -> String {
        if self.id_lookups.get(node) != Some(&true) {
            return String::new();
        }
        let Some(idx) = self.optional.as_ref().and_then(|s| {
            s.joins.iter().find(|(a, _)| a == node).map(|(_, i)| *i)
        }) else {
            return String::new();
        };
        let (Some(at_node), Some(at_hop)) =
            (self.visible("_n.id", "_n.type_id"), self.visible("u.nbr", "og_id_type(u.nbr)"))
        else {
            return String::new();
        };
        let needle = format!(" AND {at_node})");
        if !self.from[idx].contains(&needle) {
            return String::new();
        }
        self.from[idx] = self.from[idx].replacen(&needle, ")", 1);
        self.id_lookups.insert(node.to_string(), false);
        format!(" AND {at_hop}")
    }

    /// Compile a pattern into `EXISTS (SELECT 1 FROM … WHERE …)`.
    ///
    /// The pattern is compiled with the normal machinery, then the joins and
    /// predicates it added are lifted out of the enclosing query. Bindings it
    /// introduced are discarded — a predicate must not leak variables.
    fn pattern_exists(&mut self, pat: &Pattern) -> CResult<String> {
        let from_mark = self.from.len();
        let where_mark = self.wheres.len();
        let saved_binds = self.binds.clone();
        let saved_rel_ids = std::mem::take(&mut self.rel_ids);
        // Inside a predicate nothing is optional, and the enclosing OPTIONAL
        // scope must not swallow these predicates.
        let saved_optional = self.optional.take();

        let res = self.compile_pattern(pat, false);

        let new_from: Vec<String> = self.from.drain(from_mark..).collect();
        let new_wheres: Vec<String> = self.wheres.drain(where_mark..).collect();
        self.binds = saved_binds;
        self.rel_ids = saved_rel_ids;
        self.optional = saved_optional;
        res?;

        if new_from.is_empty() {
            // Every node was already bound and no hop was added — nothing to
            // test. This only happens for a degenerate pattern.
            return Ok("true".into());
        }

        // `(SELECT 1) _pp` anchors the list so the first entry may keep its
        // join keyword — a LATERAL cannot open a FROM clause.
        let mut parts = Vec::with_capacity(new_from.len());
        for (i, e) in new_from.iter().enumerate() {
            let has_kw = e.starts_with("JOIN ")
                || e.starts_with("CROSS JOIN ")
                || e.starts_with("LEFT JOIN ");
            parts.push(if i == 0 && !has_kw { format!("CROSS JOIN {e}") } else { e.clone() });
        }
        let cond = if new_wheres.is_empty() { "true".to_string() } else { new_wheres.join(" AND ") };
        Ok(format!(
            "EXISTS (SELECT 1 FROM (SELECT 1) _pp {} WHERE {})",
            parts.join(" "),
            cond
        ))
    }

    /// `[(r)-[:HAS_EXAMPLE]->(e:EXAMPLE) WHERE p | e {.*}]` — collect a
    /// projection over every match, correlated to the enclosing row.
    ///
    /// The match is compiled exactly as `pattern_exists` compiles it; the only
    /// difference is what comes back. The projection and the filter are compiled
    /// **while the pattern's bindings are still in scope**, because they name the
    /// variables the pattern just introduced. Empty gives `[]`, not NULL —
    /// Cypher's answer, and the one a caller that iterates the result needs.
    fn pattern_collect(
        &mut self,
        pat: &Pattern,
        filter: Option<&Expr>,
        project: Option<&Expr>,
    ) -> CResult<String> {
        let from_mark = self.from.len();
        let where_mark = self.wheres.len();
        let saved_binds = self.binds.clone();
        let saved_rel_ids = std::mem::take(&mut self.rel_ids);
        let saved_optional = self.optional.take();

        let res = self.compile_pattern(pat, false);

        // Compile the projection and filter here, inside the pattern's scope.
        // Default to the last node the pattern bound — that is what Cypher
        // yields for `[(a)-[:R]->(b)]` with no `|`.
        let proj_sql = if res.is_ok() {
            let e = match project {
                Some(e) => Some(e.clone()),
                None => pat.elems.iter().rev().find_map(|el| match el {
                    PatElem::Node(n) => n.var.clone().map(Expr::Var),
                    _ => None,
                }),
            };
            match e {
                Some(e) => self.expr(&e, Some("jsonb")).map(Some),
                None => Ok(None),
            }
        } else {
            Ok(None)
        };
        let filter_sql = match (res.is_ok(), filter) {
            (true, Some(f)) => self.expr(f, None).map(Some),
            _ => Ok(None),
        };

        let new_from: Vec<String> = self.from.drain(from_mark..).collect();
        let mut new_wheres: Vec<String> = self.wheres.drain(where_mark..).collect();
        self.binds = saved_binds;
        self.rel_ids = saved_rel_ids;
        self.optional = saved_optional;
        res?;
        let proj_sql = proj_sql?;
        if let Some(f) = filter_sql? {
            new_wheres.push(f);
        }

        let Some(proj) = proj_sql else {
            // Nothing to project — a degenerate pattern with no named node.
            return Ok("'[]'::jsonb".into());
        };
        if new_from.is_empty() {
            return Ok("'[]'::jsonb".into());
        }

        let mut parts = Vec::with_capacity(new_from.len());
        for (i, e) in new_from.iter().enumerate() {
            let has_kw = e.starts_with("JOIN ")
                || e.starts_with("CROSS JOIN ")
                || e.starts_with("LEFT JOIN ");
            parts.push(if i == 0 && !has_kw { format!("CROSS JOIN {e}") } else { e.clone() });
        }
        let cond = if new_wheres.is_empty() { "true".to_string() } else { new_wheres.join(" AND ") };
        Ok(format!(
            "(SELECT coalesce(jsonb_agg({proj}), '[]'::jsonb) \
              FROM (SELECT 1) _pc {} WHERE {})",
            parts.join(" "),
            cond
        ))
    }

    /// True when `sql` names a *bound* alias this clause did not introduce.
    ///
    /// Only Cypher variables can correlate a clause to the outer query, so the
    /// test is against the bindings — not against every `x.` in the fragment.
    /// A join's own scratch aliases (`adj3`, the `unnest` output) are internal
    /// and must not be mistaken for an outer reference.
    fn mentions_outside(&self, sql: &str, group: &[&str]) -> bool {
        let outside = |a: &str| !group.contains(&a) && mentions_alias(sql, a);
        self.binds.values().any(|b| match b {
            Bind::Node { alias, .. } => outside(alias),
            Bind::Rel { alias: Some(alias), .. } => outside(alias),
            // A value bound by an earlier UNWIND, WITH (`w5."x"`) or CALL, or
            // a hop's edge id: whatever relation its SQL reads is outside too.
            Bind::Rel { alias: None, id_expr: s, .. }
            | Bind::Scalar { sql: s }
            | Bind::Path { hops_expr: s, .. } => {
                let quoted = s.match_indices(".\"").map(|(i, _)| &s[..i]).filter_map(|h| {
                    let k = h.rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
                    Some(&h[k.map_or(0, |k| k + 1)..]).filter(|a| !a.is_empty())
                });
                alias_refs(s).iter().map(|a| a.as_str()).chain(quoted).any(outside)
            }
        })
    }

    /// Start a new MATCH clause.
    ///
    /// Cypher matches relationships *isomorphically*: one MATCH clause may not
    /// traverse the same relationship twice, which is what stops
    /// `(a)-[:ACTED_IN]->(m)<-[:ACTED_IN]-(b)` from returning `a` as their own
    /// co-actor. The rule is scoped to the clause, so the set of hops resets
    /// here. Variable-length hops are excluded: `og_vlp` already walks trails.
    pub fn begin_match_clause(&mut self) {
        self.rel_ids.clear();
    }

    fn fresh(&mut self, p: &str) -> String {
        self.n += 1;
        format!("{p}{}", self.n)
    }

    pub fn binding(&self, v: &str) -> Option<&Bind> {
        self.binds.get(v)
    }

    /// `expr` of a WHERE, whose value only filters (`filter_pos`, D48).
    pub fn where_expr(&mut self, w: &Expr) -> CResult<String> {
        self.filter_pos = true;
        self.expr(w, None)
    }

    pub fn push_where(&mut self, sql: String) {
        self.wheres.push(sql);
    }

    /// Variables bound so far, in a stable order.
    pub fn bound_vars(&self) -> Vec<String> {
        let mut v: Vec<String> = self.binds.keys().cloned().collect();
        v.sort();
        v
    }

    /// `build_select` for callers outside this module (the write path needs to
    /// materialise bindings before applying mutations).
    pub fn build_select_pub(&mut self, proj: &Projection) -> CResult<Compiled> {
        self.build_select(proj)
    }

    /// One read clause, as a read query compiles it — for the write path,
    /// which runs the `MATCH` / `OPTIONAL MATCH` / `UNWIND` / `CALL` / `WITH`
    /// that follow a write over the rows the write produced (D42).
    pub fn compile_read_clause(&mut self, clause: &Clause) -> CResult<()> {
        match clause {
            Clause::Match { patterns, optional, where_ } => {
                self.compile_match(patterns, *optional, where_.as_ref())
            }
            Clause::Unwind { expr, alias } => self.compile_unwind(expr, alias),
            Clause::Call { name, args, yields } => self.compile_call(name, args, yields),
            Clause::With { proj, where_ } => self.compile_with(proj, where_.as_ref()),
            _ => Err("only a reading clause can be compiled here".into()),
        }
    }

    // ----------------------------------------------------------------------
    // Read query compilation
    // ----------------------------------------------------------------------

    /// Can this query tell how many *paths* reach a node, or only which nodes
    /// are reached?
    ///
    /// Cypher's variable-length match yields one row per path, so
    /// `RETURN count(b)` counts walks and `RETURN count(DISTINCT b)` counts
    /// nodes. The first needs trail enumeration; the second does not, and
    /// enumerating trails to answer it costs `degree^k` rows for an answer
    /// bounded by `|V|`.
    ///
    /// The test is deliberately narrow, because being wrong here changes
    /// answers rather than timings:
    ///
    /// * `WITH` disqualifies the query — it can aggregate before the RETURN,
    ///   and this pass does not look inside it.
    /// * `RETURN DISTINCT …` qualifies: duplicate rows cannot survive it.
    /// * Otherwise the projection must aggregate, and every aggregate in it
    ///   must be insensitive to duplicates — `count(DISTINCT x)` is, `count(x)`
    ///   is not, `min`/`max` are whatever their argument is.
    ///
    /// A pattern that binds a path or relationship variable is rejected later,
    /// at the hop itself: those observe multiplicity no matter what RETURN does.
    fn multiplicity_blind(q: &Query) -> bool {
        if q.clauses.iter().any(|c| matches!(c, Clause::With { .. })) {
            return false;
        }
        let Some(Clause::Return(p)) = q.clauses.last() else { return false };
        if p.distinct {
            return true;
        }
        let exprs = || p.items.iter().map(|i| &i.expr).chain(p.order.iter().map(|o| &o.expr));
        exprs().any(|e| e.is_aggregate()) && exprs().all(blind_expr)
    }

    /// Compile a read query, including any `UNION` continuation.
    ///
    /// The parser has always built `Query.union`; nothing read it, so a query
    /// with `UNION` returned its first branch and no error — the worst shape a
    /// bug can take, because the answer looks like an answer.
    ///
    /// Each branch is wrapped in its own subquery rather than concatenated.
    /// `build_select` may emit a leading `WITH`, and `WITH … SELECT … UNION
    /// WITH … SELECT …` is not a thing PostgreSQL parses; a subquery in `FROM`
    /// may carry its own `WITH`, so wrapping is what makes the composition
    /// legal. It also keeps each branch's generated aliases to itself.
    pub fn compile_read(&mut self, q: &Query) -> CResult<Compiled> {
        let head = self.compile_branch(q)?;
        let Some((all, tail)) = &q.union else { return Ok(head) };

        // A fresh compiler per branch: alias counters and bindings are
        // per-branch state, and sharing them across a UNION would leak names
        // from one side into the other.
        let mut c = Compiler::new(&self.graph);
        let rest = c.compile_read(tail)?;
        self.notes.append(&mut c.notes);

        if head.columns != rest.columns {
            return Err(format!(
                "all branches of a UNION must return the same columns in the same order —                  left returns ({}), right returns ({})",
                head.columns.join(", "),
                rest.columns.join(", ")
            ));
        }

        let keyword = if *all { "UNION ALL" } else { "UNION" };
        Ok(Compiled {
            sql: format!(
                "SELECT * FROM (\n{}\n) AS ub_l\n{keyword}\nSELECT * FROM (\n{}\n) AS ub_r",
                head.sql, rest.sql
            ),
            columns: head.columns,
        })
    }

    fn compile_branch(&mut self, q: &Query) -> CResult<Compiled> {
        self.reachability_only = Self::multiplicity_blind(q);
        let mut projection: Option<&Projection> = None;

        for clause in &q.clauses {
            match clause {
                Clause::Match { patterns, optional, where_ } => {
                    self.compile_match(patterns, *optional, where_.as_ref())?
                }
                Clause::Unwind { expr, alias } => self.compile_unwind(expr, alias)?,
                Clause::Call { name, args, yields } => self.compile_call(name, args, yields)?,
                Clause::Return(p) => projection = Some(p),
                Clause::With { proj, where_ } => self.compile_with(proj, where_.as_ref())?,
                _ => return Err("this clause is only valid in a write query".into()),
            }
        }

        let proj = projection.ok_or("a read query must end with RETURN")?;
        self.build_select(proj)
    }

    /// `WITH …` — the clause that makes Cypher a pipeline.
    ///
    /// Everything compiled so far becomes a subquery; its projected names
    /// become the only bindings visible afterwards. That is exactly Cypher's
    /// rule ("WITH is the horizon"), and it falls out of the implementation
    /// rather than being enforced separately: nothing but the projected columns
    /// survives into the next segment.
    ///
    /// Aggregation works for free — `WITH a, count(*) AS n` is a grouped SELECT,
    /// and the `WHERE` after it filters the grouped rows, which is `HAVING`.
    fn compile_with(&mut self, proj: &Projection, where_: Option<&Expr>) -> CResult<()> {
        let outer_carry = std::mem::replace(&mut self.carry_paths, true);
        self.carried_path_cols.clear();
        self.carried_path_list_cols.clear();
        let inner = self.build_tabular(proj);
        self.carry_paths = outer_carry;
        let inner = inner?;
        let paths = std::mem::take(&mut self.carried_path_cols);
        let path_lists = std::mem::take(&mut self.carried_path_list_cols);
        let alias = self.fresh("w");
        // The SQL type each column had before it crossed as jsonb, where the
        // compiler knows it (D41) — read against the bindings before the horizon.
        let carried: Vec<Option<&'static str>> = if proj.items.iter().any(|i| matches!(i.expr, Expr::Star)) {
            Vec::new()
        } else {
            proj.items.iter().map(|i| self.carried_type(&i.expr)).collect()
        };
        // Which columns are a node this statement's patterns bound (directly,
        // or carried through an earlier WITH) — see `bind_node`.
        let nodes: Vec<bool> = if carried.is_empty() {
            Vec::new()
        } else {
            proj.items
                .iter()
                .map(|i| match &i.expr {
                    Expr::Var(v) => match self.binds.get(v) {
                        Some(Bind::Node { .. }) => true,
                        Some(Bind::Scalar { sql }) => self.carried_nodes.contains(sql),
                        _ => false,
                    },
                    _ => false,
                })
                .collect()
        };

        // Names the segment exported, in the order the SELECT produced them.
        let cols: Vec<String> = inner.columns.clone();
        let quoted: Vec<String> = cols.iter().map(|c| quote_ident(c)).collect();

        self.from = vec![format!("({}) AS {alias}({})", inner.sql, quoted.join(", "))];
        self.wheres.clear();
        self.rel_ids.clear();
        self.binds = cols
            .iter()
            .zip(&quoted)
            .map(|(name, q)| {
                (name.clone(), Bind::Scalar { sql: format!("{alias}.{q}") })
            })
            .collect();
        for (q, t) in quoted.iter().zip(&carried) {
            if let Some(t) = t {
                self.sql_typed_scalars.insert(format!("{alias}.{q}"), Some(*t));
            }
        }
        for (q, _) in quoted.iter().zip(&nodes).filter(|(_, n)| **n) {
            self.carried_nodes.insert(format!("{alias}.{q}"));
        }
        for p in &paths {
            self.rebind_carried_path(p);
        }
        for p in &path_lists {
            self.rebind_carried_path_list(p);
        }

        // `WITH … WHERE` filters what the horizon produced, so it is compiled
        // against the new bindings, not the old ones.
        if let Some(w) = where_ {
            self.filter_pos = true;
            let sql = self.expr(w, Some("bool"))?;
            self.wheres.push(sql);
        }
        Ok(())
    }

    /// `CALL proc(args) YIELD a, b AS c`.
    ///
    /// The procedure becomes a relation in the FROM list and its yielded
    /// columns become ordinary bindings, so everything after it — WHERE,
    /// another MATCH, RETURN — treats them like any other bound value.
    fn compile_call(
        &mut self,
        name: &str,
        args: &[Expr],
        yields: &[(String, String)],
    ) -> CResult<()> {
        use crate::compat::procs;

        let mut planned = Vec::new();
        for a in args {
            planned.push(match a {
                Expr::Lit(Lit::Str(s)) => procs::Arg::Str(s.clone()),
                // A procedure that walks from a node wants the node's id, not
                // its jsonb — pass the column so the walk stays a join.
                Expr::Var(v) => match self.binds.get(v) {
                    Some(Bind::Node { alias, .. }) => procs::Arg::NodeId(format!("{alias}.id")),
                    _ => procs::Arg::Sql(self.expr(a, None)?),
                },
                _ => procs::Arg::Sql(self.expr(a, None)?),
            });
        }

        let alias = self.fresh("cp");
        let plan = procs::plan(&self.graph, self.gid, name, &planned, &alias)?;

        let joiner = if self.from.is_empty() {
            String::new()
        } else if plan.lateral {
            "CROSS JOIN LATERAL ".into()
        } else {
            "CROSS JOIN ".into()
        };
        self.from.push(format!("{joiner}{}", plan.from));

        // With no YIELD every column comes into scope under its own name, which
        // is what Cypher does for a standalone CALL.
        let wanted: Vec<(String, String)> = if yields.is_empty() {
            plan.columns.iter().map(|c| (c.name.to_string(), c.name.to_string())).collect()
        } else {
            yields.to_vec()
        };
        for (col, as_name) in wanted {
            let found = plan
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(&col))
                .ok_or_else(|| {
                    format!(
                        "procedure '{name}' does not yield '{col}'. it yields: {}",
                        plan.columns.iter().map(|c| c.name).collect::<Vec<_>>().join(", ")
                    )
                })?;
            if !found.is_element {
                self.sql_typed_scalars.insert(found.sql.clone(), None);
            }
            self.binds.insert(as_name, Bind::Scalar { sql: found.sql.clone() });
        }
        Ok(())
    }

    /// The parts of a projection, before deciding how to shape the result.
    ///
    /// `RETURN` packs them into one jsonb object per row; `WITH` keeps them as
    /// columns so the next segment can join against them. Both need the same
    /// SELECT underneath, so it is built once here.
    /// `plain`: declared columns may go out as themselves (RETURN only; a WITH
    /// column crosses as jsonb, Studio patch 0016).
    fn build_core(&mut self, proj: &Projection, plain: bool) -> CResult<(String, String, String, Vec<String>)> {
        let mut cols = Vec::new();
        let mut names = Vec::new();
        let mut group_by = Vec::new();
        let has_agg = proj.items.iter().any(|i| i.expr.is_aggregate());

        for (i, item) in proj.items.iter().enumerate() {
            if matches!(item.expr, Expr::Star) {
                let vars: Vec<String> = self.binds.keys().cloned().collect();
                for v in vars {
                    let sql = match self.path_carried_sql(&v) {
                        Some(c) => {
                            self.carried_path_cols.push(v.clone());
                            c
                        }
                        None => match self.carried_list_raw(&v) {
                            Some(raw) => {
                                self.carried_path_list_cols.push(v.clone());
                                raw
                            }
                            None => self.var_value(&v)?,
                        },
                    };
                    cols.push(format!("{sql} AS c{}", cols.len()));
                    names.push(v);
                }
                continue;
            }
            let sql = match &item.expr {
                Expr::Var(v) if self.path_carried_sql(v).is_some() => {
                    let name = item.name();
                    self.carried_path_cols.push(name);
                    self.path_carried_sql(v).unwrap_or_default()
                }
                // A list of paths, collected or carried on, carries the paths
                // with their nodes, for `UNWIND … nodes()` after (D48).
                Expr::Var(v) if self.carry_paths && self.carried_list_raw(v).is_some() => {
                    self.carried_path_list_cols.push(item.name());
                    self.carried_list_raw(v).unwrap_or_default()
                }
                Expr::Func { name, args, distinct }
                    if self.carry_paths
                        && name.eq_ignore_ascii_case("collect")
                        && matches!(args.as_slice(), [Expr::Var(p)] if self.path_carried_sql(p).is_some()) =>
                {
                    let c = match args.as_slice() {
                        [Expr::Var(p)] => self.path_carried_sql(p).unwrap_or_default(),
                        _ => unreachable!(),
                    };
                    self.carried_path_list_cols.push(item.name());
                    let d = if *distinct { "DISTINCT " } else { "" };
                    format!("coalesce(jsonb_agg({d}{c}) FILTER (WHERE ({c}) IS NOT NULL), '[]'::jsonb)")
                }
                // Arithmetic decided at run time whose result can only be a
                // number (or null, or an error) is projected as the numeric
                // itself: `jsonb_build_object` renders it as `to_jsonb` did,
                // without a jsonb built per row first (D41). `+` may be a
                // string or a list.
                // A float result (`^`, or a float operand the compiler can
                // see) as the float8 itself, formatted once above (E45).
                Expr::Binary(op @ (BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::Pow), l, r)
                    if self.arith_is_dynamic(*op, l, r) =>
                {
                    if self.rust_arith(*op, l, r) {
                        self.dyn_arith(*op, l, r)?
                    } else if self.dyn_float(*op, l, r) {
                        self.dyn_arith_as(*op, l, r, Out::Float)?
                    } else {
                        self.dyn_arith_numeric(*op, l, r)?
                    }
                }
                // A parameter as the JSON value it is: `->>` made every one a
                // string, `RETURN $p` with p = 3 gave "3" (E45).
                Expr::Param(p) => format!("({PARAM} -> {})", sql_str(p)),
                // A float column as the float8 itself, formatted once above.
                e @ Expr::Prop(..) if self.float_typed(e) => self.expr(e, None)?,
                // Studio patch 0016:
                // A declared property goes out as its own column. Both shapes built on
                // this SELECT convert it one level up — `jsonb_build_object` for
                // RETURN, `to_jsonb(t.c)` for WITH — to the same JSON `to_jsonb(col)`
                // gave here. Wrapped here, it was also what GROUP BY, DISTINCT and
                // `ORDER BY <alias>` saw, and a foreign source cannot group or sort by
                // `to_jsonb(col)`: the join was sent, every joined row came back, and
                // the counting happened here (a 10-hop count on Databricks fetched
                // 4,971,200 rows to return 2 — 44 s against 9 s grouped at the source).
                e => match self.plain_column(e).filter(|_| plain) {
                    Some(col) => col,
                    None => self.expr_for_output(e)?,
                },
            };
            let name = item.name();
            // A constant groups nothing; `GROUP BY (- 1)` is read as a
            // position in the select list and failed (D47).
            let constant = matches!(&item.expr, Expr::Lit(_))
                || matches!(&item.expr, Expr::Neg(a) if matches!(**a, Expr::Lit(_)));
            if has_agg && !item.expr.is_aggregate() && !constant {
                group_by.push(sql.clone());
            }
            cols.push(format!("{sql} AS c{i}"));
            names.push(name);
        }

        // ORDER BY may reference a RETURN alias rather than a pattern variable,
        // which is standard Cypher — resolve those against the projection first.
        let alias_sql: std::collections::HashMap<String, String> = proj
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let name = item.name();
                cols.get(i).map(|c| {
                    let expr = c.rsplit_once(" AS ").map(|(e, _)| e.to_string()).unwrap_or_else(|| c.clone());
                    (name, expr)
                })
            })
            .collect();

        // Which projection aliases name an aggregate. `ORDER BY <alias>` where
        // the alias is `count(*) AS count` must not push that alias into
        // GROUP BY — grouping by an aggregate is not a thing, and PostgreSQL
        // says so. The projection has already decided each alias's role.
        let alias_is_agg: std::collections::HashMap<String, bool> = proj
            .items
            .iter()
            .map(|item| {
                let name = item.name();
                (name, item.expr.is_aggregate())
            })
            .collect();

        let mut order_cols = Vec::new();
        let mut order_by = Vec::new();
        // Whether a sort key is computed over a column of the (then fenced)
        // inner SELECT rather than inside it (D41).
        let mut fenced = false;
        // A projected name read in ORDER BY is the projected value, also when
        // a variable bound before has that name (D47): `RETURN n.name AS n
        // ORDER BY n`. In a larger key the name is replaced by its expression.
        for (i, o) in proj.order.iter().enumerate() {
            let mut names_an_aggregate = false;
            let inlined = match &o.expr {
                Expr::Var(_) => None,
                e => proj.order_inlined(e),
            };
            let oexpr = inlined.as_ref().unwrap_or(&o.expr);
            let projected_name = matches!(oexpr, Expr::Var(v)
                if !self.binds.contains_key(v) || proj.order_inlined(oexpr).is_some());
            // A value typed only at run time sorts on its JSON value: as text
            // `10` came before `9` (D33). Values of different types sort in
            // Cypher's order — lists, strings, booleans, numbers, then null.
            if !projected_name
                && self.dynamic_operand(oexpr)
            {
                let j = self.as_json(oexpr)?;
                if has_agg && !oexpr.is_aggregate() && !group_by.contains(&j) {
                    group_by.push(j.clone());
                }
                let dir = if o.desc { " DESC" } else { "" };
                // A WITH column of a known type holds only that type or null:
                // its own value is the key (D41).
                if let Some(key) = self.carried_sort_key(&o.expr, &j) {
                    order_cols.push(format!("{key} AS o{i}"));
                    order_by.push(format!("t.o{i}{dir}"));
                    continue;
                }
                // The value is read once, in the inner SELECT (a column already
                // projected when it is the same expression), and the keys are
                // computed over that column above an `OFFSET 0` fence. Computed
                // inside, each key re-evaluated the value — a flattened
                // `to_jsonb(column)` per key per row — and a rank plus a jsonb
                // comparison per pair made `ORDER BY m.p_id` 2-4x slower than a
                // text sort (D41).
                let v = match cols.iter().enumerate().find(|(k, c)| **c == format!("{j} AS c{k}")) {
                    Some((k, _)) => format!("t.c{k}"),
                    None => {
                        order_cols.push(format!("{j} AS o{i}"));
                        format!("t.o{i}")
                    }
                };
                fenced = true;
                order_by.extend(json_sort_keys(&v).into_iter().map(|k| format!("{k}{dir}")));
                continue;
            }
            let sql = match oexpr {
                Expr::Var(v) if projected_name => {
                    names_an_aggregate = alias_is_agg.get(v).copied().unwrap_or(false);
                    alias_sql
                        .get(v)
                        .cloned()
                        .ok_or_else(|| format!("ORDER BY refers to unknown name '{v}'"))?
                }
                _ => self.expr(oexpr, None)?,
            };
            if has_agg && !oexpr.is_aggregate() && !names_an_aggregate && !group_by.contains(&sql) {
                group_by.push(sql.clone());
            }
            order_cols.push(format!("{sql} AS o{i}"));
            order_by.push(format!("t.o{i}{}", if o.desc { " DESC" } else { "" }));
        }

        let from = if self.from.is_empty() {
            String::new()
        } else {
            format!(" FROM {}", self.from.join("\n  "))
        };
        let where_clause = if self.wheres.is_empty() {
            String::new()
        } else {
            format!("\n WHERE {}", self.wheres.join("\n   AND "))
        };
        let group = if group_by.is_empty() {
            String::new()
        } else {
            format!("\n GROUP BY {}", group_by.join(", "))
        };

        let select_list = cols
            .iter()
            .chain(order_cols.iter())
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let distinct = if proj.distinct { "DISTINCT " } else { "" };

        let fence = if fenced { "\n OFFSET 0" } else { "" };
        let inner = format!(
            "SELECT {distinct}{select_list}{from}{where_clause}{group}{fence}"
        );

        let order = if order_by.is_empty() {
            String::new()
        } else {
            format!("\n ORDER BY {}", order_by.join(", "))
        };
        let limit = match &proj.limit {
            Some(e) => format!("\n LIMIT {}", self.expr(e, Some("int8"))?),
            None => String::new(),
        };
        let skip = match &proj.skip {
            Some(e) => format!("\n OFFSET {}", self.expr(e, Some("int8"))?),
            None => String::new(),
        };

        let with = if self.ctes.is_empty() {
            String::new()
        } else {
            format!("WITH RECURSIVE {}\n", self.ctes.join(",\n"))
        };

        // Sorting on keys over a fenced column and keeping a few rows: sort
        // and cut below the projection, so the result row (a jsonb object) is
        // built for the rows kept rather than for every row sorted; the outer
        // ORDER BY only orders those again (D41).
        if fenced && proj.limit.is_some() {
            let inner = format!("SELECT * FROM (\n{inner}\n) t{order}{limit}{skip}");
            return Ok((with, inner, order, names));
        }
        Ok((with, inner, format!("{order}{limit}{skip}"), names))
    }

    fn build_select(&mut self, proj: &Projection) -> CResult<Compiled> {
        let floats = self.out_floats(proj);
        let (with, inner, tail, names) = self.build_core(proj, true)?;
        let with = self.resolve_unlabelled(with);
        let inner = self.resolve_unlabelled(inner);
        let json_pairs: Vec<String> = names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                if let Some(Some(f)) = floats.get(i) {
                    format!("{}, {f}", sql_str(n))
                } else if proj.items.get(i).is_some_and(|it| self.int_sum(&it.expr)) {
                    // A sum of integers is a numeric; outside i64 it is an
                    // overflow (D45), as og__sum and the write path have it.
                    // Here, above the aggregate, a source still receives the
                    // sum itself.
                    format!("{}, (t.c{i})::int8", sql_str(n))
                } else {
                    format!("{}, t.c{i}", sql_str(n))
                }
            })
            .collect();
        Ok(Compiled {
            sql: format!(
                "{with}SELECT {} AS row FROM (\n{inner}\n) t{tail}",
                json_object_sql(&json_pairs)
            ),
            columns: names,
        })
    }

    /// The same projection, left as columns instead of packed into one jsonb
    /// object. `WITH` needs it: the next segment joins against these columns,
    /// and it cannot join against a blob.
    fn build_tabular(&mut self, proj: &Projection) -> CResult<Compiled> {
        let floats = self.out_floats(proj);
        let (with, inner, tail, names) = self.build_core(proj, false)?;
        let with = self.resolve_unlabelled(with);
        let inner = self.resolve_unlabelled(inner);
        // Every column crosses the horizon as jsonb, whatever it was before.
        // The alternative — keeping each column's SQL type — would mean the
        // next segment had to know which of its bindings is a node (jsonb) and
        // which is a count (bigint) before it could compile a comparison. One
        // representation for all of them is what makes the binding after a WITH
        // the same kind of thing as any other scalar binding.
        // A property (`expr_for_output`) and a jsonb scalar binding (UNWIND,
        // an earlier WITH) are jsonb already; wrapping them again copied every
        // value once more (D41).
        let is_json = |i: usize| {
            !proj.items.iter().any(|it| matches!(it.expr, Expr::Star))
                && proj.items.get(i).is_some_and(|it| match &it.expr {
                    Expr::Prop(..) => !self.float_typed(&it.expr),
                    Expr::Param(_) => true,
                    Expr::Var(v) => matches!(self.binds.get(v),
                        Some(Bind::Scalar { sql }) if !matches!(self.sql_typed_scalars.get(sql), Some(None))),
                    _ => false,
                })
        };
        let projected: Vec<String> = names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                if is_json(i) {
                    format!("t.c{i} AS {}", quote_ident(n))
                } else if let Some(Some(f)) = floats.get(i) {
                    if f.starts_with("og__float_json(") {
                        format!("{f} AS {}", quote_ident(n))
                    } else {
                        format!("to_jsonb({f}) AS {}", quote_ident(n))
                    }
                } else {
                    format!("to_jsonb(t.c{i}) AS {}", quote_ident(n))
                }
            })
            .collect();
        Ok(Compiled {
            sql: format!(
                "{with}SELECT {} FROM (\n{inner}\n) t{tail}",
                projected.join(", ")
            ),
            columns: names,
        })
    }

    // ----------------------------------------------------------------------
    // Patterns
    // ----------------------------------------------------------------------

    pub fn compile_pattern(&mut self, p: &Pattern, optional: bool) -> CResult<()> {
        if optional {
            self.notes.push("OPTIONAL MATCH compiled as LEFT JOIN LATERAL".into());
        }
        let mut prev_node: Option<String> = None;
        let mut pending_rel: Option<&RelPat> = None;
        let mut hop_exprs: Vec<String> = Vec::new();
        // For a path variable (D47): which hops are variable-length, and the
        // path's node ids as pieces of a jsonb array — a node's own id, or
        // the nodes a variable-length hop walked through to its end.
        let mut hop_var: Vec<bool> = Vec::new();
        let mut path_nodes: Vec<(String, bool)> = Vec::new();
        let mut path_parts: Vec<PathPart> = Vec::new();

        // `MATCH p = (a)-[*1..3]->(b)` binds the paths themselves, so this
        // pattern must enumerate them however multiplicity-blind the RETURN is.
        let outer_reachability = self.reachability_only;
        if p.path_var.is_some() {
            self.reachability_only = false;
        }

        // Variables bound before this pattern: an anchor, as opposed to a node
        // this same pattern binds on its way.
        let pre_bound: Vec<String> = self.binds.keys().cloned().collect();
        let outer_fence = self.hop_fence;
        let anchors = self.anchors(p);
        self.hop_fence = self.fence_chain(p, &anchors);
        for (idx, elem) in p.elems.iter().enumerate() {
            match elem {
                PatElem::Node(np) => {
                    let mark = self.from.len();
                    let inferred = self.infer_virtual_label(p, idx, np);
                    let np = inferred.as_ref().unwrap_or(np);
                    self.unlabelled_lookup = self.unlabelled_is_lookup(p, idx, np, &pre_bound);
                    let bound = self.bind_node(np, optional);
                    self.unlabelled_lookup = false;
                    let alias = bound?;
                    let node_join_added =
                        self.from.len() > mark && !std::mem::take(&mut self.rebound_ahead);
                    if let (Some(prev), Some(rel)) = (prev_node.clone(), pending_rel.take()) {
                        let hop = self.join_rel(&prev, rel, &alias, optional)?;
                        if p.path_var.is_some() {
                            hop_var.push(rel.range.is_some());
                            path_nodes.push(match rel.range {
                                Some(_) => (trail_nodes_sql(&format!("{prev}.id"), &hop, &self.trail_edges(rel)), true),
                                None => (format!("{alias}.id"), false),
                            });
                            path_parts.push(match rel.range {
                                Some(_) => PathPart::Walk { start: prev.clone(), hop: hop.clone(), rel: rel.clone() },
                                None => PathPart::Node(alias.clone()),
                            });
                        }
                        hop_exprs.push(hop);
                        // The node is constrained by the hop that reaches it, so
                        // its join has to come *after* the hop's — otherwise the
                        // predicate cannot be an ON condition and the node joins
                        // to everything. Only matters under OPTIONAL MATCH,
                        // where predicates live in ON rather than WHERE.
                        if node_join_added && mark > 0 && self.from.len() > mark + 1 {
                            self.move_join_to_end(mark);
                        }
                    }
                    if prev_node.is_none() && p.path_var.is_some() {
                        path_nodes.push((format!("{alias}.id"), false));
                        path_parts.push(PathPart::Node(alias.clone()));
                    }
                    prev_node = Some(alias);
                }
                PatElem::Rel(rp) => pending_rel = Some(rp),
            }
        }

        if let Some(pv) = &p.path_var {
            let expr = if hop_exprs.is_empty() {
                "'[]'::jsonb".to_string()
            } else if !hop_var.contains(&true) {
                json_array_sql(&hop_exprs)
            } else {
                // A variable-length hop's value is the array of the
                // relationships it walked: spliced in, not nested (E22:
                // `[[e1, e2]]` had length 1).
                let parts: Vec<(String, bool)> = hop_exprs.iter().cloned().zip(hop_var.iter().copied()).collect();
                jsonb_concat_sql(&parts)
            };
            let mut nodes = jsonb_concat_sql(&path_nodes);
            // An OPTIONAL MATCH that matched nothing binds the path to null
            // (E30: its hops came out as `[null]`, of length 1).
            if optional {
                let missing: Vec<String> = if hop_exprs.is_empty() {
                    path_nodes.iter().map(|(n, _)| format!("{n} IS NULL")).collect()
                } else {
                    hop_exprs.iter().map(|h| format!("{h} IS NULL")).collect()
                };
                let missing = missing.join(" OR ");
                nodes = format!("(CASE WHEN {missing} THEN NULL ELSE {nodes} END)");
                let expr = format!("(CASE WHEN {missing} THEN NULL ELSE {expr} END)");
                self.path_value_parts.insert(nodes.clone(), (path_parts, Some(missing)));
                self.binds.insert(pv.clone(), Bind::Path { hops_expr: expr, nodes_expr: Some(nodes) });
            } else {
                self.path_value_parts.insert(nodes.clone(), (path_parts, None));
                self.binds.insert(pv.clone(), Bind::Path { hops_expr: expr, nodes_expr: Some(nodes) });
            }
        }
        self.reachability_only = outer_reachability;
        if !anchors.is_empty() {
            // Where each node of the pattern comes from, for a later pattern
            // that starts there; past a variable-length hop, nothing.
            let mut hops = 0;
            for e in &p.elems {
                match e {
                    PatElem::Node(NodePat { var: Some(v), .. }) => {
                        let these = anchors.iter().map(|a| Anchor { base: a.base.clone(), hops: a.hops + hops });
                        match self.anchored_vars.iter_mut().find(|(n, _)| n == v) {
                            Some((_, list)) => list.extend(these),
                            None => self.anchored_vars.push((v.clone(), these.collect())),
                        }
                    }
                    PatElem::Rel(r) if r.range.is_none() => hops += 1,
                    PatElem::Rel(_) => break,
                    _ => {}
                }
            }
        }
        self.hop_fence = outer_fence;
        Ok(())
    }

    /// What pattern `p`'s first node — where its hops are driven from — is
    /// anchored by, read off the query alone: an id pinned in the clause's
    /// WHERE, inline properties, or a variable an earlier anchored pattern
    /// bound. Empty when nothing: a start that is only a label, or a filter
    /// the WHERE puts on it, is a scan, and there the hash join the planner
    /// picks is right.
    fn anchors(&self, p: &Pattern) -> Vec<Anchor> {
        let Some(PatElem::Node(np)) = p.elems.first() else { return Vec::new() };
        let mut out = Vec::new();
        if let Some(v) = &np.var {
            if self.pinned_vars.contains(v) {
                out.push(Anchor { base: std::rc::Rc::new(AnchorBase::Id), hops: 0 });
            }
            if let Some((_, list)) = self.anchored_vars.iter().find(|(n, _)| n == v) {
                out.extend(list.iter().cloned());
            }
        }
        if !np.props.is_empty() {
            let base = if !np.labels.is_empty() {
                Some(AnchorBase::Labels(np.labels.clone(), np.props.clone()))
            } else {
                match np.var.as_ref().and_then(|v| self.binds.get(v)) {
                    Some(Bind::Node { tid: Some(t), .. }) => Some(AnchorBase::Typed(*t, np.props.clone())),
                    _ => None,
                }
            };
            out.extend(base.map(|b| Anchor { base: std::rc::Rc::new(b), hops: 0 }));
        }
        out
    }

    /// Fence the fixed hops of pattern `p` (`join_rel`, D26)? When it has at
    /// least two — one hop is one join, nothing to reorder — the fan-out
    /// from one anchor row (average out-degree to the power of the hops)
    /// stays under [`FENCE_ROWS`] (without statistics: up to three hops,
    /// the first chain long enough to be split by join_collapse_limit), and
    /// one of its anchors is expected to match at most
    /// [`FENCE_ANCHOR_ROWS`]. Decided cheapest first, stopping at the first
    /// answer: nothing is read for a pattern that cannot be fenced, an id
    /// pin costs nothing, and the catalog and statistics are asked last
    /// (`anchor::inline_rows`).
    fn fence_chain(&self, p: &Pattern, anchors: &[Anchor]) -> bool {
        let hops = fixed_hops(p);
        if hops < 2 || anchors.is_empty() {
            return false;
        }
        let deg = avg_out_degree();
        let chain_ok = match deg {
            Some(d) => d.powi(hops) <= FENCE_ROWS,
            None => hops <= 3,
        };
        if !chain_ok {
            return false;
        }
        let fan = |a: &Anchor| match (a.hops, deg) {
            (0, _) => Some(1.0),
            (h, Some(d)) => Some(d.powi(h)),
            (_, None) => None,
        };
        let mut order: Vec<&Anchor> = anchors.iter().collect();
        order.sort_by_key(|a| !matches!(*a.base, AnchorBase::Id));
        order.into_iter().any(|a| {
            let Some(f) = fan(a).filter(|f| *f <= FENCE_ANCHOR_ROWS) else { return false };
            let rows = match &*a.base {
                AnchorBase::Id => Some(1.0),
                AnchorBase::Typed(t, props) => super::anchor::inline_rows(*t, props),
                AnchorBase::Labels(labels, props) => labels
                    .iter()
                    .filter_map(|l| types::try_type_id(self.gid, l))
                    .filter_map(|t| super::anchor::inline_rows(t, props))
                    .reduce(f64::min),
            };
            rows.is_some_and(|r| r.max(1.0) * f <= FENCE_ANCHOR_ROWS)
        })
    }

    /// Resolve a label set, reporting separately whether it can match at all.
    /// Callers decide what "cannot match" means where they stand: an empty
    /// result for a plain MATCH, a row of NULLs under OPTIONAL MATCH.
    ///
    /// The third part, when present, is the only types a node may have: for
    /// labels on different chains (`(n:A:D)`, D47) the types under every
    /// label, of which the second part's type is a supertype. `None` when the
    /// type and its subtypes are exactly the nodes that match.
    fn resolve_label_match(&mut self, labels: &[String]) -> CResult<(Option<i32>, bool, Option<Vec<i32>>)> {
        match types::resolve_label_set(self.gid, &self.graph, labels)? {
            types::LabelMatch::Any => Ok((None, true, None)),
            types::LabelMatch::Type(t) => Ok((Some(t), true, None)),
            types::LabelMatch::Nothing => Ok((None, false, None)),
            types::LabelMatch::Several(ids) => Ok(self.common_subtypes(&ids)),
        }
    }

    /// The types under every one of `ids` (labels on different chains). One
    /// type the rest are all under stands for the set, exactly as the label of
    /// a chain does: `(n:A:D)` with only `C` (and its subtypes) under both
    /// compiles as `(n:C)`. Several such types: the first label's type, kept
    /// to the list. None: nothing matches. The hierarchy is part of the schema
    /// version the compiled SQL is cached under.
    fn common_subtypes(&self, ids: &[i32]) -> (Option<i32>, bool, Option<Vec<i32>>) {
        let common: Vec<i32> = self
            .subtypes_of(ids[0])
            .into_iter()
            .filter(|c| ids[1..].iter().all(|o| self.is_subtype_of(*c, *o)))
            .collect();
        let tops: Vec<i32> = common
            .iter()
            .copied()
            .filter(|m| !common.iter().any(|c| c != m && self.is_subtype_of(*m, *c)))
            .collect();
        match tops.as_slice() {
            [] => (None, false, None),
            [m] => (Some(*m), true, None),
            _ => (Some(ids[0]), true, Some(common)),
        }
    }

    fn bind_node(&mut self, np: &NodePat, optional: bool) -> CResult<String> {
        // Nothing can be LEFT JOINed onto an empty FROM list; the first
        // relation in the query is always plain.
        let optional = optional && !self.from.is_empty();
        // A variable that arrived as jsonb — yielded by a procedure, or carried
        // through WITH or UNWIND — can still anchor a pattern. Look its node
        // up by identifier and it becomes an ordinary node binding from here on.
        //
        // The lookup is fenced (`OFFSET 0`, D39): one index probe per row, in
        // this graph only, and only then does the planner see the row. What
        // the role may see is `og_node`'s own row policy (D2: a row of an RLS
        // type only where the type's table shows it to the role); the extra
        // per-type check of `visible` would cost a catalog query per compile
        // (0.1 ms) for no row it does not already drop. Unfenced, `og_node`
        // was a plain join: the planner could scan all of it, every graph's
        // nodes, and evaluate a property predicate (`og__node_prop`) on each,
        // which for an ordinary role is "permission denied" on another
        // graph's table, and an `_id` from another graph matched.
        //
        // The variable is bound already, so the lookup is no part of what an
        // OPTIONAL MATCH matches: it stays outside the clause's joins and
        // ahead of them, and a row the clause does not match keeps the node
        // rather than getting a null in its place (as D32 did for a bound
        // node variable).
        if let Some(v) = &np.var {
            if let Some(Bind::Scalar { sql }) = self.binds.get(v).cloned() {
                let alias = self.fresh("n");
                // The id is computed in a fenced subquery of its own: written
                // as `_n.id = ((p) ->> '_id')::int8` it is not leakproof, so
                // under `og_node`'s row-level policy it could not be an index
                // condition and each probe was a scan of `og_node` (minutes
                // for 20,000 rows). `_n.id = _k.id` is.
                //
                // A column a WITH of this statement filled from a node a
                // pattern bound needs no lookup at all: that node is in this
                // graph, and visible to the role — its row came through the
                // same policies, in the same statement and snapshot, and its
                // properties are already in the row. The lookup would answer
                // what is known, at 1 µs a row (4 µs under `og_node`'s
                // policy). The type is the identifier's (`id::id_type`, a
                // node cannot change type). A null node (an OPTIONAL MATCH
                // that found nothing) still gives no row.
                let rel = if self.carried_nodes.contains(&sql) {
                    format!(
                        "(SELECT _k.id, {} AS type_id \
                          FROM (SELECT (({sql}) ->> '_id')::int8 AS id OFFSET 0) _k \
                          WHERE _k.id IS NOT NULL) {alias}",
                        types::id_type_sql("_k.id")
                    )
                } else {
                    format!(
                        "(SELECT _n.* FROM (SELECT (({sql}) ->> '_id')::int8 AS id OFFSET 0) _k \
                          JOIN og_data.og_node _n ON _n.id = _k.id \
                          JOIN og_catalog.type _t ON _t.type_id = _n.type_id \
                          WHERE _t.graph_id = {} \
                          OFFSET 0) {alias}",
                        self.gid
                    )
                };
                let ahead = self.optional.as_ref().and_then(|s| s.joins.iter().map(|(_, i)| *i).min());
                if self.from.is_empty() {
                    self.from.push(rel);
                } else if self.optional.is_some() {
                    let entry = format!("LEFT JOIN LATERAL {rel} ON true");
                    match ahead {
                        Some(at) => {
                            self.from.insert(at, entry);
                            for (_, i) in self.optional.as_mut().unwrap().joins.iter_mut() {
                                *i += 1;
                            }
                            self.rebound_ahead = true;
                        }
                        None => self.from.push(entry),
                    }
                } else {
                    self.from.push(format!("CROSS JOIN LATERAL {rel}"));
                }
                self.guard_untyped_nodes();
                self.binds.insert(v.clone(), Bind::Node { alias: alias.clone(), tid: None });
                if !np.labels.is_empty() {
                    let (want, matchable, only) = self.resolve_label_match(&np.labels)?;
                    if !matchable {
                        self.constrain("false".into());
                    } else if let Some(w) = want {
                        // The type and its descendants, listed now: per row,
                        // `og_is_subtype` is a catalog query (about 70 µs —
                        // 1.5 s of a 20,000-row re-match). The hierarchy is
                        // part of the schema version the compiled SQL is
                        // cached under.
                        let ids = only.unwrap_or_else(|| self.subtypes_of(w));
                        let list = ids.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(",");
                        self.constrain(format!("{alias}.type_id = ANY('{{{list}}}'::int4[])"));
                    }
                }
                self.push_prop_filters(&alias, None, &np.props)?;
                return Ok(alias);
            }
        }

        // Re-using an existing variable: reuse its alias, do not join again.
        if let Some(v) = &np.var {
            if let Some(Bind::Node { alias, tid }) = self.binds.get(v).cloned() {
                if !np.labels.is_empty() {
                    let (want, matchable, only) = self.resolve_label_match(&np.labels)?;
                    if !matchable {
                        self.constrain("false".into());
                    } else if let Some(w) = want {
                        // Nothing to check when the node's type is under the
                        // labels already. Else its type must be one that is:
                        // a subtype (`MATCH (n:A) MATCH (n:B)`, B under A),
                        // or, for labels on different chains, one under all
                        // of them (D47; both matched nothing, and an
                        // unlabelled node was not checked at all).
                        let covered = tid.is_some_and(|t| match &only {
                            Some(ids) => ids.contains(&t),
                            None => self.is_subtype_of(t, w),
                        });
                        if !covered {
                            let ids = only.unwrap_or_else(|| self.subtypes_of(w));
                            if ids.is_empty() {
                                self.constrain("false".into());
                            } else {
                                let list = ids.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(",");
                                self.constrain(format!("{alias}.type_id = ANY('{{{list}}}'::int4[])"));
                            }
                        }
                    }
                }
                self.push_prop_filters(&alias, tid, &np.props)?;
                return Ok(alias);
            }
        }

        let (tid, matchable, only) = self.resolve_label_match(&np.labels)?;
        let alias = self.fresh("n");
        let rel = match tid {
            Some(t) => views::ensure_view(t, false),
            None if self.unlabelled_lookup => {
                // 상류가 더한 가드 — 미라벨 패턴에도 시간 제약을 건다(spec 013).
                self.guard_untyped_nodes();
                // Read per id: the shared `og_node`, properties through
                // `og_node_json`. An unlabelled scan still belongs to one
                // graph. `og_node` is shared across graphs — the graph lives
                // in `type_id` — so without the graph filter the pattern reads
                // every graph's nodes, and `session(database=…)` stops
                // isolating anything.
                let vis = self
                    .visible("_n.id", "_n.type_id")
                    .map(|p| format!(" AND {p}"))
                    .unwrap_or_default();
                self.id_lookups.insert(alias.clone(), !vis.is_empty());
                format!(
                    "(SELECT _n.* FROM og_data.og_node _n \
                      JOIN og_catalog.type _t ON _t.type_id = _n.type_id \
                      WHERE _t.graph_id = {}{vis})",
                    self.gid
                )
            }
            None => {
                // 상류가 더한 가드 — 미라벨 패턴에도 시간 제약을 건다(spec 013).
                self.guard_untyped_nodes();
                // The relation is written once the statement is assembled and
                // it is known what the query reads of the node — see
                // `unlabelled_union`. One graph's types only, so the pattern
                // never reads another graph's nodes.
                self.unlabelled.borrow_mut().insert(alias.clone(), UnlabelledNeeds::default());
                unlabelled_token(&alias)
            }
        };

        // An unmatchable label empties this binding only. Under OPTIONAL MATCH
        // that means NULLs on the join, not a query that returns nothing.
        let on = if matchable { "true" } else { "false" };
        let join = if self.from.is_empty() {
            if !matchable {
                self.constrain("false".into());
            }
            format!("{rel} {alias}")
        } else if optional {
            format!("LEFT JOIN {rel} {alias} ON {on}")
        } else {
            if !matchable {
                self.constrain("false".into());
            }
            format!("CROSS JOIN {rel} {alias}")
        };
        self.from.push(join);
        self.note_optional_join(&alias);
        // Labels on different chains: the view of the first, kept to the
        // types under all of them (D47).
        if let Some(ids) = only {
            let list = ids.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(",");
            self.constrain(format!("{alias}.type_id = ANY('{{{list}}}'::int4[])"));
        }

        self.alias_tid.insert(alias.clone(), tid);
        if let Some(v) = &np.var {
            self.binds.insert(v.clone(), Bind::Node { alias: alias.clone(), tid });
        }
        self.push_prop_filters(&alias, tid, &np.props)?;
        Ok(alias)
    }

    /// The single relationship type of a hop, when it is a virtual one.
    fn virtual_rel_of(&self, rel: &RelPat) -> Option<(i32, crate::fabric::VirtualRel)> {
        if rel.types.len() != 1 {
            return None;
        }
        let rtid = types::try_type_id(self.gid, &rel.types[0])?;
        crate::fabric::virtual_rel(rtid).map(|v| (rtid, v))
    }

    /// `MATCH (s:Supplier)<-[:ORDERED_FROM]-(po)` — the unlabelled end of a
    /// virtual hop has only one type it can be, and without that type there are
    /// no columns to join on. Stored adjacency does not need this; a join does.
    fn infer_virtual_label(&self, p: &Pattern, idx: usize, np: &NodePat) -> Option<NodePat> {
        if !np.labels.is_empty() {
            return None;
        }
        if let Some(v) = &np.var {
            if self.binds.contains_key(v) {
                return None;
            }
        }
        // As the far end of the previous hop, then as the near end of the next.
        let sides = [
            (idx.checked_sub(1).and_then(|i| p.elems.get(i)), true),
            (p.elems.get(idx + 1), false),
        ];
        for (elem, is_far_end) in sides {
            let Some(PatElem::Rel(rel)) = elem else { continue };
            let Some((_, v)) = self.virtual_rel_of(rel) else { continue };
            let tid = match (&rel.dir, is_far_end) {
                (Dir::Out, true) | (Dir::In, false) => v.dst_type,
                (Dir::In, true) | (Dir::Out, false) => v.src_type,
                (Dir::Both, _) => continue,
            };
            let name = types::try_type_name(tid)?;
            let mut out = np.clone();
            out.labels = vec![name];
            return Some(out);
        }
        None
    }

    /// A hop over a virtual relationship is a join on the declared keys: no
    /// adjacency is read, so neither end has to be stored here. With both ends
    /// on the same foreign server the planner can send the join itself there.
    fn join_virtual_rel(
        &mut self,
        from_alias: &str,
        rel: &RelPat,
        to_alias: &str,
        rtid: i32,
        v: crate::fabric::VirtualRel,
    ) -> CResult<String> {
        let rname = &rel.types[0];
        if rel.range.is_some() {
            return Err(format!(
                "virtual relationship '{rname}' cannot be traversed with a variable length yet"
            ));
        }
        if !rel.props.is_empty() {
            return Err(format!("virtual relationship '{rname}' has no properties to match"));
        }
        let ft = self.alias_tid.get(from_alias).copied().flatten();
        let tt = self.alias_tid.get(to_alias).copied().flatten();
        let is = |t: Option<i32>, want: i32| {
            t.map_or(false, |t| t == want || crate::catalog::labeling::og_is_subtype(t, want))
        };
        let forward = match rel.dir {
            Dir::Out => true,
            Dir::In => false,
            Dir::Both => is(ft, v.src_type) && is(tt, v.dst_type),
        };
        let (s_alias, s_tid, d_alias, d_tid) = if forward {
            (from_alias, ft, to_alias, tt)
        } else {
            (to_alias, tt, from_alias, ft)
        };
        if s_tid.is_none() || d_tid.is_none() {
            return Err(format!(
                "virtual relationship '{rname}' needs both ends labelled — it is a join on their keys"
            ));
        }
        if !is(s_tid, v.src_type) || !is(d_tid, v.dst_type) {
            // Wrong endpoint types: the relationship cannot exist between them.
            self.constrain("false".into());
        }
        let (lhs, _) = self.prop_sql(s_alias, s_tid, &v.src_prop);
        let (rhs, _) = self.prop_sql(d_alias, d_tid, &v.dst_prop);
        self.constrain(format!("{lhs} = {rhs}"));
        self.notes.push(format!(
            "'{rname}' is virtual: compiled as the join {lhs} = {rhs}, no adjacency read"
        ));

        let rel_json = format!(
            "jsonb_build_object('_id', og_make_id(0, {rtid}, \
             hashtextextended({s_alias}.id::text || ':' || {d_alias}.id::text, 0) & {mask}), \
             '_type', {tn}, '_src', {s_alias}.id, '_dst', {d_alias}.id)",
            mask = (1_i64 << 36) - 1,
            tn = sql_str(rname),
        );
        if let Some(var) = &rel.var {
            self.binds.insert(var.clone(), Bind::Scalar { sql: rel_json.clone() });
        }
        Ok(rel_json)
    }

    fn push_prop_filters(
        &mut self,
        alias: &str,
        tid: Option<i32>,
        props: &[(String, Expr)],
    ) -> CResult<()> {
        for (k, v) in props {
            let (lhs, ty) = self.prop_sql(alias, tid, k);
            let json = ty.is_none() && tid.is_some();
            let lhs = if json && self.is_merge_slot(v) { self.prop_sql_json(alias, tid, k) } else { lhs };
            let lit = match self.merge_slot(v, ty.as_deref(), json) {
                Some(Ok(rhs)) => {
                    self.constrain(format!("{lhs} = {rhs}"));
                    continue;
                }
                Some(Err(lit)) => Some(lit),
                None => None,
            };
            let v = lit.as_ref().unwrap_or(v);
            // An undeclared property has no SQL type to read the value at:
            // compare the JSON values, as `WHERE n.k = v` does (D33). Read as
            // text it met an integer as `text = integer`, and `{k: 1}` matched
            // a stored '1'.
            if ty.is_none() {
                // A filter, so NULL and false are alike: an unlabelled node's
                // branch reads the property as the constant's kind (D41).
                if let Some((view, c)) = self.unlabelled_view_const(alias, tid, k, v) {
                    self.constrain(format!("{view} = {c}"));
                    continue;
                }
                let lj = self.prop_sql_json(alias, tid, k);
                let rj = self.as_json(v)?;
                self.constrain(format!("{lj} = {rj}"));
                continue;
            }
            // `{x: '1'}` on a bigint column matches nothing, as `x = '1'` does.
            if ty.as_deref().and_then(col_kind).is_some_and(|k| lit_kind(v).is_some_and(|lk| kinds_clash(k, lk))) {
                self.constrain(format!("(CASE WHEN {lhs} IS NOT NULL THEN false END)"));
                continue;
            }
            // A value typed at run time (D48): see `column_vs_dynamic`.
            if let Some(t) = ty.as_deref().filter(|_| self.dynamic_value(v) && !self.untyped_prop(v)) {
                if let Some(s) = self.dynamic_vs_column(&lhs, t, v, BinOp::Eq, true)? {
                    self.constrain(s);
                    continue;
                }
            }
            let rhs = self.expr(v, ty.as_deref())?;
            self.constrain(format!("{lhs} = {rhs}"));
            if let Some(f) = self.unwound_list_filter(&lhs, ty.as_deref(), v) {
                self.constrain(f);
            }
        }
        Ok(())
    }

    /// A MERGE key slot (D47): the write path compiles a row's MERGE lookup
    /// once per statement with each key value as a parameter, run through a
    /// kept plan for every row. Where the literal compares with the column
    /// as a value of its own SQL type — a whole number (int8) against an
    /// integer, numeric or float8 column, a float (float8) against a number
    /// column, a boolean against bool, a string
    /// against text or a date/time type (read at that type) — the parameter
    /// is read at that same type, so PostgreSQL picks the same operator and
    /// the answer is the literal's: `Ok(rhs)`. Elsewhere (an undeclared
    /// property, a kind that never compares) the literal is compiled as
    /// before: `Err(literal)`. None: `v` is no slot.
    ///
    /// `json`: the property is not declared on the element's type, so the
    /// caller compares JSON values, its stored `__ext` value with the
    /// literal's (D33); the slot is that same JSON value (D48: such a key
    /// compiled its lookup for every row).
    fn merge_slot(&mut self, v: &Expr, ty: Option<&str>, json: bool) -> Option<Result<String, Expr>> {
        let Expr::Param(p) = v else { return None };
        let lit = self.merge_slots.get(p)?.clone();
        if json {
            // A sub-select: the scan this filters reads `__ext` for every
            // row, and the value is taken out of the parameters once per
            // lookup, not once per row scanned (a kept plan is generic).
            self.merge_slot_uses.0 += 1;
            return Some(Ok(format!("(SELECT {PARAM} -> {})", sql_str(p))));
        }
        let kind = ty.and_then(col_kind);
        let at = match (&lit, kind, ty) {
            // int4 or int8 as written; either compares as a whole number
            // with these (float4 is left out: no int = float4 operator).
            (Expr::Lit(Lit::Int(_)), _, Some("int2" | "int4" | "int8" | "numeric" | "float8")) => Some("int8"),
            (Expr::Lit(Lit::Float(_)), Some("number"), _) => Some("float8"),
            (Expr::Lit(Lit::Bool(_)), Some("boolean"), _) => Some("bool"),
            (Expr::Lit(Lit::Str(_)), Some("string" | "temporal"), Some(t)) => Some(t),
            _ => None,
        };
        match at {
            Some(t) => {
                self.merge_slot_uses.0 += 1;
                Some(Ok(format!("({PARAM} ->> {})::{t}", sql_str(p))))
            }
            None => {
                self.merge_slot_uses.1 += 1;
                Some(Err(lit))
            }
        }
    }

    /// Is `v` a MERGE key slot ([`Compiler::merge_slot`])?
    fn is_merge_slot(&self, v: &Expr) -> bool {
        matches!(v, Expr::Param(p) if self.merge_slots.contains_key(p))
    }

    /// An unlabelled node pattern scans the node registry, which holds only
    /// what exists now. In a graph with temporal node types that cannot answer
    /// a point-in-time query, so it refuses to (spec 013 FR-010).
    fn guard_untyped_nodes(&mut self) {
        if !self.temporal_types('n').is_empty() {
            self.constrain("og_require_current('an unlabelled node pattern')".into());
        }
    }

    /// Join a relationship. Returns a jsonb expression describing the hop, used
    /// when the pattern binds a path variable.
    fn join_rel(
        &mut self,
        from_alias: &str,
        rel: &RelPat,
        to_alias: &str,
        optional: bool,
    ) -> CResult<String> {
        if let Some((rtid, v)) = self.virtual_rel_of(rel) {
            return self.join_virtual_rel(from_alias, rel, to_alias, rtid, v);
        }
        let etypes = if rel.types.is_empty() {
            None
        } else {
            // A relationship type nobody has written yet simply contributes no
            // ids; the hop then finds no neighbours. That keeps an inner MATCH
            // empty and leaves an OPTIONAL MATCH with its NULLs, which is what
            // Cypher does — and is why this must not push a global `false`.
            let mut ids = Vec::new();
            for t in &rel.types {
                if let Some(tid) = types::try_type_id(self.gid, t) {
                    ids.extend(self.subtypes_of(tid));
                }
            }
            ids.sort_unstable();
            ids.dedup();
            Some(ids)
        };
        let etype_pred = match &etypes {
            Some(ids) => format!(
                "ARRAY[{}]::int4[]",
                ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
            ),
            None => "NULL::int4[]".to_string(),
        };
        let dir_lit = match rel.dir {
            Dir::Out => "'o'",
            Dir::In => "'i'",
            Dir::Both => "'b'",
        };

        // Temporal relation types this hop may cross. Their adjacency segments
        // know only the present, so a hop reads them from the edge tables —
        // current and history, filtered to the session's instant (spec 013).
        let temporal_rels: Vec<i32> = match &etypes {
            // The graph's temporal relationship types, kept between compiles
            // (D48; two catalog queries per type before).
            Some(ids) => {
                let te = self.temporal_types('e');
                ids.iter().copied().filter(|t| te.contains(t)).collect()
            }
            None => self.temporal_types('e'),
        };

        if let Some((min, upper)) = rel.range {
            // No upper bound written (`*`, `*n..`): walk to og.max_var_length
            // and say so when there was more beyond it. An explicit bound is
            // the user's own and is neither capped nor reported.
            let (max, capped) = match upper {
                Some(m) => (m, false),
                None => (self.max_var_length.max(min), true),
            };
            let capped = capped && self.have_cut_probe();
            if !temporal_rels.is_empty() {
                self.constrain(
                    "og_require_current('variable-length traversal over a temporal relationship type')"
                        .into(),
                );
            }
            let w = self.fresh("vl");
            let joiner = if optional { "LEFT JOIN LATERAL" } else { "CROSS JOIN LATERAL" };
            let on = if optional { " ON true" } else { "" };
            // `og_vlp` enumerates trails, so it produces degree^k rows and can
            // bind a path. When nobody can observe the multiplicity — no path
            // or relationship variable, and a projection that collapses
            // duplicates — the same answer comes out of a BFS that visits each
            // node once, and the cost stops being exponential in the depth.
            // `min > 1` is where the two functions stop meaning the same thing.
            // `og_vlp` enumerates trails, so it answers "is there a walk whose
            // length falls in [min, max]". `og_reach` visits each node once and
            // emits it at its *shortest* distance, so a node one hop away that
            // is also reachable in three is marked visited at depth 1, never
            // emitted, and never reconsidered — the rewrite silently drops it.
            // The regression suite only ever writes `*1..k`, which is why this
            // has never been observed. Reachability is an optimisation, and an
            // optimisation that changes the answer is not one.
            // Under row-level security the walk must not pass through a node
            // the role cannot see. og_vlp and og_reach check nothing (og_adj's
            // read policy hides only the segments *of* a hidden node, so they
            // would still step onto one). og__trails and og__reach check each
            // level's new nodes against their type tables, as the calling
            // role, one query per RLS type; where those helpers are missing
            // (SQL older than the library) the hop is written out as a
            // recursive CTE with a visibility check on every node it steps
            // onto.
            let reach = rel.var.is_none()
                && min <= 1
                && self.reachability_only
                && prefer_reachability(max);
            let rls_vis = self.visible("u.nbr", "og_id_type(u.nbr)");
            if rls_vis.is_some() && self.have_rls_walkers() {
                let f = if reach { "og__reach" } else { "og__trails" };
                self.notes.push(format!(
                    "variable-length hop walked by {f}: row-level security checked per level, \
                     as the calling role"
                ));
                self.from.push(format!(
                    "{joiner} {f}({from_alias}.id, {etype_pred}, {dir_lit}::\"char\", {min}, {max}, {capped}) {w}{on}"
                ));
                self.note_optional_join(&w);
                self.constrain(format!("{to_alias}.id = {w}.node"));
                if let Some(v) = &rel.var {
                    self.bind_rel_list(v, &w, rel);
                }
                return Ok(format!("to_jsonb({w}.path)"));
            }
            if let Some(vis) = rls_vis {
                let dir_cond = if rel.dir == Dir::Both {
                    String::new()
                } else {
                    format!(" AND a.dir = {dir_lit}::\"char\"")
                };
                let type_cond = match &etypes {
                    Some(_) => format!(" AND a.etype = ANY({etype_pred})"),
                    None => String::new(),
                };
                self.notes.push(
                    "variable-length hop checks row-level security on every node it visits"
                        .to_string(),
                );
                self.from.push(format!(
                    "{joiner} (WITH RECURSIVE walk(node, depth, path) AS ( \
                       SELECT {from_alias}.id, 0, ARRAY[]::int8[] \
                     UNION ALL \
                       SELECT u.nbr, w.depth + 1, w.path || u.eid FROM walk w \
                         JOIN og_data.og_adj a ON a.src = w.node{dir_cond}{type_cond} \
                        CROSS JOIN LATERAL unnest(a.nbr, a.eid) AS u(nbr, eid) \
                        WHERE w.depth < {max} AND NOT (u.eid = ANY (w.path)) AND {vis}) \
                     SELECT node, depth, path FROM walk WHERE depth >= {min} AND depth <= {max}) {w}{on}"
                ));
                self.note_optional_join(&w);
                self.constrain(format!("{to_alias}.id = {w}.node"));
                if capped {
                    self.constrain(Self::cut_probe(&w, max, &etype_pred, dir_lit));
                }
                if let Some(v) = &rel.var {
                    self.bind_rel_list(v, &w, rel);
                }
                return Ok(format!("to_jsonb({w}.path)"));
            }
            if reach {
                self.notes.push(format!(
                    "variable-length hop compiled as reachability (og_reach): \
                     no path is observable, so trails are not enumerated"
                ));
                // og__reach is og_reach that also reports a cut at the cap.
                let f = if capped { "og__reach" } else { "og_reach" };
                let tail = if capped { ", true" } else { "" };
                self.from.push(format!(
                    "{joiner} {f}({from_alias}.id, {etype_pred}, {dir_lit}::\"char\", {min}, {max}{tail}) {w}{on}"
                ));
            } else {
                self.from.push(format!(
                    "{joiner} og_vlp({from_alias}.id, {etype_pred}, {dir_lit}::\"char\", {min}, {max}) {w}{on}"
                ));
            }
            self.note_optional_join(&w);
            self.constrain(format!("{to_alias}.id = {w}.node"));
            if capped && !reach {
                self.constrain(Self::cut_probe(&w, max, &etype_pred, dir_lit));
            }
            if let Some(v) = &rel.var {
                self.bind_rel_list(v, &w, rel);
            }
            return Ok(format!("to_jsonb({w}.path)"));
        }

        let a = self.fresh("adj");
        let u = self.fresh("u");
        let joiner = if optional { "LEFT JOIN LATERAL" } else { "CROSS JOIN LATERAL" };
        let on = if optional { " ON true" } else { "" };
        let type_pred = match &etypes {
            Some(_) => format!(" AND {a}.etype = ANY({etype_pred})"),
            None => String::new(),
        };
        let dir_pred = match rel.dir {
            Dir::Both => format!("{a}.dir IN ('o','i')"),
            _ => format!("{a}.dir = {dir_lit}::\"char\""),
        };
        // From an anchored start, `OFFSET 0` keeps the hop a subquery the
        // planner cannot pull up: it stays a parameterised scan of the
        // previous hop's rows (index probe of og_adj, unnest). Pulled up,
        // each hop is two relations and a node a third; past
        // join_collapse_limit (8: a 3-hop chain is 10) the planner plans the
        // pieces apart, and the third hop became a seq scan of all of og_adj
        // and a hash join (1M edges: 78 ms vs 19 ms, D26).
        let fence = if self.hop_fence { " OFFSET 0" } else { "" };
        if temporal_rels.is_empty() {
            let vis_pred = if optional { self.move_visibility_to_hop(to_alias) } else { String::new() };
            self.from.push(format!(
                "{joiner} (SELECT u.nbr, u.eid FROM og_data.og_adj {a}, \
                 LATERAL unnest({a}.nbr, {a}.eid) AS u(nbr, eid) \
                 WHERE {a}.src = {from_alias}.id AND {dir_pred}{type_pred}{vis_pred}{fence}) {u}{on}"
            ));
        } else {
            let tlist = temporal_rels.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(",");
            let mut parts = vec![format!(
                "SELECT u.nbr, u.eid FROM og_data.og_adj {a}, \
                 LATERAL unnest({a}.nbr, {a}.eid) AS u(nbr, eid) \
                 WHERE {a}.src = {from_alias}.id AND {dir_pred}{type_pred} \
                   AND {a}.etype <> ALL(ARRAY[{tlist}]::int4[])"
            )];
            for t in &temporal_rels {
                let Some(erel) = crate::temporal::edge_relation(*t) else { continue };
                let te = self.fresh("te");
                if matches!(rel.dir, Dir::Out | Dir::Both) {
                    parts.push(format!(
                        "SELECT {te}.dst, {te}.id FROM {erel} {te} WHERE {te}.src = {from_alias}.id"
                    ));
                }
                if matches!(rel.dir, Dir::In | Dir::Both) {
                    let te2 = self.fresh("te");
                    parts.push(format!(
                        "SELECT {te2}.src, {te2}.id FROM {erel} {te2} WHERE {te2}.dst = {from_alias}.id"
                    ));
                }
            }
            self.from.push(format!("{joiner} ({}) {u}{on}", parts.join(" UNION ALL ")));
            // A relationship variable without one known type is rendered from
            // the edge registry, which has no history.
            if rel.var.is_some() && rel.types.len() != 1 {
                self.constrain(
                    "og_require_current('a relationship variable without a single type')".into(),
                );
            }
        }
        self.note_optional_join(&u);
        self.constrain(format!("{to_alias}.id = {u}.nbr"));

        if !optional {
            for other in std::mem::take(&mut self.rel_ids) {
                self.constrain(format!("{u}.eid <> {other}"));
                self.rel_ids.push(other);
            }
            self.rel_ids.push(format!("{u}.eid"));
        }

        if let Some(v) = &rel.var {
            let rtid = if rel.types.len() == 1 {
                types::try_type_id(self.gid, &rel.types[0])
            } else {
                None
            };
            if !rel.props.is_empty() || rtid.is_some() {
                if let Some(t) = rtid {
                    let ev = views::ensure_view(t, true);
                    let ea = self.fresh("e");
                    let ejoin = if optional { "LEFT JOIN" } else { "JOIN" };
                    self.from.push(format!("{ejoin} {ev} {ea} ON {ea}.id = {u}.eid"));
                    self.note_optional_join(&ea);
                    self.binds.insert(
                        v.clone(),
                        Bind::Rel { alias: Some(ea.clone()), tid: Some(t), id_expr: format!("{u}.eid") },
                    );
                    self.push_rel_prop_filters(&ea, Some(t), &rel.props)?;
                    return Ok(format!("to_jsonb({u}.eid)"));
                }
            }
            // Both ends are bound by this hop's joins, in the same row: read
            // by id without `og_edge`'s check (`seen_edge_read`, D48). Not
            // for an OPTIONAL hop or one over temporal types.
            if !optional && temporal_rels.is_empty() {
                self.seen_edges.insert(format!("{u}.eid"));
            }
            self.binds
                .insert(v.clone(), Bind::Rel { alias: None, tid: None, id_expr: format!("{u}.eid") });
        } else if !rel.props.is_empty() {
            let rtid = if rel.types.len() == 1 {
                types::try_type_id(self.gid, &rel.types[0])
            } else {
                None
            };
            if let Some(t) = rtid {
                let ev = views::ensure_view(t, true);
                let ea = self.fresh("e");
                let ejoin = if optional { "LEFT JOIN" } else { "JOIN" };
                    self.from.push(format!("{ejoin} {ev} {ea} ON {ea}.id = {u}.eid"));
                    self.note_optional_join(&ea);
                self.push_rel_prop_filters(&ea, Some(t), &rel.props)?;
            }
        }
        Ok(format!("to_jsonb({u}.eid)"))
    }

    fn push_rel_prop_filters(
        &mut self,
        alias: &str,
        tid: Option<i32>,
        props: &[(String, Expr)],
    ) -> CResult<()> {
        for (k, v) in props {
            let (lhs, ty) = self.rel_prop_sql(alias, tid, k);
            let json = ty.is_none() && tid.is_some();
            let lhs = if json && self.is_merge_slot(v) { self.prop_sql_json(alias, tid, k) } else { lhs };
            let lit = match self.merge_slot(v, ty.as_deref(), json) {
                Some(Ok(rhs)) => {
                    self.constrain(format!("{lhs} = {rhs}"));
                    continue;
                }
                Some(Err(lit)) => Some(lit),
                None => None,
            };
            let v = lit.as_ref().unwrap_or(v);
            // An undeclared property has no SQL type to read the value at:
            // compare the JSON values, as `WHERE n.k = v` does (D33). Read as
            // text it met an integer as `text = integer`, and `{k: 1}` matched
            // a stored '1'.
            if ty.is_none() {
                let lj = self.prop_sql_json(alias, tid, k);
                let rj = self.as_json(v)?;
                self.constrain(format!("{lj} = {rj}"));
                continue;
            }
            // `{x: '1'}` on a bigint column matches nothing, as `x = '1'` does.
            if ty.as_deref().and_then(col_kind).is_some_and(|k| lit_kind(v).is_some_and(|lk| kinds_clash(k, lk))) {
                self.constrain(format!("(CASE WHEN {lhs} IS NOT NULL THEN false END)"));
                continue;
            }
            // A value typed at run time (D48): see `column_vs_dynamic`.
            if let Some(t) = ty.as_deref().filter(|_| self.dynamic_value(v) && !self.untyped_prop(v)) {
                if let Some(s) = self.dynamic_vs_column(&lhs, t, v, BinOp::Eq, true)? {
                    self.constrain(s);
                    continue;
                }
            }
            let rhs = self.expr(v, ty.as_deref())?;
            self.constrain(format!("{lhs} = {rhs}"));
            if let Some(f) = self.unwound_list_filter(&lhs, ty.as_deref(), v) {
                self.constrain(f);
            }
        }
        Ok(())
    }

    // ----------------------------------------------------------------------
    // Expressions
    // ----------------------------------------------------------------------

    /// SQL for a property access, plus the column's SQL type when known.
    /// [`views::view_properties`] of `tid`, kept for the rest of this compile.
    fn type_props(&self, tid: i32) -> std::rc::Rc<std::collections::BTreeMap<String, (String, String)>> {
        if let Some(p) = self.type_props.borrow().get(&tid) {
            return p.clone();
        }
        // The subtypes from the graph's types when they are at hand (D45):
        // the same list `og_subtypes` reads, without the query.
        let p = std::rc::Rc::new(match self.graph_types_read().filter(|g| g.knows(tid)) {
            Some(g) => views::view_properties_among(g.subtypes(tid)),
            None => views::view_properties(tid),
        });
        self.type_props.borrow_mut().insert(tid, p.clone());
        p
    }

    /// This graph's types and their parents, read once for this compile — one
    /// query, where the label checks, type names and `labels()` of a query
    /// used to ask one or more each (D44). None for a graph with more than
    /// [`GRAPH_TYPES_MAX`] (type, parent) pairs; callers then ask the catalog
    /// per type.
    /// The hierarchy is part of the schema version the compiled SQL is cached
    /// under, as the lists D43 wrote in were.
    ///
    /// Kept between compiles under the schema version (D45), by the rules
    /// the compiled SQL is kept by (`compile_cached`): filed under the
    /// version read before the catalog was, not kept while a change of the
    /// graph is in flight, and confined to its transaction when read in one
    /// that changed the graph's schema.
    fn graph_types(&self) -> Option<std::rc::Rc<GraphTypes>> {
        if let Some(g) = self.graph_types.borrow().as_ref() {
            return g.clone();
        }
        let g = if OVERSIZED_GRAPHS.with(|o| o.borrow().contains(&self.gid)) {
            None
        } else if let Some(g) = self.kept_graph_types() {
            Some(g)
        } else {
            let epoch = self.epoch();
            match crate::catalog::labeling::graph_hierarchy(self.gid, GRAPH_TYPES_MAX) {
                Some(rows) => {
                    let g = std::rc::Rc::new(GraphTypes::from_rows(rows));
                    if !crate::catalog::schema_lock::schema_change_in_flight(self.gid) {
                        let xid = schema_changed_in_this_transaction(self.gid)
                            .then(|| unsafe { pgrx::pg_sys::GetCurrentTransactionId() });
                        KEPT_GRAPH_TYPES.with(|k| {
                            let mut k = k.borrow_mut();
                            if k.len() >= 64 {
                                k.clear();
                            }
                            k.insert(self.gid, KeptGraphTypes { epoch, xid, g: g.clone() });
                        });
                    }
                    Some(g)
                }
                None => {
                    OVERSIZED_GRAPHS.with(|o| o.borrow_mut().insert(self.gid));
                    None
                }
            }
        };
        *self.graph_types.borrow_mut() = Some(g.clone());
        g
    }

    /// `labels()` of each type a node bound to `t` can have — `t` and its
    /// subtypes — from `t`'s subtree, `t`'s supertypes and the subtree's
    /// parent edges: three small queries, where reading the whole graph
    /// costs 0.1 ms at 300 types (D44). None when a subtype also has a parent
    /// outside the subtree (its labels need more of the graph) or there are
    /// more than 64 subtypes.
    fn subtree_labels(&self, t: i32) -> Option<Vec<(i32, serde_json::Value)>> {
        use crate::catalog::labeling;
        // Past 64 subtypes their parent edges cost more than the graph's.
        let subs = labeling::subtype_names(t, 64)?;
        if !subs.iter().any(|(s, _)| *s == t) {
            return None;
        }
        let sups = labeling::supertype_names(t);
        let mut names: HashMap<i32, String> = sups.iter().cloned().collect();
        names.extend(subs.iter().cloned());
        let mut parents: HashMap<i32, Vec<i32>> = HashMap::new();
        if subs.len() > 1 {
            let below: Vec<i32> = subs.iter().map(|(s, _)| *s).filter(|s| *s != t).collect();
            for (c, p) in labeling::parents_of(below) {
                if !subs.iter().any(|(s, _)| *s == p) {
                    return None;
                }
                parents.entry(c).or_default().push(p);
            }
        }
        let mut memo: HashMap<i32, Vec<i32>> = HashMap::from([(t, sups.iter().map(|(a, _)| *a).collect())]);
        fn ups(x: i32, parents: &HashMap<i32, Vec<i32>>, memo: &mut HashMap<i32, Vec<i32>>) -> Vec<i32> {
            if let Some(v) = memo.get(&x) {
                return v.clone();
            }
            let mut v = vec![x];
            for p in parents.get(&x).into_iter().flatten() {
                v.extend(ups(*p, parents, memo));
            }
            v.sort_unstable();
            v.dedup();
            memo.insert(x, v.clone());
            v
        }
        Some(
            subs.iter()
                .map(|(s, _)| {
                    let l = ups(*s, &parents, &mut memo)
                        .into_iter()
                        .map(|a| serde_json::Value::String(names[&a].clone()))
                        .collect();
                    (*s, serde_json::Value::Array(l))
                })
                .collect(),
        )
    }

    /// `labels()` of a node of each of `tids` (types of this graph): from the
    /// graph's types, or for a few types a query each (D44).
    fn labels_of_types(&self, tids: &[i32]) -> Vec<(i32, serde_json::Value)> {
        let g = match self.graph_types_read() {
            Some(g) => Some(g),
            None if tids.len() <= 4 => None,
            None => self.graph_types(),
        };
        match g {
            Some(g) => tids.iter().map(|t| (*t, g.labels(*t))).collect(),
            None => tids
                .iter()
                .map(|t| {
                    let names = crate::catalog::labeling::supertype_names(*t);
                    (*t, serde_json::Value::Array(names.into_iter().map(|(_, n)| serde_json::Value::String(n)).collect()))
                })
                .collect(),
        }
    }

    /// [`Compiler::graph_types`] if this compile has read them already, or
    /// they are kept from an earlier compile under the same schema version
    /// (known without a query: given by `compile_cached`).
    fn graph_types_read(&self) -> Option<std::rc::Rc<GraphTypes>> {
        if let Some(g) = self.graph_types.borrow().as_ref() {
            return g.clone();
        }
        self.epoch.get()?;
        let g = self.kept_graph_types()?;
        *self.graph_types.borrow_mut() = Some(Some(g.clone()));
        Some(g)
    }

    /// The graph's types kept from an earlier compile, if usable under this
    /// compile's schema version.
    fn kept_graph_types(&self) -> Option<std::rc::Rc<GraphTypes>> {
        let epoch = self.epoch();
        KEPT_GRAPH_TYPES.with(|k| k.borrow().get(&self.gid).filter(|e| e.usable(epoch)).map(|e| e.g.clone()))
    }

    /// The schema version this SQL is compiled under; `compile_cached`
    /// gives it, any other caller reads it here once.
    fn epoch(&self) -> i64 {
        if let Some(e) = self.epoch.get() {
            return e;
        }
        let e = super::schema_epoch();
        self.epoch.set(Some(e));
        e
    }

    /// Set the schema version, read by the caller before compiling (D45).
    pub fn set_epoch(&mut self, epoch: i64) {
        self.epoch.set(Some(epoch));
    }

    /// `og_subtypes(t)`, from the graph's types when this compile has them.
    fn subtypes_of(&self, t: i32) -> Vec<i32> {
        match self.graph_types_read() {
            Some(g) if g.knows(t) => g.subtypes(t),
            _ => crate::catalog::labeling::og_subtypes(t),
        }
    }

    /// `og_is_subtype(sub, sup)`, likewise.
    fn is_subtype_of(&self, sub: i32, sup: i32) -> bool {
        if sub == sup {
            return true;
        }
        match self.graph_types_read() {
            Some(g) if g.knows(sub) => g.is_subtype(sub, sup),
            _ => crate::catalog::labeling::og_is_subtype(sub, sup),
        }
    }

    /// The name of the type in `col`, an element bound to type `tid` — so of
    /// `tid` or one of its subtypes. Those names are written in as constants
    /// (see [`per_type_sql`]) instead of `og_type_name` per row (about 2 µs a
    /// row, E44); a type id not listed still asks the catalog.
    fn type_name_sql(&self, col: &str, tid: i32) -> String {
        let per_row = format!("og_type_name({col})");
        // The graph's types if this compile has read them; else the subtree
        // alone, one query that costs less than reading them all.
        let names: Vec<(i32, serde_json::Value)> = match self.graph_types() {
            Some(g) if g.knows(tid) => {
                g.subtypes(tid).into_iter().map(|t| (t, serde_json::Value::String(g.names[&t].clone()))).collect()
            }
            _ => crate::catalog::labeling::subtype_names(tid, PER_TYPE_MAX)
                .unwrap_or_default()
                .into_iter()
                .map(|(t, n)| (t, serde_json::Value::String(n)))
                .collect(),
        };
        per_type_sql(col, &names, &per_row, false)
    }

    pub fn prop_sql(&self, alias: &str, tid: Option<i32>, prop: &str) -> (String, Option<String>) {
        // `_id` is the internal identifier. `id` is NOT: Neo4j exposes the
        // internal one as `id(n)` and treats `n.id` as an ordinary user
        // property, so short-circuiting it here silently shadows a stored
        // `id` — the read returns the int8 while the write kept the string.
        if prop == "_id" {
            return (format!("{alias}.id"), Some("int8".into()));
        }
        // `_type` is what `RETURN n` shows (D45): the type's name. The view
        // has no such column, and the key is reserved, so `__ext` never has it.
        if let (Some(t), "_type") = (tid, prop) {
            return (self.type_name_sql(&format!("{alias}.type_id"), t), Some("text".into()));
        }
        if let Some(t) = tid {
            let props = self.type_props(t);
            if let Some((col, dt)) = props.get(prop) {
                return (format!("{alias}.{col}"), Some(dt.clone()));
            }
        }
        match tid {
            // Typed view: the property is not declared, so it can only live in
            // the extension payload.
            Some(_) => (format!("({alias}.__ext->>{})", sql_str(prop)), None),
            // Untyped variable read through the union of its graph's types:
            // the branch has already put the value in a column of its own.
            None if self.is_unlabelled(alias) => {
                (format!("({} #>> '{{}}')", self.unlabelled_prop(alias, prop)), None)
            }
            // Untyped variable: resolve through the catalog at run time.
            None => match self.node_reader() {
                Some(e) => (
                    format!("(og__node_prop({alias}.id, {alias}.type_id, {}, {e}) #>> '{{}}')", sql_str(prop)),
                    None,
                ),
                None => (format!("(og_node_json({alias}.id)->>{})", sql_str(prop)), None),
            },
        }
    }

    /// `og_edge_json(id) -> prop` for a relationship without a view alias.
    fn edge_prop_json(&mut self, id_expr: &str, prop: &str) -> String {
        if let Some(sql) = self.seen_edge_read(id_expr, Some(prop)) {
            return sql;
        }
        match self.edge_reader() {
            Some(e) => format!("og__edge_prop({id_expr}, {}, {e})", sql_str(prop)),
            None => format!("(og_edge_json({id_expr}) -> {})", sql_str(prop)),
        }
    }

    /// A relationship matched without one type, read by id from its type's
    /// table in the compiled SQL (D48): `CASE og_id_type(id) WHEN <type> THEN
    /// (SELECT <what og__edge_json reads> FROM <its table> WHERE id = …) …
    /// ELSE og__edge_json(…) END` — `prop` one property, as og__edge_prop.
    ///
    /// Only for a hop whose two ends this compile bound to nodes (`seen_edges`,
    /// set in `join_rel` for a single, non-optional, non-temporal hop): those
    /// nodes came through their tables' row-level security, so the role sees
    /// both, and that is exactly when `og_edge`'s policy shows the
    /// relationship (D20) — the check og__edge_json makes per row through
    /// SPI, which was the gap to a typed `[r:K]` (whose view join relies on
    /// the same ends). The subquery runs as the caller, as og__edge_json does.
    /// None (the old reading) without og__edge_json or past 64 stored
    /// relationship types.
    fn seen_edge_read(&mut self, id_expr: &str, prop: Option<&str>) -> Option<String> {
        if !self.seen_edges.contains(id_expr) {
            return None;
        }
        let e = self.edge_reader()?;
        let types = self.stored_types();
        let edges: Vec<&StoredNodeType> = types.iter().filter(|t| t.edge).collect();
        if edges.is_empty() || edges.len() > 64 {
            return None;
        }
        let arms: Vec<String> = edges
            .iter()
            .map(|t| {
                let what = match prop {
                    None => stored_node_json(t),
                    Some(p) => stored_node_prop(t, p),
                };
                format!("WHEN {} THEN (SELECT {what} FROM {} WHERE id = {id_expr})", t.tid, t.table)
            })
            .collect();
        let other = match prop {
            None => format!("og__edge_json({id_expr}, {e})"),
            Some(p) => format!("og__edge_prop({id_expr}, {}, {e})", sql_str(p)),
        };
        Some(format!("(CASE og_id_type({id_expr}) {} ELSE {other} END)", arms.join(" ")))
    }

    /// [`Compiler::prop_sql`] for a relationship read through its view: `_src`
    /// and `_dst` are its ends, as `RETURN r` shows them (D45).
    fn rel_prop_sql(&self, alias: &str, tid: Option<i32>, prop: &str) -> (String, Option<String>) {
        match rel_end(alias, prop) {
            Some(c) => (c, Some("int8".into())),
            None => self.prop_sql(alias, tid, prop),
        }
    }

    /// `prop_sql_json` for a value that leaves as a result: a float column's
    /// value keeps its fraction (E45). Comparisons keep `prop_sql_json`,
    /// where 2 and 2.0 are equal anyway.
    fn prop_out_json(&self, alias: &str, tid: Option<i32>, prop: &str) -> String {
        if let Some(t) = tid {
            if let Some((col, dt)) = self.type_props(t).get(prop) {
                if matches!(dt.as_str(), "float8" | "float4") {
                    return self.float_json(&format!("{alias}.{col}"));
                }
            }
        }
        self.prop_sql_json(alias, tid, prop)
    }

    /// SQL for a property access that must keep its JSON type.
    ///
    /// `->>` yields text, so a number stored as `20` comes back as the string
    /// `"20"` — Neo4j returns an integer, and any client doing arithmetic on
    /// the result sees the difference. `->` keeps the jsonb value as it was
    /// written. Declared properties are real columns and already carry their
    /// type, so they only need wrapping.
    pub fn prop_sql_json(&self, alias: &str, tid: Option<i32>, prop: &str) -> String {
        if prop == "_id" {
            return format!("to_jsonb({alias}.id)");
        }
        if let (Some(_), "_type") = (tid, prop) {
            return format!("to_jsonb({}::text)", self.prop_sql(alias, tid, prop).0);
        }
        if let Some(t) = tid {
            let props = self.type_props(t);
            if let Some((col, _)) = props.get(prop) {
                return format!("to_jsonb({alias}.{col})");
            }
            return format!("({alias}.__ext -> {})", sql_str(prop));
        }
        if self.is_unlabelled(alias) {
            return self.unlabelled_prop(alias, prop);
        }
        if let Some(e) = self.node_reader() {
            return format!("og__node_prop({alias}.id, {alias}.type_id, {}, {e})", sql_str(prop));
        }
        format!("(og_node_json({alias}.id) -> {})", sql_str(prop))
    }

    /// A declared property of a pattern variable as the column it is stored in,
    /// when the column's type is one that groups, sorts and compares the way its
    /// JSON form does — so a projection may carry the column itself (see
    /// `build_core`). Not jsonb or other types (no promise of an equality
    /// operator), not `_id`, and not an undeclared property: that one lives in a
    /// jsonb document and has no column.
    fn plain_column(&self, e: &Expr) -> Option<String> {
        let Expr::Prop(base, p) = e else { return None };
        let Expr::Var(v) = &**base else { return None };
        if p == "_id" {
            return None;
        }
        let (sql, ty) = match self.binds.get(v)? {
            Bind::Node { alias, tid } => self.prop_sql(alias, *tid, p),
            Bind::Rel { alias: Some(a), tid, .. } => self.rel_prop_sql(a, *tid, p),
            _ => return None,
        };
        match ty.as_deref()? {
            "text" | "int2" | "int4" | "int8" | "numeric" | "float4" | "float8" | "bool" | "date" | "timestamp"
            | "timestamptz" | "uuid" => Some(sql),
            _ => None,
        }
    }

    /// An expression as it should appear in a result.
    ///
    /// Only property reads differ from `expr`: everything else already has a
    /// SQL type that `jsonb_build_object` renders faithfully.
    fn expr_for_output(&mut self, e: &Expr) -> CResult<String> {
        if let Expr::Prop(base, prop) = e {
            if let Expr::Var(v) = &**base {
                match self.binds.get(v).cloned() {
                    Some(Bind::Node { alias, tid }) => {
                        return Ok(self.prop_out_json(&alias, tid, prop))
                    }
                    Some(Bind::Rel { alias: Some(al), tid, .. }) => {
                        return Ok(match rel_end(&al, prop) {
                            Some(c) => format!("to_jsonb({c})"),
                            None => self.prop_out_json(&al, tid, prop),
                        })
                    }
                    // A relationship reached through the adjacency segments has
                    // no view alias — its properties come out of `og_edge_json`.
                    // That path needs the same `->` reading as the others, or a
                    // list-valued property arrives here as text.
                    Some(Bind::Rel { id_expr, .. }) => {
                        return Ok(self.edge_prop_json(&id_expr, prop))
                    }
                    Some(Bind::Scalar { sql }) if self.known_object(&sql) => {
                        return Ok(format!("(({sql}) -> {})", sql_str(prop)))
                    }
                    Some(Bind::Scalar { sql }) => return Ok(self.prop_of_value(&sql, prop, Some("jsonb"))),
                    _ => {}
                }
            } else {
                // `{v: 1}.v`, `m.a.b`, `$m.v` (D45).
                let doc = self.as_json(base)?;
                if matches!(&**base, Expr::Map(_)) {
                    return Ok(format!("(({doc}) -> {})", sql_str(prop)));
                }
                return Ok(self.prop_of_value(&format!("({doc})"), prop, Some("jsonb")));
            }
        }
        self.expr(e, None)
    }

    /// The identifier of a bound element.
    ///
    /// A binding may be a pattern variable with a real column, or a scalar
    /// holding the jsonb form of an element — that is what a procedure yields,
    /// and what an UNWIND over collected nodes produces. Both are identifiable;
    /// only the route to the number differs.
    fn element_id_sql(&self, v: &str, fname: &str) -> CResult<String> {
        match self.binds.get(v) {
            Some(Bind::Node { alias, .. }) => Ok(format!("{alias}.id")),
            Some(Bind::Rel { alias: Some(al), .. }) => Ok(format!("{al}.id")),
            Some(Bind::Rel { id_expr, .. }) => Ok(id_expr.clone()),
            Some(Bind::Scalar { sql }) => Ok(format!("(({sql}) ->> '_id')::int8")),
            _ => Err(format!("{fname}() cannot be applied to '{v}'")),
        }
    }

    /// The type id of a bound element, by the same reasoning as `element_id_sql`.
    fn type_id_sql(&self, v: &str, fname: &str) -> CResult<String> {
        match self.binds.get(v) {
            Some(Bind::Node { alias, .. }) => Ok(format!("{alias}.type_id")),
            Some(Bind::Rel { alias: Some(al), .. }) => Ok(format!("{al}.type_id")),
            Some(Bind::Rel { id_expr, .. }) => Ok(format!("og_id_type({id_expr})")),
            Some(Bind::Scalar { sql }) => {
                Ok(format!("og_id_type((({sql}) ->> '_id')::int8)"))
            }
            _ => Err(format!("{fname}() cannot be applied to '{v}'")),
        }
    }

    /// Put back whatever a comprehension binder shadowed, or remove the binder
    /// if it shadowed nothing.
    fn restore_bind(&mut self, var: &str, shadowed: Option<Bind>) {
        match shadowed {
            Some(b) => {
                self.binds.insert(var.to_string(), b);
            }
            None => {
                self.binds.remove(var);
            }
        }
    }

    /// The properties of an element's value `sql` (compiled from `e`): the
    /// value without the identity fields the engine adds (`_id`, `_type`,
    /// `_src`, `_dst`). A plain map — no `_id` — is its own properties (D38).
    fn props_of(&mut self, e: &Expr, sql: &str) -> CResult<String> {
        let strip = |x: &str| format!("(({x}) - '_id' - '_type' - '_src' - '_dst')");
        Ok(match e {
            Expr::Var(v) if matches!(self.binds.get(v), Some(Bind::Node { .. } | Bind::Rel { .. })) => strip(sql),
            _ => {
                // As jsonb: a parameter or an untyped property reads as text.
                let j = self.as_json(e)?;
                format!("(CASE WHEN ({j}) ? '_id' THEN {} ELSE ({j}) END)", strip(&j))
            }
        })
    }

    /// Bind `v`, the relationship variable of the variable-length hop `w`
    /// over `rel`, to the list of the relationships it walked, each as
    /// `RETURN r` of one relationship gives it (D48; it was their ids). Null
    /// where the hop is the unmatched side of an OPTIONAL MATCH.
    ///
    /// Read from the relationship types' tables as the calling role, without
    /// `og_edge`'s check that both ends are visible (which `og__edge_json`
    /// makes, 26 µs a relationship under row-level security): every node the
    /// walk stepped on was checked by the walker (`og__trails`, or the
    /// recursive walk's visibility test) or is the hop's start, a node this
    /// query bound and so could see; the same argument as `trail_edges`.
    fn bind_rel_list(&mut self, v: &str, w: &str, rel: &RelPat) {
        let only = self.rel_type_ids(rel);
        let one = self.element_by_id_sql("_rk.id", true, only.as_deref(), false);
        let sql = format!(
            "(CASE WHEN {w}.path IS NULL THEN NULL ELSE coalesce((SELECT jsonb_agg({one} ORDER BY _rk.k) \
               FROM unnest({w}.path) WITH ORDINALITY _rk(id, k)), '[]'::jsonb) END)"
        );
        self.rel_list_sizes.insert(sql.clone(), format!("cardinality({w}.path)"));
        self.binds.insert(v.to_string(), Bind::Scalar { sql });
    }

    /// The relationship type ids a hop over `rel` can walk: its types and
    /// their subtypes; None for a hop with no type (any of the graph's).
    fn rel_type_ids(&self, rel: &RelPat) -> Option<Vec<i32>> {
        if rel.types.is_empty() {
            return None;
        }
        let mut ids = Vec::new();
        for t in &rel.types {
            let Some(tid) = types::try_type_id(self.gid, t) else { continue };
            let subs = match self.graph_types_read().filter(|g| g.knows(tid)) {
                Some(g) => g.subtypes(tid),
                None => crate::catalog::labeling::og_subtypes(tid),
            };
            ids.extend(subs);
        }
        Some(ids)
    }

    /// The graph's node (`edge`: relationship) types stored in tables here.
    /// Read from the catalog once per schema version and backend, as
    /// `graph_types` keeps the graph's types (D45): the query is about 0.35 ms
    /// a compile.
    fn stored_of_kind(&mut self, edge: bool) -> Vec<StoredNodeType> {
        if self.stored_all.is_none() {
            let (gid, epoch) = (self.gid, self.epoch());
            let usable = |e: &KeptStoredTypes| {
                e.epoch == epoch
                    && e.xid.map_or(true, |x| unsafe { pgrx::pg_sys::TransactionIdIsCurrentTransactionId(x) })
            };
            let kept = KEPT_STORED_ALL
                .with(|k| k.borrow().get(&gid).filter(|e| usable(e)).map(|e| (e.xid.is_some(), e.v.clone())));
            let (changed, all) = match kept {
                Some(k) => k,
                None => {
                    let changed = schema_changed_in_this_transaction(gid);
                    let all = std::rc::Rc::new(
                        query_stored_types("t.graph_id = $1", gid, true).into_iter().map(|(_, t)| t).collect::<Vec<_>>(),
                    );
                    if !crate::catalog::schema_lock::schema_change_in_flight(gid) {
                        let xid = changed.then(|| unsafe { pgrx::pg_sys::GetCurrentTransactionId() });
                        KEPT_STORED_ALL.with(|k| {
                            let mut k = k.borrow_mut();
                            if k.len() >= 64 {
                                k.clear();
                            }
                            k.insert(gid, KeptStoredTypes { epoch, xid, v: all.clone() });
                        });
                    }
                    (changed, all)
                }
            };
            // As in `unlabelled_union`: a plan naming tables this transaction
            // may yet roll back is not kept.
            if changed {
                views::mark_uncacheable();
            }
            self.stored_all = Some(all);
        }
        self.stored_all.iter().flat_map(|v| v.iter()).filter(|t| t.edge == edge).cloned().collect()
    }

    /// The value of the element with id `id` (an int8 expression) as `RETURN
    /// n` gives it (`edge`: `RETURN r`), read in the statement itself: a CASE
    /// on the type in the id, an arm per stored type of the graph (of `only`,
    /// if given) reading that type's table by id — the statement
    /// `og__node_json` / `og__edge_json` keep for the type, the same value
    /// read as the same role, without a function call and an SPI execution
    /// per element (about 8 µs, D48). `check_edge`: a relationship is shown
    /// only where `og_edge` shows it, as `og__edge_json` does. Any other type,
    /// or a graph of more than `ELEMENT_ARMS_MAX` such types: the function.
    fn element_by_id_sql(&mut self, id: &str, edge: bool, only: Option<&[i32]>, check_edge: bool) -> String {
        let tid = types::id_type_sql(id);
        let fallback = match (edge, self.node_reader(), self.edge_reader()) {
            (false, Some(e), _) => format!("og__node_json({id}, {tid}, {e})"),
            (false, None, _) => format!("og_node_json({id})"),
            (true, _, Some(e)) => format!("og__edge_json({id}, {e})"),
            (true, _, None) => format!("og_edge_json({id})"),
        };
        let types: Vec<StoredNodeType> =
            self.stored_of_kind(edge).into_iter().filter(|t| only.map_or(true, |o| o.contains(&t.tid))).collect();
        if types.is_empty() || types.len() > ELEMENT_ARMS_MAX {
            return fallback;
        }
        let arms: Vec<String> = types
            .iter()
            .map(|t| {
                let vis = if check_edge { stored_visible(t, id) } else { String::new() };
                format!("WHEN {} THEN (SELECT {} FROM {} WHERE id = {id}{vis})", t.tid, stored_node_json(t), t.table)
            })
            .collect();
        format!("(CASE {tid} {} ELSE {fallback} END)", arms.join(" "))
    }

    /// `nodes(p)` of a path a pattern bound, from its parts (D48): a node the
    /// pattern bound is the value its alias already has (`RETURN n`'s);
    /// the nodes of a variable-length hop are read from the relationships it
    /// walked joined to their far ends, read by id in the statement
    /// (`element_by_id_sql`). Before, the path's node ids were assembled
    /// first and each node read by `og__node_json`: 367 ms for 12,000 paths
    /// of `*1..2` from 1,000 nodes (owner), most of it a function call and an
    /// SPI execution per node.
    fn path_node_values(&mut self, parts: &[PathPart], missing: Option<&str>) -> String {
        let mut pieces: Vec<(String, bool)> = Vec::new();
        for part in parts {
            pieces.push(match part {
                PathPart::Node(alias) => {
                    let tid = self.alias_tid.get(alias).copied().flatten();
                    let v = if tid.is_some() || self.is_unlabelled(alias) {
                        self.node_json(alias, tid)
                    } else {
                        self.element_by_id_sql(&format!("{alias}.id"), false, None, false)
                    };
                    (v, false)
                }
                PathPart::Walk { start, hop, rel } => (self.walk_node_values(start, hop, rel), true),
            });
        }
        let all = jsonb_concat_sql(&pieces);
        match missing {
            Some(m) => format!("(CASE WHEN {m} THEN NULL ELSE {all} END)"),
            None => all,
        }
    }

    /// The values of the nodes a variable-length hop over `rel` from
    /// `start` walked through to its end (`[]` for a walk of length 0), in
    /// order; `hop` is its value, `to_jsonb(<walk>.path)`. Each step's node
    /// is the relationship's far end — its `dst` going out, its `src` coming
    /// in — read with the relationship from its type's table, so the ids are
    /// never assembled; an undirected walk takes its ends from
    /// `trail_nodes_sql`. Every node of the walk was checked by the walker
    /// under row-level security; the read is as the calling role besides.
    fn walk_node_values(&mut self, start: &str, hop: &str, rel: &RelPat) -> String {
        let path = hop.strip_prefix("to_jsonb(").and_then(|h| h.strip_suffix(".path)"));
        let far = match (&rel.dir, path) {
            (Dir::Out, Some(w)) => Some(("dst", w)),
            (Dir::In, Some(w)) => Some(("src", w)),
            _ => None,
        };
        let edges = self.trail_edges(rel);
        match far {
            Some((end, w)) => {
                let one = self.element_by_id_sql(&format!("_pe.{end}"), false, None, false);
                format!(
                    "(SELECT coalesce(jsonb_agg({one} ORDER BY _pk.k), '[]'::jsonb) \
                       FROM unnest({w}.path) WITH ORDINALITY _pk(eid, k) JOIN {edges} _pe ON _pe.id = _pk.eid)"
                )
            }
            None => {
                let ids = trail_nodes_sql(&format!("{start}.id"), hop, &edges);
                format!("coalesce({}, '[]'::jsonb)", self.path_elements(&ids, false))
            }
        }
    }

    /// `nodes(p)` (`rels`: `relationships(p)`) of a path whose node ids are
    /// the jsonb array `ids` (relationships: whose value is `ids`): each
    /// element as `RETURN n` / `RETURN r` gives it, read as the calling role
    /// (`element_by_id_sql`). Null for a null path; `relationships` of a path
    /// of length 0 is `[]` (D47).
    fn path_elements(&mut self, ids: &str, rels: bool) -> String {
        let id = "(_px.v)::int8";
        let read = self.element_by_id_sql(id, rels, None, true);
        // A virtual relationship's value is already the relationship.
        let one = if rels { format!("CASE WHEN jsonb_typeof(_px.v) = 'number' THEN {read} ELSE _px.v END") } else { read };
        let all = format!("(SELECT jsonb_agg({one} ORDER BY _px.k) FROM jsonb_array_elements({ids}) WITH ORDINALITY _px(v, k))");
        if rels {
            format!("(CASE WHEN ({ids}) IS NULL THEN NULL ELSE coalesce({all}, '[]'::jsonb) END)")
        } else {
            // A path has at least one node: no elements means a null path.
            all
        }
    }

    /// Where `trail_nodes_sql` reads the ends of the relationships a
    /// variable-length hop over `rel` walked: the relationship types' own
    /// tables when they are all plain (not temporal) edge tables, else the
    /// registry og_edge. Its read policy checks both ends of every
    /// relationship, as the calling role (2.6 ms per 100 relationships on the
    /// standard graph under RLS); the walker has already checked every node
    /// of the walk, and only relationships it returned are read (D47).
    fn trail_edges(&self, rel: &RelPat) -> String {
        const REGISTRY: &str = "og_data.og_edge";
        let mut tables = Vec::new();
        for t in &rel.types {
            let Some(tid) = types::try_type_id(self.gid, t) else { continue };
            let subs = match self.graph_types_read().filter(|g| g.knows(tid)) {
                Some(g) => g.subtypes(tid),
                None => crate::catalog::labeling::og_subtypes(tid),
            };
            for s in subs {
                match types::storage_table(s) {
                    Some(st) if st.starts_with("og_data.e_") && !crate::temporal::is_temporal(s) => {
                        if !tables.contains(&st) {
                            tables.push(st)
                        }
                    }
                    _ => return REGISTRY.into(),
                }
            }
        }
        match tables.len() {
            0 => REGISTRY.into(),
            1 => tables.remove(0),
            _ => format!(
                "({})",
                tables.iter().map(|t| format!("SELECT id, src, dst FROM {t}")).collect::<Vec<_>>().join(" UNION ALL ")
            ),
        }
    }

    /// A path variable as a projection that hands it on carries it
    /// (`carry_paths`): its relationships and its node ids, which its value
    /// alone does not give (the start of a path of length 0, or which end of
    /// an undirected relationship it started from); null for a null path.
    /// [`Compiler::rebind_carried_path`] reads it back (D47).
    fn path_carried_sql(&self, v: &str) -> Option<String> {
        match self.binds.get(v) {
            Some(Bind::Path { hops_expr: h, nodes_expr: Some(n) }) if self.carry_paths => Some(format!(
                "(CASE WHEN ({h}) IS NULL THEN NULL ELSE jsonb_build_object('_og_rels', {h}, '_og_nodes', {n}) END)"
            )),
            _ => None,
        }
    }

    /// Project path variables as `path_carried_sql` does: set for a
    /// projection whose rows are bindings handed on, not results.
    pub fn set_carry_paths(&mut self, on: bool) {
        self.carry_paths = on;
    }

    /// Bind `v`, a jsonb value carried as `path_carried_sql` made it, back to
    /// the path it carries.
    pub fn rebind_carried_path(&mut self, v: &str) {
        let sql = match self.binds.get(v) {
            Some(Bind::Scalar { sql }) => sql.clone(),
            _ => return,
        };
        self.binds.insert(
            v.to_string(),
            Bind::Path { hops_expr: format!("({sql} -> '_og_rels')"), nodes_expr: Some(format!("({sql} -> '_og_nodes')")) },
        );
    }

    /// Bind `v`, a jsonb list of paths carried as `path_carried_sql` made
    /// them, to the list of the paths' values, remembering the carried list
    /// for an `UNWIND` of it (D48).
    pub fn rebind_carried_path_list(&mut self, v: &str) {
        let raw = match self.binds.get(v) {
            Some(Bind::Scalar { sql }) => sql.clone(),
            _ => return,
        };
        let sql = format!(
            "(CASE WHEN {raw} IS NULL THEN NULL ELSE (SELECT coalesce(jsonb_agg(_cp.v -> '_og_rels' ORDER BY _cp.k), '[]'::jsonb) \
               FROM jsonb_array_elements({raw}) WITH ORDINALITY _cp(v, k)) END)"
        );
        self.carried_lists.insert(sql.clone(), raw);
        self.binds.insert(v.to_string(), Bind::Scalar { sql });
    }

    /// The carried paths of `v`, bound by `rebind_carried_path_list`.
    fn carried_list_raw(&self, v: &str) -> Option<String> {
        match self.binds.get(v) {
            Some(Bind::Scalar { sql }) => self.carried_lists.get(sql).cloned(),
            _ => None,
        }
    }

    fn var_value(&mut self, v: &str) -> CResult<String> {
        match self.binds.get(v).cloned() {
            Some(Bind::Node { alias, tid }) => Ok(self.node_json(&alias, tid)),
            Some(Bind::Rel { alias, tid, id_expr }) => Ok(match (alias, tid) {
                (Some(a), Some(t)) => self.rel_json(&a, t),
                _ if self.seen_edges.contains(&id_expr) => match self.seen_edge_read(&id_expr, None) {
                    Some(sql) => sql,
                    None => match self.edge_reader() {
                        Some(e) => format!("og__edge_json({id_expr}, {e})"),
                        None => format!("og_edge_json({id_expr})"),
                    },
                },
                _ => match self.edge_reader() {
                    Some(e) => format!("og__edge_json({id_expr}, {e})"),
                    None => format!("og_edge_json({id_expr})"),
                },
            }),
            Some(Bind::Path { hops_expr, .. }) => Ok(hops_expr),
            Some(Bind::Scalar { sql }) => Ok(sql),
            None => Err(format!("variable '{v}' is not defined in this query")),
        }
    }

    fn node_json(&self, alias: &str, tid: Option<i32>) -> String {
        match tid {
            Some(t) => {
                let props = self.type_props(t);
                let mut pairs = vec![
                    format!("'_id', {alias}.id"),
                    format!("'_type', {}", self.type_name_sql(&format!("{alias}.type_id"), t)),
                ];
                for (name, (col, dt)) in props.iter() {
                    pairs.push(format!("{}, {}", sql_str(name), self.col_json(&format!("{alias}.{col}"), dt)));
                }
                // OPTIONAL MATCH 가 매치하지 못하면 조인 컬럼이 전부 NULL 이 된다.
                // 그대로 두면 jsonb_strip_nulls 가 `{{}}` 로 접어서 SQL NULL 이
                // 아니게 되고, `x IS NULL` 과 `count(x)` 가 틀린 답을 낸다.
                format!(
                    "(CASE WHEN {alias}.id IS NULL THEN NULL ELSE \
                       (jsonb_strip_nulls({}) || COALESCE({alias}.__ext,'{{}}'::jsonb)) END)",
                    json_object_sql(&pairs)
                )
            }
            None if self.is_unlabelled(alias) => {
                if let Some(n) = self.unlabelled.borrow_mut().get_mut(alias) {
                    n.whole = true;
                }
                format!("(CASE WHEN {alias}.id IS NULL THEN NULL ELSE {alias}.og_j END)")
            }
            None => match self.node_reader() {
                Some(e) => format!("og__node_json({alias}.id, {alias}.type_id, {e})"),
                None => format!(
                    "(CASE WHEN {alias}.id IS NULL THEN NULL ELSE og_node_json({alias}.id) END)"
                ),
            },
        }
    }

    fn rel_json(&self, alias: &str, tid: i32) -> String {
        let props = self.type_props(tid);
        let mut pairs = vec![
            format!("'_id', {alias}.id"),
            format!("'_type', {}", self.type_name_sql(&format!("{alias}.type_id"), tid)),
            format!("'_src', {alias}.src"),
            format!("'_dst', {alias}.dst"),
        ];
        for (name, (col, dt)) in props.iter() {
            pairs.push(format!("{}, {}", sql_str(name), self.col_json(&format!("{alias}.{col}"), dt)));
        }
        // node_json 과 같은 이유 — 미매치 관계는 `{{}}` 가 아니라 NULL 이어야 한다.
        format!(
            "(CASE WHEN {alias}.id IS NULL THEN NULL ELSE \
               (jsonb_strip_nulls({}) || COALESCE({alias}.__ext,'{{}}'::jsonb)) END)",
            json_object_sql(&pairs)
        )
    }

    /// An element of a list or map literal, wrapped for `to_jsonb()`.
    ///
    /// String and NULL literals compile to bare SQL literals, which carry the
    /// `unknown` type until something resolves them — and `to_jsonb()` is
    /// polymorphic, so it cannot. `['Neo']` would fail to compile without the
    /// explicit type here.
    fn jsonb_arg(&mut self, e: &Expr) -> CResult<String> {
        Ok(match e {
            Expr::Lit(Lit::Null) => "'null'::jsonb".into(),
            Expr::Lit(Lit::Str(s)) => format!("to_jsonb({}::text)", sql_str(s)),
            Expr::Param(p) => format!("({PARAM} -> {})", sql_str(p)),
            // A map key keeps its JSON type: `[m.f]` was ["7.0"] (D44).
            _ if self.scalar_key(e) => self.expr_for_output(e)?,
            // So does a property with no column: `[z.l]` of a list in
            // `__ext` was ["[1, -2]"], `[n.k]` of a number ["3"] (D47).
            _ if self.untyped_prop(e) => self.expr_for_output(e)?,
            _ if self.float_typed(e) => {
                let x = self.expr(e, None)?;
                self.float_json(&x)
            }
            _ => format!("to_jsonb({})", self.expr(e, None)?),
        })
    }

    pub fn expr(&mut self, e: &Expr, hint: Option<&str>) -> CResult<String> {
        let filter = std::mem::take(&mut self.filter_pos);
        Ok(match e {
            Expr::Lit(Lit::Int(i)) => i.to_string(),
            Expr::Lit(Lit::Float(f)) => format!("{f}::float8"),
            Expr::Lit(Lit::Bool(b)) => b.to_string(),
            Expr::Lit(Lit::Null) => "NULL".into(),
            Expr::Lit(Lit::Str(s)) => match hint {
                Some(t) if t != "text" => format!("{}::{t}", sql_str(s)),
                _ => sql_str(s),
            },
            Expr::Param(p) => {
                let base = format!("({PARAM} ->> {})", sql_str(p));
                match hint {
                    Some(t) if t != "text" => format!("{base}::{t}"),
                    _ => base,
                }
            }
            // A scalar binding — an UNWIND alias or a comprehension binder —
            // holds jsonb. Compared against something with a known SQL type it
            // has to be read out at that type first, or PostgreSQL sees
            // `jsonb <> text` and refuses.
            Expr::Var(v) => {
                let sql = self.var_value(v)?;
                match (hint, self.binds.get(v)) {
                    (Some(t), Some(Bind::Scalar { .. })) if t != "jsonb" => {
                        format!("(({sql}) #>> '{{}}')::{t}")
                    }
                    _ => sql,
                }
            }
            Expr::Prop(base, p) => {
                // A key of a map that is no variable — `{v: 1}.v`, `m.a.b`,
                // `$m.v` — read as a scalar binding's key is (D45; this was
                // an error, and the write path answered).
                let Expr::Var(v) = &**base else {
                    let doc = self.as_json(base)?;
                    if matches!(&**base, Expr::Map(_)) {
                        return Ok(json_key(&doc, p, hint));
                    }
                    return Ok(self.prop_of_value(&doc, p, hint));
                };
                match self.binds.get(v).cloned() {
                    Some(Bind::Node { alias, tid }) => self.prop_sql(&alias, tid, p).0,
                    Some(Bind::Rel { alias: Some(a), tid, .. }) => self.rel_prop_sql(&a, tid, p).0,
                    // Both read a key out of a jsonb document, which `->>`
                    // gives as text. Compared against a typed column — a map
                    // from UNWIND $rows matched as `{id: r.id}` against a bigint
                    // property — that is `bigint = text`, which PostgreSQL
                    // refuses. Read it out at the type asked for, as a
                    // parameter is.
                    Some(Bind::Rel { id_expr, .. }) => match self.edge_reader() {
                        // `doc -> p` of the whole relationship, read alone.
                        Some(_) => json_key_of(&self.edge_prop_json(&id_expr, p), hint),
                        None => json_key(&format!("og_edge_json({id_expr})"), p, hint),
                    },
                    // A node this statement carried is a node; any other
                    // value's type is known only at run time (D48).
                    Some(Bind::Scalar { sql }) if self.known_object(&sql) => json_key(&sql, p, hint),
                    Some(Bind::Scalar { sql }) => self.prop_of_value(&sql, p, hint),
                    Some(Bind::Path { .. }) => {
                        return Err(format!("'{v}' is a path; use length({v}) or nodes({v})"))
                    }
                    None => return Err(format!("variable '{v}' is not defined in this query")),
                }
            }
            Expr::Not(a) => format!("(NOT {})", self.expr(a, Some("bool"))?),
            Expr::Neg(a) if self.is_jsonb_valued(e) => {
                let j = self.dyn_neg(a)?;
                match hint {
                    Some(t) if t != "jsonb" => format!("(({j}) #>> '{{}}')::{t}"),
                    _ => j,
                }
            }
            Expr::Neg(a) => format!("(- {})", self.expr(a, None)?),
            Expr::IsNull(a, want_null) => {
                let s = self.expr(a, None)?;
                // JSON `null` is a value in jsonb, not SQL NULL — so an element
                // that Cypher considers null answered `IS NULL` with false. That
                // is how `[x IN collect(t.name) WHERE x IS NOT NULL]` kept the
                // nulls an OPTIONAL MATCH had put there: the idiom for dropping
                // them stopped dropping anything.
                //
                // Same reading as defect 3 — what Cypher calls null must test as
                // null however it happens to be carried.
                if self.is_jsonb_valued(a) {
                    if *want_null {
                        format!("({s} IS NULL OR jsonb_typeof({s}) = 'null')")
                    } else {
                        format!("({s} IS NOT NULL AND jsonb_typeof({s}) <> 'null')")
                    }
                } else if *want_null {
                    format!("({s} IS NULL)")
                } else {
                    format!("({s} IS NOT NULL)")
                }
            }
            // `n:Label` in an expression. Same subtype test the pattern form
            // uses, but as a boolean instead of a join constraint.
            Expr::HasLabel(base, labels) => {
                let Expr::Var(v) = &**base else {
                    return Err("label predicate needs a variable".into());
                };
                // A node carried through a WITH arrives as jsonb, not as a
                // join alias; resolve its type through the node table then.
                let mut bound = None;
                let type_id = match self.binds.get(v).cloned() {
                    Some(Bind::Node { alias, tid }) => {
                        bound = tid;
                        format!("{alias}.type_id")
                    }
                    // A node this statement bound: its type is its id's (see
                    // `bind_node`).
                    Some(Bind::Scalar { sql }) if self.carried_nodes.contains(&sql) => {
                        types::id_type_sql(&format!("(({sql}) ->> '_id')::int8"))
                    }
                    Some(Bind::Scalar { sql }) => format!(
                        "(SELECT _lp.type_id FROM og_data.og_node _lp \
                          WHERE _lp.id = (({sql}) ->> '_id')::int8)"
                    ),
                    _ => return Err(format!("unknown node variable '{v}' in label predicate")),
                };
                let (want, matchable, only) = self.resolve_label_match(labels)?;
                match (matchable, want) {
                    (false, _) => "false".to_string(),
                    // Labels on different chains: one of the types under all
                    // of them (D47).
                    (true, Some(_)) if only.is_some() => {
                        let ids = only.unwrap();
                        // A type under all the labels has its subtypes there too.
                        if bound.is_some_and(|b| ids.contains(&b)) {
                            format!("(CASE WHEN {type_id} IS NULL THEN NULL ELSE true END)")
                        } else {
                            let list = ids.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(",");
                            format!("({type_id} = ANY('{{{list}}}'::int4[]))")
                        }
                    }
                    // A node bound to the label's type or one of its
                    // subtypes has the label: no list (D44 — 300 ids for the
                    // root of a large hierarchy were 0.1 ms of a compile).
                    (true, Some(w)) if bound.is_some_and(|b| self.is_subtype_of(b, w)) => {
                        format!("(CASE WHEN {type_id} IS NULL THEN NULL ELSE true END)")
                    }
                    // The type and its subtypes, listed now rather than asked
                    // of the catalog per row with `og_is_subtype` (about 50 µs
                    // a call, E44). The hierarchy is part of the schema
                    // version the compiled SQL is cached under. Null in, null
                    // out, as before.
                    (true, Some(w)) => {
                        let ids = self.subtypes_of(w);
                        if ids.is_empty() {
                            format!("(CASE WHEN {type_id} IS NULL THEN NULL ELSE false END)")
                        } else {
                            let list = ids.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(",");
                            format!("({type_id} = ANY('{{{list}}}'::int4[]))")
                        }
                    }
                    (true, None) => "true".to_string(),
                }
            }
            // A pattern in predicate position becomes a correlated EXISTS.
            // Nodes already bound outside keep their alias, so the subquery
            // references the outer row — which is what makes it correlated.
            Expr::PatternPred(pat) => self.pattern_exists(pat)?,
            Expr::PatternComp { pattern, filter, project } => {
                self.pattern_collect(pattern, filter.as_deref(), project.as_deref())?
            }
            // Arithmetic decided at run time is jsonb; read where a SQL type
            // is wanted (`n.p_id = v + 1`) at that type, as a jsonb variable is.
            Expr::Binary(op, l, r) if self.arith_is_dynamic(*op, l, r) => {
                let j = self.dyn_arith(*op, l, r)?;
                match hint {
                    Some(t) if t != "jsonb" => format!("(({j}) #>> '{{}}')::{t}"),
                    _ => j,
                }
            }
            Expr::Binary(op, l, r) => {
                self.filter_pos = filter;
                self.binary(*op, l, r)?
            }
            // Against an array column the list is that array, not a jsonb one:
            // `MERGE (a)-[:ACTED_IN {roles:['Neo']}]->(m)` has to compare
            // `text[] = text[]`.
            Expr::List(xs) if hint.is_some_and(|t| t.ends_with("[]")) => {
                let ty = hint.unwrap();
                let elem = &ty[..ty.len() - 2];
                let items: Vec<String> =
                    xs.iter().map(|x| self.expr(x, Some(elem))).collect::<CResult<_>>()?;
                format!("ARRAY[{}]::{ty}", items.join(", "))
            }
            // A literal made only of constants is one jsonb constant: no
            // argument limit, and nothing to evaluate per row (D28).
            Expr::List(_) | Expr::Map(_) if const_json(e).is_some() => {
                format!("{}::jsonb", sql_str(&const_json(e).unwrap()))
            }
            Expr::List(xs) => {
                let items: Vec<String> =
                    xs.iter().map(|x| self.jsonb_arg(x)).collect::<CResult<_>>()?;
                json_array_sql(&items)
            }
            Expr::Map(kv) => {
                let mut pairs = Vec::new();
                for (k, v) in kv {
                    pairs.push(format!("{}, {}", sql_str(k), self.jsonb_arg(v)?));
                }
                json_object_sql(&pairs)
            }
            // `[x IN xs WHERE p | e]` — a scalar subquery over the unnested
            // list. The binder is an ordinary scalar binding while the body
            // compiles, then goes out of scope, so a comprehension cannot leak
            // a variable into the enclosing query.
            Expr::ListComp { var, source, filter, project } => {
                let src = self.expr(source, None)?;
                let a = self.fresh("lc");
                let shadowed = self
                    .binds
                    .insert(var.clone(), Bind::Scalar { sql: format!("{a}.v") });
                let body = (|slf: &mut Self| -> CResult<(String, String)> {
                    let proj = match project {
                        Some(p) => slf.jsonb_arg(p)?,
                        None => format!("{a}.v"),
                    };
                    let cond = match filter {
                        Some(f) => format!(" WHERE {}", slf.expr(f, Some("bool"))?),
                        None => String::new(),
                    };
                    Ok((proj, cond))
                })(self);
                self.restore_bind(var, shadowed);
                let (proj, cond) = body?;
                format!(
                    "(SELECT coalesce(jsonb_agg({proj}), '[]'::jsonb) \
                       FROM jsonb_array_elements(({src})::jsonb) AS {a}(v){cond})"
                )
            }
            Expr::ListPred { kind, var, source, filter } => {
                let src = self.expr(source, None)?;
                let a = self.fresh("lp");
                let shadowed = self
                    .binds
                    .insert(var.clone(), Bind::Scalar { sql: format!("{a}.v") });
                let cond = self.expr(filter, Some("bool"));
                self.restore_bind(var, shadowed);
                let cond = cond?;
                let from =
                    format!("FROM jsonb_array_elements(({src})::jsonb) AS {a}(v) WHERE {cond}");
                match kind {
                    ListPredKind::Any => format!("(EXISTS (SELECT 1 {from}))"),
                    ListPredKind::None => format!("(NOT EXISTS (SELECT 1 {from}))"),
                    ListPredKind::Single => format!("((SELECT count(*) {from}) = 1)"),
                    // `all` is "no counterexample", which is also how it treats
                    // the empty list — true, as Cypher says.
                    ListPredKind::All => format!(
                        "(NOT EXISTS (SELECT 1 FROM jsonb_array_elements(({src})::jsonb) \
                          AS {a}(v) WHERE NOT coalesce({cond}, false)))"
                    ),
                }
            }
            // `n { .name, total: count(x), .* }` — a map built from an element.
            // Neo4j's `.*` means "every property", which here is the element's
            // json minus the identity fields the engine adds to it.
            Expr::MapProjection { var, items } => {
                let mut pairs: Vec<String> = Vec::new();
                let mut base: Option<String> = None;
                for item in items {
                    match item {
                        MapProjItem::All => {
                            let whole = self.var_value(var)?;
                            base = Some(format!(
                                "(({whole}) - '_id' - '_type' - '_src' - '_dst')"
                            ));
                        }
                        MapProjItem::Prop(p) => {
                            let target = Expr::Prop(Box::new(Expr::Var(var.clone())), p.clone());
                            let sql = self.expr_for_output(&target)?;
                            pairs.push(format!("{}, {sql}", sql_str(p)));
                        }
                        MapProjItem::Entry(k, e) => {
                            pairs.push(format!("{}, {}", sql_str(k), self.jsonb_arg(e)?));
                        }
                    }
                }
                let built = if pairs.is_empty() {
                    "'{}'::jsonb".to_string()
                } else {
                    json_object_sql(&pairs)
                };
                match base {
                    // Explicit entries win over `.*`, as in Cypher.
                    Some(b) => format!("({b} || {built})"),
                    None => built,
                }
            }
            Expr::Case { operand, whens, else_ } => {
                let head = match operand {
                    Some(o) => format!("CASE {} ", self.expr(o, None)?),
                    None => "CASE ".into(),
                };
                // Integers and floats among the results: as jsonb, each
                // keeping its kind — SQL's float8 CASE made 3 a float and
                // printed 7.0 as 7 (D44).
                let mixed = self.mixed_numbers(e);
                let mut body = String::new();
                for (c, v) in whens {
                    let c = self.expr(c, None)?;
                    let v = if mixed { self.jsonb_arg(v)? } else { self.expr(v, None)? };
                    body.push_str(&format!("WHEN {c} THEN {v} "));
                }
                let tail = match else_ {
                    Some(x) if mixed => format!("ELSE {} ", self.jsonb_arg(x)?),
                    Some(x) => format!("ELSE {} ", self.expr(x, None)?),
                    None => String::new(),
                };
                format!("({head}{body}{tail}END)")
            }
            Expr::Func { name, args, distinct } => self.func(name, args, *distinct)?,
            Expr::Star => "*".into(),
        })
    }

    fn binary(&mut self, op: BinOp, l: &Expr, r: &Expr) -> CResult<String> {
        let filter = std::mem::take(&mut self.filter_pos);
        // Type-directed coercion: comparing a typed column to a parameter or
        // literal casts the right-hand side to the column's type, so the index
        // on that column stays usable.
        // Each side is compiled with the *other* side's type as the hint, so a
        // parameter compared against a typed column is cast to that column's
        // type and the index on it stays usable.
        // `x IN xs` needs the right-hand side as jsonb whatever it came from —
        // a parameter arrives as text and containment is a jsonb operator.
        if op == BinOp::In {
            // A typed column against a list of literals is SQL's own `IN`: a
            // B-tree serves it, and a foreign server receives it as written —
            // jsonb containment is evaluated here, after every row has arrived.
            if let (Some(t), Expr::List(items)) = (self.type_of(l), r) {
                let literal = |e: &Expr| matches!(e, Expr::Lit(x) if !matches!(x, Lit::Null));
                if !items.is_empty() && items.iter().all(literal) {
                    let ls = self.expr(l, Some(&t))?;
                    // A literal of another kind than the column's equals no
                    // value in it (`'abc'` was cast to bigint and failed, D33).
                    let kind = col_kind(&t).filter(|_| matches!(l, Expr::Prop(..)));
                    let mut vs = Vec::with_capacity(items.len());
                    for it in items {
                        if kind.is_some_and(|k| lit_kind(it).is_some_and(|lk| kinds_clash(k, lk))) {
                            continue;
                        }
                        vs.push(self.expr(it, Some(&t))?);
                    }
                    if vs.is_empty() {
                        return Ok(format!("(CASE WHEN {ls} IS NOT NULL THEN false END)"));
                    }
                    return Ok(format!("({ls} IN ({}))", vs.join(", ")));
                }
            }
            // A declared column (or `id(n)`) against a list parameter: `IN` a
            // sub-select of the parameter's elements at the column's type, which
            // the planner makes a semi-join — a hash of the list, or the
            // column's index per element. As jsonb containment it was a filter
            // evaluated per row: 300 ids took 62–65 ms on 20,000 nodes against
            // 1.1 ms for the same literal list (D35).
            if let Expr::Param(p) = r {
                let ty = match l {
                    Expr::Func { name, args, .. }
                        if name.eq_ignore_ascii_case("id") && matches!(args.as_slice(), [Expr::Var(_)]) =>
                    {
                        Some("int8".to_string())
                    }
                    Expr::Prop(..) => self.type_of(l),
                    _ => None,
                };
                if let Some(sub) = ty.as_deref().filter(|t| *t != "jsonb").and_then(|t| param_elems(p, t)) {
                    let ls = self.expr(l, ty.as_deref())?;
                    return Ok(format!("({ls} IN ({sub}))"));
                }
            }
            let rs = self.expr(r, Some("jsonb"))?;
            // An untyped property read as text became a JSON string, which no
            // number in the list contains: `m.k IN [1, 2]` found nothing (D33).
            // Containment is membership for a scalar only: `[1, 2] @> [1]` holds
            // although `[1] IN [1, 2]` does not, so a list or map value looks
            // for an equal element instead.
            if self.dynamic_operand(l) {
                let lj = self.as_json(l)?;
                // Against a list parameter, a semi-join on jsonb equality (which
                // is containment for a scalar and the element test for a list or
                // map): the parameter is read once, not per row (D35).
                if let Expr::Param(p) = r {
                    let sub = param_elems(p, "jsonb").expect("jsonb has an element form");
                    return Ok(format!("({lj} IN ({sub}))"));
                }
                let e = self.fresh("in");
                return Ok(format!(
                    "(CASE WHEN jsonb_typeof({lj}) IN ('array', 'object') \
                       THEN EXISTS (SELECT 1 FROM jsonb_array_elements(({rs})::jsonb) {e}(v) \
                                    WHERE {e}.v = {lj}) \
                       ELSE ({rs}) @> {lj} END)"
                ));
            }
            let ls = self.expr(l, None)?;
            // A bare string literal has no type in PostgreSQL, and `to_jsonb`
            // is polymorphic — so `'T' IN labels(n)` failed to compile at all
            // with "could not determine polymorphic type". Numbers were fine
            // (they carry a type) and so were parameters, which is why this
            // showed up only for the literal form.
            let ls = match l {
                Expr::Lit(Lit::Str(_)) => format!("({ls})::text"),
                // A parameter compiles to its text (`->>`), and a number then sat in the list as
                // a string: `$id IN n.ids` never matched `[31, …]`. Its jsonb (`->`) keeps the type
                // (Studio patch 0007).
                Expr::Param(p) => return Ok(format!("(({rs}) @> jsonb_build_array({PARAM} -> {}))", sql_str(p))),
                _ => ls,
            };
            return Ok(format!("(({rs}) @> to_jsonb({ls}))"));
        }

        // String predicates work on text, so both sides are compiled *as* text
        // rather than cast afterwards. That distinction matters: a yielded or
        // unwound value is jsonb underneath, and `jsonb::text` keeps the JSON
        // quotes — `"Doc"` rather than `Doc` — so the comparison silently
        // matched nothing. Asking for text here makes the existing scalar
        // read-out (`#>> '{}'`) do the unquoting, and it is also the only form
        // that works for an untyped parameter.
        if matches!(
            op,
            BinOp::StartsWith | BinOp::EndsWith | BinOp::Contains | BinOp::Regex | BinOp::Concat
        ) {
            let ls = self.expr(l, Some("text"))?;
            let rs = self.expr(r, Some("text"))?;
            return Ok(match op {
                BinOp::StartsWith => format!("(({ls})::text LIKE ({rs})::text || '%')"),
                BinOp::EndsWith => format!("(({ls})::text LIKE '%' || ({rs})::text)"),
                BinOp::Contains => format!("(strpos(({ls})::text, ({rs})::text) > 0)"),
                BinOp::Regex => format!("(({ls})::text ~ ({rs})::text)"),
                _ => format!("(({ls})::text || ({rs})::text)"),
            });
        }

        // An untyped property against anything: read as text and cast to the
        // other side's type it failed on the first value of another type
        // (`invalid input syntax for type bigint: "abc"`), or met an integer as
        // `text = integer`; and `1 = '1'` came out true. Decide it on the JSON
        // value instead (D33).
        //
        // A value that crossed UNWIND or WITH is the same (D34): read at the
        // other side's type, `UNWIND [1.5] AS v … v > 1` failed on "1.5". Not
        // against a declared column, though, where it is still read at the
        // column's type so the column's index serves `n.k = row.k`.
        if matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
            let declared = |e: &Expr| matches!(e, Expr::Prop(..)) && self.type_of(e).is_some();
            // A parameter against another parameter or a literal: read as text
            // and cast to the other side's type, `$a < $b` compared 10 and 9
            // as strings and `$a < 5` failed on a string (D38). Against
            // anything else it keeps the other side's type, so `id(n) = $id`
            // and `n.k = $k` stay index lookups.
            let constant = |e: &Expr| matches!(e, Expr::Param(_)) || lit_kind(e).is_some() || matches!(e, Expr::Lit(Lit::Null));
            let param_const = |p: &Expr, other: &Expr| matches!(p, Expr::Param(_)) && constant(other);
            // Two literals of different kinds, a container or a null literal:
            // `1 = 's'` is false and `1 < true` null, where SQL failed (D38).
            let literal = |e: &Expr| lit_kind(e).is_some() || matches!(e, Expr::Lit(Lit::Null));
            let scalar = |e: &Expr| matches!(lit_kind(e), Some("number" | "string" | "boolean"));
            let odd_literals = literal(l) && literal(r) && !(scalar(l) && scalar(r) && lit_kind(l) == lit_kind(r));
            if self.untyped_prop(l)
                || self.untyped_prop(r)
                || (self.dynamic_value(l) && !declared(r))
                || (self.dynamic_value(r) && !declared(l))
                || param_const(l, r)
                || param_const(r, l)
                || odd_literals
            {
                return self.compare_json(op, l, r);
            }
            // A declared column against a value typed at run time (D48).
            for (c, v, op) in [(l, r, op), (r, l, flip_cmp(op))] {
                if let Some(s) = self.column_vs_dynamic(c, v, op, filter)? {
                    return Ok(s);
                }
            }
        }

        // `'a' + 'b'` is string concatenation, and so is a string with a
        // number; two untyped literals were `unknown + unknown` (D34).
        if op == BinOp::Add
            && matches!(
                (self.json_kind(l), self.json_kind(r)),
                (Some("string"), Some("string" | "number" | "boolean"))
                    | (Some("number" | "boolean"), Some("string"))
            )
        {
            // A float as it prints (D45: `'a' + 1.0e17` was "a1e+17").
            let text = |slf: &mut Self, e: &Expr| -> CResult<String> {
                let s = slf.expr(e, None)?;
                Ok(if slf.float_typed(e) { slf.float_text(&s) } else { s })
            };
            let ls = text(self, l)?;
            let rs = text(self, r)?;
            return Ok(format!("(({ls})::text || ({rs})::text)"));
        }

        let lhint = self.type_of(r);
        let rhint = self.type_of(l);

        // A declared column against a literal or another column of another
        // kind: `1 = '1'` is false in Cypher and `1 < 'a'` is null. The literal
        // was cast to the column's type instead — `p = '1'::int8` matched,
        // `p = 'abc'::int8` failed, `text = integer` had no operator — so
        // `(m:T {x: 1})` disagreed with `(m {x: 1})` restricted to T (D33). A
        // string literal against a date or time column is still read at the
        // column's type: it is how such a value is written.
        if matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
            if let (Some(lk), Some(rk)) = (self.static_kind(l), self.static_kind(r)) {
                let both_props = matches!(l, Expr::Prop(..)) && matches!(r, Expr::Prop(..));
                if (matches!(l, Expr::Prop(..)) || matches!(r, Expr::Prop(..)))
                    && (kinds_clash(lk, rk) || (both_props && lk != rk))
                {
                    let mut known = Vec::new();
                    for e in [l, r] {
                        if matches!(e, Expr::Prop(..)) {
                            known.push(format!("{} IS NOT NULL", self.expr(e, None)?));
                        }
                    }
                    let known = known.join(" AND ");
                    return Ok(match op {
                        BinOp::Eq => format!("(CASE WHEN {known} THEN false END)"),
                        BinOp::Ne => format!("(CASE WHEN {known} THEN true END)"),
                        _ => "NULL::bool".into(),
                    });
                }
            }
        }

        self.filter_pos = filter && op == BinOp::And;
        let mut ls = self.expr(l, lhint.as_deref())?;
        self.filter_pos = filter && op == BinOp::And;
        let mut rs = self.expr(r, rhint.as_deref())?;

        // An undeclared property reads out of jsonb as text. Compared against a
        // number that is `text = integer`, which PostgreSQL rejects outright —
        // so read the untyped side at the other side's type instead.
        if let (None, Some(t)) = (&rhint, &lhint) {
            if matches!(l, Expr::Prop(..)) && t.as_str() != "text" {
                ls = format!("({ls})::{t}");
            }
        }
        if let (None, Some(t)) = (&lhint, &rhint) {
            if matches!(r, Expr::Prop(..)) && t.as_str() != "text" {
                rs = format!("({rs})::{t}");
            }
        }

        // A property compared against a value that crossed `UNWIND` or `WITH`.
        // The property reads as text (or its declared type); the other side is
        // jsonb. PostgreSQL has no operator for that pair:
        //
        //     operator does not exist: text = jsonb
        //
        // `UNWIND $rows AS row … WHERE f.key = row.key` is the shape, and it is
        // how a batch looks something up — so this is not a corner.
        //
        // The jsonb side gives up its scalar and is read at the property's type.
        // Only this pairing is touched: a jsonb-to-jsonb comparison is already
        // right, and an expression that some other rule has already coerced must
        // not be coerced twice.
        //
        // Only when the jsonb side was compiled **without** a hint. A hint means
        // the other side had a declared type and the coercion already happened
        // above; extracting again produces `text #>> unknown`. The gap is the
        // undeclared property, which reads out of `__ext` and offers no type to
        // hint with — so both sides stayed as they were and met as text = jsonb.
        {
            let prop = |e: &Expr| matches!(e, Expr::Prop(..));
            if prop(l) && !prop(r) && rhint.is_none() && self.is_jsonb_valued(r) {
                rs = format!("(({rs}) #>> '{{}}')");
            } else if prop(r) && !prop(l) && lhint.is_none() && self.is_jsonb_valued(l) {
                ls = format!("(({ls}) #>> '{{}}')");
            }
        }

        // Against a constant, plain `=` is both Cypher's answer (null = 'x' is
        // null, not false) and the form a source database can use an index for
        // — `IS NOT DISTINCT FROM` reaches a foreign server intact but no
        // B-tree serves it, and a MySQL-dialect hop renders it as `<=>`.
        let constant = |e: &Expr| matches!(e, Expr::Param(_)) || matches!(e, Expr::Lit(x) if !matches!(x, Lit::Null));
        let plain = constant(l) || constant(r);

        // Arithmetic on declared numbers (D45). Floats: null where there is
        // no float value (overflow), as on the write path — `float_op`.
        // Integers: PostgreSQL's int8 operators, whose overflow error becomes
        // Cypher's (`value_fn::overflow_net`); an integer literal is an int8,
        // or `2147483647 + 1` was int4 arithmetic and overflowed.
        if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::Pow)
            && !(op == BinOp::Add && (self.is_jsonb_valued(l) || self.is_jsonb_valued(r)))
        {
            if op == BinOp::Pow || self.float_typed(l) || self.float_typed(r) {
                if let Some(f) = self.float_op(op, &format!("({ls})::float8"), &format!("({rs})::float8")) {
                    return Ok(f);
                }
            } else {
                let int_lit = |e: &Expr| matches!(e, Expr::Lit(Lit::Int(_)));
                if int_lit(l) {
                    ls = format!("{ls}::int8");
                }
                if int_lit(r) {
                    rs = format!("{rs}::int8");
                }
            }
        }

        Ok(match op {
            BinOp::Eq if plain => format!("({ls} = {rs})"),
            BinOp::Ne if plain => format!("({ls} <> {rs})"),
            // Cypher `+` is list concatenation when either side is a list.
            // PostgreSQL spells that `||` for jsonb — `+` has no such operator,
            // so `collect(a) + collect(b)` fails outright without this.
            BinOp::Add if self.is_jsonb_valued(l) || self.is_jsonb_valued(r) => {
                // A string literal has no type of its own for to_jsonb.
                let j = |e: &Expr, s: &str| match e {
                    Expr::Lit(Lit::Str(_)) => format!("to_jsonb(({s})::text)"),
                    _ => format!("to_jsonb({s})"),
                };
                format!("({} || {})", j(l, &ls), j(r, &rs))
            }
            // date ± duration is a date in Cypher; PostgreSQL makes it a timestamp (Studio patch 0007)
            BinOp::Add | BinOp::Sub
                if self.type_of(l).as_deref() == Some("date") && self.type_of(r).as_deref() == Some("interval") =>
            {
                let o = if matches!(op, BinOp::Add) { "+" } else { "-" };
                format!("(({ls} {o} {rs})::date)")
            }
            // Cypher `+` on strings concatenates — `toString(d) + 'T00:00:00+09:00'`
            BinOp::Add if self.type_of(l).as_deref() == Some("text") || self.type_of(r).as_deref() == Some("text") => {
                format!("(({ls})::text || ({rs})::text)")
            }
            BinOp::Add => format!("({ls} + {rs})"),
            BinOp::Sub => format!("({ls} - {rs})"),
            BinOp::Mul => format!("({ls} * {rs})"),
            BinOp::Div => format!("({ls} / NULLIF({rs}, 0))"),
            // Of a float, the float `%` of the write path (E45).
            BinOp::Mod if self.float_typed(l) || self.float_typed(r) => {
                float_mod(&format!("({ls})::float8"), &format!("({rs})::float8"))
            }
            BinOp::Mod => format!("(({ls})::numeric % NULLIF(({rs})::numeric, 0))"),
            // Cypher's `^` is a float even of two integers: `2 ^ 3` is 8.0
            // (D38) — a float8, given its fraction where it becomes jsonb (E45).
            BinOp::Pow => pow_sql(&format!("({ls})::float8"), &format!("({rs})::float8")),
            // Cypher's `=` is three-valued: `null = null` is null, so a WHERE
            // drops the row. `IS NOT DISTINCT FROM` said true and joined nulls
            // to nulls; it also never reaches a foreign server as a join or a
            // filter it can use — a WHERE join of two Databricks classes took
            // 51.6 s against 1.4 s for the same join written `{k: a.k}`, which
            // was always plain `=`.
            BinOp::Eq => {
                let eq = format!("({ls} = {rs})");
                let also = self
                    .unwound_list_filter(&ls, rhint.as_deref(), r)
                    .or_else(|| self.unwound_list_filter(&rs, lhint.as_deref(), l));
                match also {
                    Some(f) => format!("({eq} AND {f})"),
                    None => eq,
                }
            }
            BinOp::Ne => format!("({ls} <> {rs})"),
            BinOp::Lt => format!("({ls} < {rs})"),
            BinOp::Le => format!("({ls} <= {rs})"),
            BinOp::Gt => format!("({ls} > {rs})"),
            BinOp::Ge => format!("({ls} >= {rs})"),
            BinOp::And => format!("({ls} AND {rs})"),
            BinOp::Or => format!("({ls} OR {rs})"),
            BinOp::Xor => format!("(({ls}) <> ({rs}))"),
            BinOp::Concat => unreachable!("handled above"),
            // `::text` on a jsonb string keeps its quotes — `"c_doc"`, not
            // `c_doc` — so a jsonb operand never matched a plain one. It only
            // looked right when the other side was a literal, because the
            // literal's type propagated a hint that read the jsonb out first;
            // the same predicate against a parameter compared `"c_doc"` with
            // `c_d%` and quietly returned nothing.
            //
            // `as_text` reads either representation out to the same string, so
            // these no longer depend on a hint arriving.
            BinOp::StartsWith
            | BinOp::EndsWith
            | BinOp::Contains
            | BinOp::Regex => unreachable!("handled above"),
            BinOp::In => unreachable!("handled above"),
        })
    }

    /// A string argument as SQL text. A jsonb value — `head(xs)`, an element of
    /// a collected list — gives up its scalar: `::text` on jsonb keeps the JSON
    /// quotes. A scalar binding (UNWIND / WITH) is already read out by the hint.
    fn text_arg(&mut self, e: &Expr) -> CResult<String> {
        let sql = self.expr(e, Some("text"))?;
        let read_out = matches!(e, Expr::Var(v) if matches!(self.binds.get(v), Some(Bind::Scalar { .. })));
        Ok(if self.is_jsonb_valued(e) && !read_out {
            format!("(({sql}) #>> '{{}}')")
        } else {
            format!("({sql})::text")
        })
    }

    /// Could this be a string, as far as the compiler can tell? Not what is
    /// certainly a list (a literal, `collect()`, `labels()` …) and not what has
    /// a declared type; what remains is jsonb read at run time.
    fn maybe_string(&self, e: &Expr) -> bool {
        match e {
            Expr::Prop(..) => self.type_of(e).is_none(),
            Expr::Var(v) => matches!(self.binds.get(v), Some(Bind::Scalar { .. })),
            Expr::Func { name, .. } => {
                matches!(name.to_ascii_lowercase().as_str(), "head" | "last" | "element_at")
            }
            _ => false,
        }
    }

    /// The SQL type of an expression when we can determine it — used to drive
    /// parameter coercion.
    /// True when the expression's SQL value is jsonb rather than a scalar.
    fn is_jsonb_valued(&self, e: &Expr) -> bool {
        match e {
            Expr::List(_) | Expr::Map(_) | Expr::MapProjection { .. } => true,
            // 값이 jsonb 로 나오는 함수들. 리스트를 만드는 쪽(`collect(a) + collect(b)`)과
            // 리스트에서 원소를 꺼내는 쪽이 함께 온다 — 꺼낸 원소도 jsonb 라서,
            // 여기 빠지면 `coalesce(xs[0], '')` 가 jsonb 를 `::text` 로 캐스팅해
            // 따옴표가 남은 JSON 표현(`"payment"`)을 돌려준다(결함 13 과 같은 자리).
            Expr::Func { name, .. } if name.eq_ignore_ascii_case("coalesce") => self.coalesce_json(e),
            Expr::Func { name, args, .. } if self.dyn_unary(name, args) => true,
            Expr::Func { name, .. } => matches!(
                name.to_ascii_lowercase().as_str(),
                "collect"
                    | "labels"
                    | "keys"
                    | "split"
                    | "nodes"
                    | "relationships"
                    | "head"
                    | "last"
                    | "element_at"
                    | "range"
            ),
            Expr::ListComp { .. } => true,
            Expr::Case { .. } => self.mixed_numbers(e),
            Expr::Binary(op, l, r) => self.arith_is_dynamic(*op, l, r),
            Expr::Neg(a) => self.dynamic_value(a) || matches!(&**a, Expr::Param(_)),
            Expr::Var(v) => matches!(
                self.binds.get(v),
                Some(Bind::Node { .. }) | Some(Bind::Rel { .. }) | Some(Bind::Scalar { .. })
            ),
            _ => false,
        }
    }

    fn type_of(&self, e: &Expr) -> Option<String> {
        match e {
            Expr::Prop(base, p) => {
                let Expr::Var(v) = &**base else { return None };
                match self.binds.get(v) {
                    Some(Bind::Node { alias, tid }) => self.prop_sql(alias, *tid, p).1,
                    Some(Bind::Rel { alias: Some(a), tid, .. }) => self.rel_prop_sql(a, *tid, p).1,
                    _ => None,
                }
            }
            Expr::Lit(Lit::Int(_)) => Some("int8".into()),
            Expr::Lit(Lit::Float(_)) => Some("float8".into()),
            Expr::Lit(Lit::Bool(_)) => Some("bool".into()),
            Expr::Lit(Lit::Str(_)) => Some("text".into()),
            // Studio patch 0007
            Expr::Func { name, .. } => match name.to_ascii_lowercase().as_str() {
                "date" | "date.truncate" => Some("date".into()),
                "datetime" | "datetime.truncate" => Some("timestamptz".into()),
                "localdatetime" => Some("timestamp".into()),
                "duration" => Some("interval".into()),
                "tostring" | "toupper" | "upper" | "tolower" | "lower" | "trim" | "substring" | "replace"
                | "left" | "right" | "ltrim" | "rtrim" | "lpad" | "rpad" | "apoc.text.lpad" | "apoc.text.rpad" => {
                    Some("text".into())
                }
                _ => None,
            },
            // `'L' + toString(n.no)`: a string as soon as either side is one
            Expr::Binary(BinOp::Concat, ..) => Some("text".into()),
            Expr::Binary(BinOp::Add, l, r)
                if self.type_of(l).as_deref() == Some("text") || self.type_of(r).as_deref() == Some("text") =>
            {
                Some("text".into())
            }
            _ => None,
        }
    }

    /// Neo4j's temporal constructors, as PostgreSQL date/time types.
    ///
    /// `date()` · `date('2026-11-09')` · `date(n.when)` · `date({timezone: 'Asia/Seoul'})`,
    /// the same shapes for `datetime()` and `localdatetime()`, `duration('P1D')` ·
    /// `duration({days: 1, hours: 2})`, and `date.truncate('month', x)`.
    /// A `date ± duration` stays a date (see `binary`). Without these, "yesterday"
    /// or "the last 7 days" could only be asked by precomputing them outside.
    fn temporal(&mut self, f: &str, args: &[Expr]) -> CResult<String> {
        // a value given as text — a literal, a parameter, a jsonb scalar (UNWIND/WITH) — or a column
        let text_or_value = |c: &mut Self, x: &Expr| -> CResult<String> {
            let sql = c.expr(x, None)?;
            Ok(if c.is_jsonb_valued(x) { format!("(({sql}) #>> '{{}}')") } else { sql })
        };
        let timezone = |c: &mut Self, m: &[(String, Expr)]| -> CResult<Option<String>> {
            let mut tz = None;
            for (k, v) in m {
                match k.as_str() {
                    "timezone" => tz = Some(format!("({})::text", text_or_value(c, v)?)),
                    other => {
                        return Err(format!(
                            "{f}({{{other}: …}}) is not supported — give the value as a string, \
                             e.g. {f}('2026-11-09'), or {f}({{timezone: 'Asia/Seoul'}})"
                        ))
                    }
                }
            }
            Ok(tz)
        };
        Ok(match (f, args) {
            ("date", []) => "CURRENT_DATE".into(),
            ("datetime", []) => "now()".into(),
            ("localdatetime", []) => "localtimestamp".into(),
            ("date", [Expr::Map(m)]) => match timezone(self, m)? {
                Some(tz) => format!("((now() AT TIME ZONE {tz})::date)"),
                None => "CURRENT_DATE".into(),
            },
            // an instant is the same instant in every zone
            ("datetime", [Expr::Map(m)]) => {
                timezone(self, m)?;
                "now()".into()
            }
            ("localdatetime", [Expr::Map(m)]) => match timezone(self, m)? {
                Some(tz) => format!("(now() AT TIME ZONE {tz})"),
                None => "localtimestamp".into(),
            },
            ("date", [x]) => format!("(({})::date)", text_or_value(self, x)?),
            ("datetime", [x]) => format!("(({})::timestamptz)", text_or_value(self, x)?),
            ("localdatetime", [x]) => format!("(({})::timestamp)", text_or_value(self, x)?),
            ("duration", [Expr::Map(m)]) => {
                let mut parts = Vec::new();
                for (k, v) in m {
                    let unit = match k.as_str() {
                        "years" => "years",
                        "months" => "months",
                        "weeks" => "weeks",
                        "days" => "days",
                        "hours" => "hours",
                        "minutes" => "mins",
                        "seconds" => "secs",
                        other => {
                            return Err(format!(
                                "duration({{{other}: …}}): use years, months, weeks, days, hours, minutes, seconds"
                            ))
                        }
                    };
                    let val = text_or_value(self, v)?;
                    let cast = if unit == "secs" { "float8" } else { "int" };
                    parts.push(format!("{unit} => ({val})::{cast}"));
                }
                format!("make_interval({})", parts.join(", "))
            }
            // ISO 8601 — 'P1D', 'PT2H', 'P1Y2M' — is what PostgreSQL's interval input reads too
            ("duration", [x]) => format!("(({})::interval)", text_or_value(self, x)?),
            ("date.truncate" | "datetime.truncate", [unit, x]) => {
                let u = text_or_value(self, unit)?;
                let v = text_or_value(self, x)?;
                if f == "date.truncate" {
                    format!("(date_trunc(({u})::text, ({v})::timestamp)::date)")
                } else {
                    format!("date_trunc(({u})::text, ({v})::timestamptz)")
                }
            }
            _ => return Err(format!("{f}() got {} argument(s) it does not take", args.len())),
        })
    }


    /// A property with no declared column — read out of `__ext`, out of an
    /// unlabelled node's union branch, or per id through `og__node_prop` — whose
    /// type is only known once a row is read (D33).
    fn untyped_prop(&self, e: &Expr) -> bool {
        let Expr::Prop(base, p) = e else { return false };
        let Expr::Var(v) = &**base else { return false };
        match self.binds.get(v) {
            Some(Bind::Node { alias, tid }) => self.prop_sql(alias, *tid, p).1.is_none(),
            Some(Bind::Rel { alias: Some(a), tid, .. }) => self.rel_prop_sql(a, *tid, p).1.is_none(),
            Some(Bind::Rel { alias: None, .. }) => true,
            _ => false,
        }
    }

    /// Whether a comparison involving `e` has to be decided on the JSON value
    /// rather than on a SQL type fixed at compile time.
    fn dynamic_operand(&self, e: &Expr) -> bool {
        self.untyped_prop(e) || self.dynamic_value(e)
    }

    /// A value carried as jsonb whose type the compiler cannot know: a
    /// variable bound by UNWIND, WITH, a comprehension or a procedure, a key
    /// of such a map (`row.a`), a list element (`xs[0]`, `head`, `last`), an
    /// untyped property, and arithmetic over any of these (D34).
    fn dynamic_value(&self, e: &Expr) -> bool {
        match e {
            Expr::Var(v) => matches!(self.binds.get(v),
                Some(Bind::Scalar { sql }) if !matches!(self.sql_typed_scalars.get(sql), Some(None))),
            Expr::Prop(base, _) => match &**base {
                Expr::Var(v) if matches!(self.binds.get(v), Some(Bind::Scalar { .. })) => true,
                Expr::Var(_) => self.untyped_prop(e),
                // A key of a map literal, a parameter or another key (D45).
                _ => true,
            },
            Expr::Func { name, args, .. } => {
                matches!(name.to_ascii_lowercase().as_str(), "head" | "last" | "element_at")
                    || (name.eq_ignore_ascii_case("coalesce") && self.coalesce_json(e))
                    || self.dyn_unary(name, args)
            }
            Expr::Case { .. } => self.mixed_numbers(e),
            Expr::Neg(a) => self.dynamic_value(a) || matches!(&**a, Expr::Param(_)),
            Expr::Binary(op, l, r) => self.arith_is_dynamic(*op, l, r),
            _ => false,
        }
    }

    /// Whether `l op r` is arithmetic decided on the JSON values at run time.
    /// Not when `+` has a list on one side the compiler can see (that is list
    /// concatenation as before), nor when both sides have SQL types (plain
    /// SQL, no slowdown for declared properties). A parameter counts as
    /// untyped unless the other side is a declared column, which it is read
    /// at as before.
    fn arith_is_dynamic(&self, op: BinOp, l: &Expr, r: &Expr) -> bool {
        if !matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::Pow) {
            return false;
        }
        // A literal null: null whatever the other side is, through the one
        // form that types it (`null + null` was "operator is not unique").
        if matches!(l, Expr::Lit(Lit::Null)) || matches!(r, Expr::Lit(Lit::Null)) {
            return true;
        }
        let static_list = |e: &Expr| {
            self.is_jsonb_valued(e) && !self.dynamic_value(e) && !matches!(e, Expr::Map(_) | Expr::MapProjection { .. })
        };
        if op == BinOp::Add && (static_list(l) || static_list(r)) {
            return false;
        }
        let declared = |e: &Expr| matches!(e, Expr::Prop(..)) && self.type_of(e).is_some();
        // Not beside an integer column either: read at int8, a parameter 2.0
        // was an SQL error (E45). A float column reads any number.
        let declared_float = |e: &Expr| declared(e) && self.float_typed(e);
        let param = |p: &Expr, other: &Expr| matches!(p, Expr::Param(_)) && !declared_float(other);
        // A boolean, a map, or (but for `+`) a list in arithmetic: the run-time
        // form raises Cypher's type error, where plain SQL raised its own or —
        // `[1, 2] - 1` is jsonb's element removal — answered (D38).
        let odd = |e: &Expr| {
            matches!(self.json_kind(e), Some("boolean"))
                || (op != BinOp::Add && matches!(self.json_kind(e), Some("string")))
                || matches!(e, Expr::Map(_) | Expr::MapProjection { .. })
                || (op != BinOp::Add && static_list(e))
        };
        self.dynamic_value(l) || self.dynamic_value(r) || param(l, r) || param(r, l) || odd(l) || odd(r)
    }

    /// Whether a number is known at compile time to be an integer (`Some(true)`)
    /// or a float (`Some(false)`).
    fn static_int(&self, e: &Expr) -> Option<bool> {
        match e {
            Expr::Lit(Lit::Int(_)) => Some(true),
            Expr::Lit(Lit::Float(_)) => Some(false),
            Expr::Neg(a) => self.static_int(a),
            Expr::Var(_) if self.carried(e) == Some("int8") => Some(true),
            _ => match self.type_of(e).as_deref() {
                Some("int8" | "int4" | "int2") => Some(true),
                Some("float8" | "float4") => Some(false),
                _ => None,
            },
        }
    }

    /// `abs(x)` of a value typed at run time and `toInteger(x)` of one or of
    /// a string literal, through og__arith (D45): jsonb, typed at run time.
    /// Also of a value the compiler knows is no number (D47).
    fn dyn_unary(&self, name: &str, args: &[Expr]) -> bool {
        (name.eq_ignore_ascii_case("tointeger") || name.eq_ignore_ascii_case("abs"))
            && args.first().is_some_and(|x| self.value_unknown(x))
            && self.value_fns()
    }

    /// `ceil`, `floor`, `round`, `sqrt`, `sign`, `toFloat` of a value not
    /// known to be a number (D47): the value's JSON type is tested per row, a
    /// number computed as before (a float8, `sign` an int8), anything else
    /// the write path's answer — a type error, or for `toFloat` of a string
    /// the parsed number or null (og__arith). SQL's casts read a numeric
    /// string as a number, failed on the others with their own errors, and
    /// raised a float overflow for `toFloat('1e400')`.
    ///
    /// Not for run-time arithmetic other than `+` (`x * 0.5`, `-x`) or abs /
    /// toInteger of a run-time value: a number or null, or it has failed
    /// already — the test would only evaluate the operand twice.
    fn checked_num_fn(&self, name: &str, args: &[Expr]) -> bool {
        matches!(name.to_ascii_lowercase().as_str(), "ceil" | "floor" | "round" | "sqrt" | "sign" | "tofloat")
            && args.first().is_some_and(|x| {
                self.value_unknown(x)
                    && !matches!(x, Expr::Binary(BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::Pow, ..) | Expr::Neg(_))
                    && !self.dyn_unary_expr(x)
            })
            && self.value_fns()
    }

    /// A value whose type is only known at run time (typed at run time, a
    /// parameter), or known to be no number — a string, a boolean, a list, a
    /// map, a node (D47). A number the compiler can see is neither.
    fn value_unknown(&self, x: &Expr) -> bool {
        self.dynamic_value(x)
            || matches!(x, Expr::Param(_))
            || matches!(self.json_kind(x), Some("string" | "boolean"))
            || match x {
                // A node or relationship; a procedure's or WITH's typed
                // column is an SQL scalar, an UNWIND alias dynamic.
                Expr::Var(v) => matches!(self.binds.get(v), Some(Bind::Node { .. } | Bind::Rel { .. })),
                _ => self.is_jsonb_valued(x) && !self.dyn_unary_expr(x),
            }
            || self.type_of(x).is_some_and(|t| t.ends_with("[]") || t == "jsonb")
    }

    /// Whether `e` is itself a function `dyn_unary` sends to og__arith —
    /// jsonb, but a number or null.
    fn dyn_unary_expr(&self, e: &Expr) -> bool {
        matches!(e, Expr::Func { name, args, .. } if self.dyn_unary(name, args))
    }

    /// `sum(x)` of values the compiler knows are integers, which SQL sums as
    /// a numeric (`og__sum` checks its own total).
    fn int_sum(&self, e: &Expr) -> bool {
        let Expr::Func { name, args, .. } = e else { return false };
        let int = |x: &Expr| !self.dynamic_value(x) && self.static_int(x) == Some(true);
        name.eq_ignore_ascii_case("sum")
            && match args.first() {
                Some(Expr::Binary(BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod, l, r)) => {
                    int(l) && int(r)
                }
                Some(x) => int(x),
                None => false,
            }
    }

    /// The SQL type a `WITH` column held before it crossed as jsonb (D41).
    fn carried(&self, e: &Expr) -> Option<&'static str> {
        match e {
            Expr::Var(v) => match self.binds.get(v) {
                Some(Bind::Scalar { sql }) => self.sql_typed_scalars.get(sql).copied().flatten(),
                _ => None,
            },
            _ => None,
        }
    }

    /// The SQL type a `WITH` item's value is known to have, kept only where
    /// its jsonb form is always that JSON type: integers (always a JSON
    /// number), text (a string), bool. Not floats — `to_jsonb` writes NaN as
    /// the string "NaN" — nor anything else (D41).
    fn carried_type(&self, e: &Expr) -> Option<&'static str> {
        let int_or = |t: &str| match t {
            "int8" | "int4" | "int2" => Some("int8"),
            "text" => Some("text"),
            "bool" => Some("bool"),
            _ => None,
        };
        match e {
            Expr::Lit(Lit::Int(_)) => Some("int8"),
            Expr::Lit(Lit::Str(_)) => Some("text"),
            Expr::Lit(Lit::Bool(_)) => Some("bool"),
            Expr::Prop(..) => self.type_of(e).as_deref().and_then(int_or),
            Expr::Var(_) => self.carried(e),
            Expr::Func { name, args, .. }
                if name.eq_ignore_ascii_case("count") && args.len() == 1 =>
            {
                Some("int8")
            }
            _ => None,
        }
    }

    /// An `ORDER BY` key for a `WITH` column of a known type: the value
    /// itself, at that type. Its only other value is null, which sorts last
    /// as the type rank's null did (D41).
    fn carried_sort_key(&self, e: &Expr, j: &str) -> Option<String> {
        Some(match self.carried(e)? {
            "int8" => format!("({j})::int8"),
            "text" => format!("({j} #>> '{{}}')"),
            _ => format!("({j})::bool"),
        })
    }

    /// A number known at compile time to be one whose jsonb form is a JSON
    /// number: a numeric literal, an integer column, an integer `WITH`
    /// column (D41).
    fn number_known(&self, e: &Expr) -> bool {
        match e {
            Expr::Lit(Lit::Int(_) | Lit::Float(_)) => true,
            Expr::Neg(a) => self.number_known(a),
            Expr::Prop(..) => matches!(self.type_of(e).as_deref(), Some("int8" | "int4" | "int2")),
            Expr::Var(_) => self.carried(e) == Some("int8"),
            _ => false,
        }
    }

    /// Whether `e` compiles to a float8 — a Cypher float whose jsonb form
    /// must keep its fraction: `to_jsonb(5::float8)` is 5, an integer to any
    /// client (E45). Where such a value becomes jsonb (a result column, a
    /// `WITH` column, a list or map element, `collect`) it goes through
    /// `float_num` (a property read through `expr_for_output`, through
    /// `prop_out_json`).
    fn float_typed(&self, e: &Expr) -> bool {
        match e {
            Expr::Lit(Lit::Float(_)) => true,
            Expr::Prop(..) => matches!(self.type_of(e).as_deref(), Some("float8" | "float4")),
            Expr::Neg(a) => !self.is_jsonb_valued(e) && self.float_typed(a),
            Expr::Binary(op, l, r) => match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                    !self.arith_is_dynamic(*op, l, r)
                        && !self.is_jsonb_valued(e)
                        && (self.float_typed(l) || self.float_typed(r))
                        // `'a' + 1.5` is a string (it was formatted as a float
                        // and failed: og__float_json(text)).
                        && !(*op == BinOp::Add && (self.json_kind(l) == Some("string") || self.json_kind(r) == Some("string")))
                }
                BinOp::Pow => !self.arith_is_dynamic(*op, l, r),
                _ => false,
            },
            // Every result a float (or null): a float8, printed as one (D44).
            Expr::Case { .. } => !self.mixed_numbers(e) && self.results_float(e),
            Expr::Func { name, .. } if name.eq_ignore_ascii_case("coalesce") => {
                !self.mixed_numbers(e) && !self.is_jsonb_valued(e) && self.results_float(e)
            }
            Expr::Func { name, args, .. } => match name.to_ascii_lowercase().as_str() {
                "tofloat" | "ceil" | "floor" | "sqrt" | "round" | "rand" | "stdev" => true,
                "avg" => true,
                "abs" | "min" | "max" => {
                    args.first().is_some_and(|a| !self.dynamic_value(a) && self.float_typed(a))
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// The values a CASE or `coalesce` can take (not its conditions).
    fn results<'e>(e: &'e Expr) -> Vec<&'e Expr> {
        match e {
            Expr::Case { whens, else_, .. } => {
                whens.iter().map(|(_, v)| v).chain(else_.as_deref()).collect()
            }
            Expr::Func { name, args, .. } if name.eq_ignore_ascii_case("coalesce") => args.iter().collect(),
            _ => Vec::new(),
        }
    }

    /// A CASE or `coalesce` among whose results the compiler sees both a
    /// float and an integer: SQL would give them one type, float8.
    fn mixed_numbers(&self, e: &Expr) -> bool {
        let rs = Self::results(e);
        rs.iter().any(|x| self.float_typed(x)) && rs.iter().any(|x| self.static_int(x) == Some(true))
    }

    /// A key of a map carried as jsonb (`row.a` of `UNWIND $rows AS row`,
    /// `m.f` of `WITH n AS m`): read with `->` it keeps its JSON type.
    fn scalar_key(&self, e: &Expr) -> bool {
        matches!(e, Expr::Prop(b, _) if !matches!(&**b, Expr::Var(_)) || matches!(&**b, Expr::Var(v) if matches!(self.binds.get(v), Some(Bind::Scalar { .. }))))
    }

    /// Whether `coalesce(…)` is computed over jsonb: a branch is jsonb, a
    /// map key (read as text and cast to the first typed branch's type, 7.0
    /// failed as a bigint — D44), or integers and floats are mixed.
    fn coalesce_json(&self, e: &Expr) -> bool {
        let Expr::Func { args, .. } = e else { return false };
        self.mixed_numbers(e) || args.iter().any(|x| self.is_jsonb_valued(x) || self.scalar_key(x))
    }

    /// Whether a CASE or `coalesce` has a float among its results and only
    /// floats, nulls and values read at its type (an undeclared property).
    fn results_float(&self, e: &Expr) -> bool {
        let rs = Self::results(e);
        rs.iter().any(|x| self.float_typed(x))
            && rs.iter().all(|x| {
                matches!(x, Expr::Lit(Lit::Null)) || self.float_typed(x) || (self.untyped_prop(x) && matches!(e, Expr::Func { .. }))
            })
    }

    /// The float8 items of a projection (`float_typed`, a float column, or
    /// run-time arithmetic projected as a float — see `build_core`), each as
    /// the jsonb-ready numeric to put over its column `t.c{i}`; None for the
    /// others. Read before `build_core`, against the same bindings. Without
    /// aggregates the select below is flattened into the one above, so a
    /// computed column referenced by `float_num`'s several tests would be
    /// computed again for each: those take `float_out`, which reads it once.
    fn out_floats(&self, proj: &Projection) -> Vec<Option<String>> {
        if proj.items.iter().any(|i| matches!(i.expr, Expr::Star)) {
            return Vec::new();
        }
        let has_agg = proj.items.iter().any(|i| i.expr.is_aggregate());
        proj.items
            .iter()
            .enumerate()
            .map(|(k, i)| {
                let float = match &i.expr {
                    Expr::Binary(op @ (BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::Pow), l, r)
                        if self.arith_is_dynamic(*op, l, r) =>
                    {
                        self.dyn_float(*op, l, r)
                    }
                    e => self.float_typed(e),
                };
                let c = format!("t.c{k}");
                // Run-time arithmetic through og__arith is jsonb already.
                if let Expr::Binary(op, l, r) = &i.expr {
                    if self.rust_arith(*op, l, r) {
                        return None;
                    }
                }
                float.then(|| {
                    if self.value_fns() {
                        format!("og__float_json({c})")
                    } else if has_agg || matches!(i.expr, Expr::Prop(..) | Expr::Lit(_)) {
                        float_num(&c)
                    } else {
                        float_out(&c)
                    }
                })
            })
            .collect()
    }

    /// `l op r` for values whose types are known only at run time (D34),
    /// dispatched on their JSON types as Cypher does: number op number is a
    /// number (`/` of two integers — JSON numbers written without a fraction —
    /// divides as integers, toward zero; `^` is a float); `+` also
    /// concatenates lists (either side a list) and strings (a string with a
    /// string or a number). null propagates; any other pairing is a Cypher
    /// type error. Division or modulo by zero is null, as it is for declared
    /// columns.
    fn dyn_arith(&mut self, op: BinOp, l: &Expr, r: &Expr) -> CResult<String> {
        self.dyn_arith_as(op, l, r, Out::Json)
    }

    /// The same, as a numeric rather than jsonb — what an aggregate over it
    /// sums (`sum(v * 2)`), without building and taking apart a jsonb per row.
    /// Only numbers (and null) are valid there.
    fn dyn_arith_numeric(&mut self, op: BinOp, l: &Expr, r: &Expr) -> CResult<String> {
        self.dyn_arith_as(op, l, r, Out::Numeric)
    }

    /// Whether run-time arithmetic `l op r` is a float whatever the operands
    /// turn out to be: `^`, or an operand the compiler knows is a float (E45).
    fn dyn_float(&self, op: BinOp, l: &Expr, r: &Expr) -> bool {
        op == BinOp::Pow || self.static_int(l) == Some(false) || self.static_int(r) == Some(false)
    }

    /// Numbers follow Cypher's two number types (E45): two integers (JSON
    /// numbers without a fraction) give an integer, computed exactly as
    /// numeric; anything with a float is computed as float8 — the IEEE double
    /// the write path, a float literal, a float8 column and Neo4j compute
    /// with, so `0.1 + 0.2` has the same digits everywhere (as numeric it was
    /// 0.3 here and 0.30000000000000004 there). A float result is a numeric
    /// with a fraction (`float_out`), or with `Out::Float` the float8 itself,
    /// for a caller that formats it (`dyn_float` must hold).
    fn dyn_arith_as(&mut self, op: BinOp, l: &Expr, r: &Expr, out: Out) -> CResult<String> {
        let lj = self.as_json(l)?;
        let rj = self.as_json(r)?;
        if out == Out::Json && self.rust_arith(op, l, r) {
            return Ok(format!("og__arith({lj}, {rj}, {})", self.arith_code(op, l, r)));
        }
        let sym = match op {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Mod => "%",
            _ => "^",
        };
        // A declared number column is read as itself, not through its jsonb.
        let typed = |slf: &mut Self, e: &Expr, j: &str, t: &str| -> CResult<String> {
            Ok(match e {
                Expr::Prop(..) if slf.static_int(e).is_some() => format!("({})::{t}", slf.expr(e, None)?),
                _ => format!("({j})::{t}"),
            })
        };
        let (ln, rn) = (typed(self, l, &lj, "numeric")?, typed(self, r, &rj, "numeric")?);
        let (lf, rf) = (typed(self, l, &lj, "float8")?, typed(self, r, &rj, "float8")?);
        let float_sql = match self.float_op(op, &lf, &rf) {
            Some(f) => f,
            None => match op {
                BinOp::Div => format!("({lf} / NULLIF({rf}, 0))"),
                BinOp::Mod => float_mod(&lf, &rf),
                BinOp::Pow => pow_sql(&lf, &rf),
                _ => format!("({lf} {sym} {rf})"),
            },
        };
        // Integers in int8, whose overflow is Cypher's error (D45; in numeric
        // a result past i64 came out as a number), where the database has
        // the helpers — without them, the numeric form as before.
        let int_sql = if self.value_fns() && op != BinOp::Mod {
            let (l8, r8) = (typed(self, l, &lj, "int8")?, typed(self, r, &rj, "int8")?);
            match op {
                BinOp::Div => format!("(({l8} / NULLIF({r8}, 0)))::numeric"),
                _ => format!("(({l8} {sym} {r8}))::numeric"),
            }
        } else {
            match op {
                BinOp::Div => format!("div({ln}, NULLIF({rn}, 0))"),
                BinOp::Mod => format!("mod({ln}, NULLIF({rn}, 0))"),
                _ => format!("({ln} {sym} {rn})"),
            }
        };
        // Which operands may be either: their JSON number decides per row.
        let mut conds = Vec::new();
        let float = self.dyn_float(op, l, r);
        if !float {
            for (e, j) in [(l, &lj), (r, &rj)] {
                if self.static_int(e).is_none() {
                    conds.push(format!("scale(({j})::numeric) = 0"));
                }
            }
        }
        let int_test = conds.join(" AND ");
        let num = if out == Out::IntPart {
            if float {
                "NULL::numeric".into()
            } else if conds.is_empty() {
                int_sql
            } else {
                format!("(CASE WHEN {int_test} THEN {int_sql} END)")
            }
        } else if out == Out::FloatPart {
            if float {
                float_sql
            } else if conds.is_empty() {
                "NULL::float8".into()
            } else {
                format!("(CASE WHEN NOT ({int_test}) THEN {float_sql} END)")
            }
        } else if out == Out::Float {
            float_sql
        } else if float {
            float_out(&float_sql)
        } else if conds.is_empty() {
            int_sql
        } else {
            format!("(CASE WHEN {int_test} THEN {int_sql} ELSE {} END)", float_out(&float_sql))
        };
        let num = if out == Out::Json { format!("to_jsonb({num})") } else { num };
        // Both sides known to be numbers (a `WITH` column of an integer
        // column, a literal): the number arm is the only one that can apply,
        // and null propagates through it. The CASE read each side once more
        // per arm — re-evaluating a flattened `to_jsonb(column)` (D41).
        if self.number_known(l) && self.number_known(r) {
            return Ok(num);
        }
        let (tl, tr) = (format!("jsonb_typeof({lj})"), format!("jsonb_typeof({rj})"));
        let mut arms = vec![format!("WHEN {tl} = 'number' AND {tr} = 'number' THEN {num}")];
        if out == Out::FloatPart {
            return Ok(format!("(CASE {} END)", arms.join(" ")));
        }
        // null before lists: `[1] + null` is null, not [1, null] (D38).
        arms.push(format!("WHEN {tl} IS NULL OR {tr} IS NULL OR {tl} = 'null' OR {tr} = 'null' THEN NULL"));
        if op == BinOp::Add && out == Out::Json {
            // A float column in a list or a string keeps its fraction.
            let lo = if self.float_typed(l) { format!("to_jsonb({})", float_num(&self.expr(l, None)?)) } else { lj.clone() };
            let ro = if self.float_typed(r) { format!("to_jsonb({})", float_num(&self.expr(r, None)?)) } else { rj.clone() };
            arms.push(format!("WHEN {tl} = 'array' OR {tr} = 'array' THEN {lo} || {ro}"));
            // A string with a string, a number or a boolean (`'a' + true` is
            // "atrue", as in Neo4j — D38).
            arms.push(format!(
                "WHEN ({tl} = 'string' AND {tr} IN ('string', 'number', 'boolean')) \
                   OR ({tr} = 'string' AND {tl} IN ('number', 'boolean')) \
                 THEN to_jsonb(({lo} #>> '{{}}') || ({ro} #>> '{{}}'))"
            ));
        }
        // There is no function to raise an error with in every database this
        // SQL may run in; a failing cast carries the message. It depends on
        // the operands, so it is not folded at plan time.
        let err = format!(
            "{}::{}",
            self.raise_type_error(&format!("'Cypher type error: cannot apply {sym} to ' || {tl} || ' and ' || {tr}")),
            match out {
                Out::Json => "text::jsonb",
                Out::Numeric | Out::IntPart => "numeric",
                Out::Float | Out::FloatPart => "float8",
            }
        );
        Ok(format!("(CASE {} ELSE {err} END)", arms.join(" ")))
    }

    /// Unary minus of a value typed only at run time (D34).
    fn dyn_neg(&mut self, a: &Expr) -> CResult<String> {
        let j = self.as_json(a)?;
        if self.value_fns() {
            // In i64, as the write path (D45: -(-9223372036854775808) was
            // 9223372036854775808 here).
            return Ok(format!("og__arith({j}, '0'::jsonb, {})", super::value_fn::OP_NEG));
        }
        let err = self.raise_type_error(&format!("'Cypher type error: cannot apply unary - to ' || jsonb_typeof({j})"));
        Ok(format!(
            "(CASE jsonb_typeof({j}) WHEN 'number' THEN to_jsonb(- ({j})::numeric) \
             WHEN 'null' THEN NULL \
             ELSE {err}::text::jsonb END)"
        ))
    }

    /// A float8 `f` as a jsonb number that keeps its fraction (E45):
    /// og__float_json where the database has it (D44), else `float_num`.
    fn float_json(&self, f: &str) -> String {
        if self.value_fns() {
            format!("og__float_json({f})")
        } else {
            format!("to_jsonb({})", float_num(f))
        }
    }

    /// `col_json`, a float column through og__float_json where the database
    /// has it (D44).
    fn col_json(&self, c: &str, dt: &str) -> String {
        if matches!(dt, "float8" | "float4") && self.value_fns() {
            format!("og__float_json({c})")
        } else {
            col_json(c, dt)
        }
    }

    /// An SQL expression that raises the Cypher type error `msg` (an SQL
    /// text expression naming the operands' types, so it is not folded at
    /// plan time unless the error is certain), typed text. og__type_error
    /// raises it as itself (D44); without it, a failing cast carries it, as
    /// `invalid input syntax for type integer: "…"`.
    fn raise_type_error(&self, msg: &str) -> String {
        if self.value_fns() {
            format!("og__type_error({msg})")
        } else {
            format!("((({msg}))::int)::text")
        }
    }

    /// A scalar binding whose property is read as it always was: a node this
    /// statement carried, or a procedure's column (not a jsonb value).
    fn known_object(&self, sql: &str) -> bool {
        self.carried_nodes.contains(sql) || matches!(self.sql_typed_scalars.get(sql), Some(None))
    }

    /// Key `p` of `doc`, a jsonb value whose JSON type is known only at run
    /// time (D48): of a map, node or relationship (an object) the key, of null
    /// null, of anything else the Cypher type error the write path raises
    /// (`eval::prop_type_error`). Was null for every non-object. The type is
    /// tested only when the key reads null, so a found key costs what it did.
    fn prop_of_value(&self, doc: &str, p: &str, hint: Option<&str>) -> String {
        let read = json_key(doc, p, hint);
        let msg = format!(
            "{} || jsonb_typeof({doc}) || ' (expected a map, node or relationship)'",
            sql_str(&format!("{}: cannot read property '{p}' of a value of type ", super::eval::TYPE_ERROR))
        );
        let check = format!(
            "CASE WHEN coalesce(jsonb_typeof({doc}), 'object') IN ('object', 'null') THEN NULL ELSE {} END",
            self.raise_type_error(&msg)
        );
        match hint {
            Some("text") | None => format!("coalesce({read}, {check})"),
            Some(t) => format!("coalesce({read}, ({check})::{t})"),
        }
    }

    /// Whether run-time arithmetic `l op r` is compiled to `og__arith` (D44):
    /// the helpers exist and both operands are jsonb already (a value typed
    /// at run time, a parameter, a constant) — a declared column would be
    /// wrapped in `to_jsonb` per row, and two operands known to be numbers
    /// take the plain numeric form without any type test.
    fn rust_arith(&self, op: BinOp, l: &Expr, r: &Expr) -> bool {
        let native = |e: &Expr| {
            matches!(e, Expr::Lit(Lit::Null) | Expr::Param(_))
                || const_json(e).is_some()
                || self.dynamic_value(e)
        };
        self.arith_is_dynamic(op, l, r)
            && !(self.number_known(l) && self.number_known(r))
            && native(l)
            && native(r)
            && self.value_fns()
    }

    /// The `op` argument of og__arith / og__sum for `l op r`.
    fn arith_code(&self, op: BinOp, l: &Expr, r: &Expr) -> i32 {
        use super::value_fn::*;
        let code = match op {
            BinOp::Add => OP_ADD,
            BinOp::Sub => OP_SUB,
            BinOp::Mul => OP_MUL,
            BinOp::Div => OP_DIV,
            BinOp::Mod => OP_MOD,
            _ => OP_POW,
        };
        if self.dyn_float(op, l, r) { code | OP_FLOAT } else { code }
    }

    /// Any expression as jsonb, for comparing it with a value whose type is
    /// known only at run time: constants become one jsonb constant, an untyped
    /// property keeps its JSON type (`->`, not `->>`), a typed value goes
    /// through `to_jsonb`. jsonb equality is Cypher's value equality for these
    /// values: `1 = 1.0` (numbers compare as numerics), `1 <> '1'`, lists
    /// element by element, and SQL NULL (a missing property) stays NULL.
    fn as_json(&mut self, e: &Expr) -> CResult<String> {
        if let Expr::Lit(Lit::Null) = e {
            return Ok("NULL::jsonb".into());
        }
        if let Some(c) = const_json(e) {
            return Ok(format!("{}::jsonb", sql_str(&c)));
        }
        if self.untyped_prop(e) || matches!(e, Expr::Prop(..)) {
            return self.expr_for_output(e);
        }
        if let Expr::Param(p) = e {
            return Ok(format!("({PARAM} -> {})", sql_str(p)));
        }
        if self.is_jsonb_valued(e) {
            return self.expr(e, None);
        }
        self.jsonb_arg(e)
    }

    /// The JSON type a value is known to have at compile time, if any.
    /// The kind a declared property or a literal is known to have.
    fn static_kind(&self, e: &Expr) -> Option<&'static str> {
        match e {
            Expr::Prop(..) => self.type_of(e).as_deref().and_then(col_kind),
            _ => lit_kind(e),
        }
    }

    fn json_kind(&self, e: &Expr) -> Option<&'static str> {
        self.type_of(e)
            .as_deref()
            .and_then(sql_kind)
            .or_else(|| lit_kind(e))
            .filter(|k| matches!(*k, "number" | "string" | "boolean"))
    }

    /// `c op v` for `c` a declared property and `v` a value whose type is
    /// known only at run time: a list element (`e[0]`, `head`, `last`), a
    /// map's key (`m.k`, `$m.k`), a parameter's element, a value unwound or
    /// carried through WITH, `coalesce` over such values (D48). `v` was read
    /// at the column's type — a list element not at all (`bigint = jsonb`),
    /// the rest by a cast that failed on a value of another kind (`invalid
    /// input syntax for type bigint: "x"`). Now see `column_vs_json`: the
    /// column keeps its index, and a value of another kind matches nothing.
    /// None where this does not apply. The batch lookup `{k: r.key}` of
    /// `UNWIND $rows AS r` keeps its form (`unwound_list_filter`), and so
    /// does a bare variable (see `dynamic_vs_column`).
    fn column_vs_dynamic(&mut self, c: &Expr, v: &Expr, op: BinOp, filter: bool) -> CResult<Option<String>> {
        if !matches!(c, Expr::Prop(..)) || !self.dynamic_value(v) || self.untyped_prop(v) {
            return Ok(None);
        }
        let Some(t) = self.type_of(c) else { return Ok(None) };
        let col = self.expr(c, None)?;
        self.dynamic_vs_column(&col, &t, v, op, filter)
    }

    /// [`Compiler::column_vs_dynamic`] for the column `col` of SQL type `t`.
    fn dynamic_vs_column(&mut self, col: &str, t: &str, v: &Expr, op: BinOp, filter: bool) -> CResult<Option<String>> {
        // A bare variable (`UNWIND $ids AS id … {k: id}`, the batch lookup)
        // keeps its form too: its cast read the value once, the path query
        // made that lookup 25-45% slower (2.9 → 3.6-4.1 ms for 1,000 rows),
        // and a list of ids of another kind than the column is no use.
        if json_at_column(t).is_none()
            || matches!(v, Expr::Var(_))
            || self.unwound_list_filter(col, Some(t), v).is_some()
        {
            return Ok(None);
        }
        let j = self.as_json(v)?;
        Ok(column_vs_json(col, t, &j, op, filter))
    }

    /// `l op r` decided on the JSON values (D33). `=`/`<>` are jsonb equality.
    /// An ordering compares numbers with numbers, strings with strings and
    /// booleans with booleans; any other pairing is null, as in Cypher —
    /// jsonb's own cross-type order (string < number < boolean) is not.
    fn compare_json(&mut self, op: BinOp, l: &Expr, r: &Expr) -> CResult<String> {
        // An unlabelled node's property ordered against a number or string
        // constant: its branch reads it as a number (or string), NULL for any
        // other type — the same unknown the JSON comparison gives — without
        // building a jsonb per row (D41).
        if let Some(s) = match op {
            BinOp::Lt => Some(("<", ">")),
            BinOp::Le => Some(("<=", ">=")),
            BinOp::Gt => Some((">", "<")),
            BinOp::Ge => Some((">=", "<=")),
            _ => None,
        } {
            for (a, b, sym) in [(l, r, s.0), (r, l, s.1)] {
                let Expr::Prop(base, p) = a else { continue };
                let Expr::Var(v) = &**base else { continue };
                let Some(Bind::Node { alias, tid }) = self.binds.get(v).cloned() else { continue };
                if let Some((view, c)) = self.unlabelled_view_const(&alias, tid, p, b) {
                    if !c.ends_with("::numeric") {
                        return Ok(format!("({view} {sym} {c})"));
                    }
                    // The path comparison answers false, not unknown, for a
                    // JSON null; the jsonb is read only when the view is NULL.
                    let j = self.unlabelled_prop(&alias, p);
                    return Ok(format!(
                        "COALESCE({view} {sym} {c}, CASE WHEN {j} = 'null'::jsonb THEN false END)"
                    ));
                }
            }
        }
        let lj = self.as_json(l)?;
        let rj = self.as_json(r)?;
        // A JSON null — a parameter's, an unwound element's — is null, so
        // `$a = $b` with a null is null, not false (D38). Not on a property
        // read, which is SQL NULL when missing and keeps its index.
        let nullable = |e: &Expr| matches!(e, Expr::Param(_) | Expr::Var(_) | Expr::Func { .. } | Expr::Binary(..))
            || matches!(e, Expr::Prop(b, _) if !matches!(&**b, Expr::Var(v) if matches!(self.binds.get(v), Some(Bind::Node { .. } | Bind::Rel { .. }))));
        let eq_side = |e: &Expr, j: &str| if nullable(e) { format!("NULLIF({j}, 'null'::jsonb)") } else { j.to_string() };
        let sym = match op {
            BinOp::Eq => return Ok(format!("({} = {})", eq_side(l, &lj), eq_side(r, &rj))),
            BinOp::Ne => return Ok(format!("({} <> {})", eq_side(l, &lj), eq_side(r, &rj))),
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            _ => unreachable!("compare_json is only called for comparisons"),
        };
        // Against a number or boolean constant a JSON path predicate decides it
        // with one evaluation of the other side (a hop-reached node's property
        // is a function call): SQL/JSON compares only like with like, anything
        // else is unknown — NULL — as in Cypher. Not for strings: a path
        // compares them by code point, jsonb and text by the collation.
        let path_const = |e: &Expr| match e {
            Expr::Lit(Lit::Int(_) | Lit::Float(_) | Lit::Bool(_)) | Expr::Neg(_) => const_json(e),
            _ => None,
        };
        let flipped = |s: &'static str| match s {
            "<" => ">",
            "<=" => ">=",
            ">" => "<",
            _ => "<=",
        };
        if let Some(c) = path_const(r) {
            return Ok(format!("jsonb_path_match({lj}, {})", sql_str(&format!("strict $ {sym} {c}"))));
        }
        if let Some(c) = path_const(l) {
            let s = flipped(sym);
            return Ok(format!("jsonb_path_match({rj}, {})", sql_str(&format!("strict $ {s} {c}"))));
        }
        let guard = match (self.json_kind(l), self.json_kind(r)) {
            (_, Some(k)) => format!("jsonb_typeof({lj}) = '{k}'"),
            (Some(k), None) => format!("jsonb_typeof({rj}) = '{k}'"),
            (None, None) => format!(
                "jsonb_typeof({lj}) = jsonb_typeof({rj}) \
                 AND jsonb_typeof({lj}) IN ('number', 'string', 'boolean')"
            ),
        };
        Ok(format!("(CASE WHEN {guard} THEN {lj} {sym} {rj} END)"))
    }

    /// Property `prop` of node `alias`, when it is an unlabelled node read
    /// through the union, read as the kind of constant `b` (a number or a
    /// string), with `b` at that SQL type (D41).
    fn unlabelled_view_const(&self, alias: &str, tid: Option<i32>, prop: &str, b: &Expr) -> Option<(String, String)> {
        if tid.is_some() || !self.is_unlabelled(alias) || prop == "_id" {
            return None;
        }
        match b {
            Expr::Lit(Lit::Str(x)) => Some((self.unlabelled_view(alias, prop, false), sql_str(x))),
            Expr::Lit(Lit::Int(_) | Lit::Float(_)) => {
                let c = format!("{}::numeric", sql_str(&const_json(b)?));
                Some((self.unlabelled_view(alias, prop, true), c))
            }
            Expr::Neg(n) if matches!(&**n, Expr::Lit(Lit::Int(_) | Lit::Float(_))) => {
                let c = format!("{}::numeric", sql_str(&const_json(b)?));
                Some((self.unlabelled_view(alias, prop, true), c))
            }
            _ => None,
        }
    }

    fn func(&mut self, name: &str, args: &[Expr], distinct: bool) -> CResult<String> {
        let lname = name.to_ascii_lowercase();
        let d = if distinct { "DISTINCT " } else { "" };

        // Aggregates
        match lname.as_str() {
            "count" => {
                // `count(n)` counts bound nodes. The id says whether one is bound
                // (an OPTIONAL MATCH miss leaves it NULL) and, being unique,
                // counts DISTINCT the same — without building each node's json.
                if let Some(Expr::Var(v)) = args.first() {
                    if let Some(Bind::Node { alias, .. }) = self.binds.get(v) {
                        return Ok(format!("count({d}{alias}.id)"));
                    }
                }
                // A JSON null in a value typed at run time is a null too (D34).
                if let Some(x) = args.first().filter(|x| self.dynamic_value(x)) {
                    let j = self.as_json(x)?;
                    return Ok(format!("count({d}NULLIF({j}, 'null'::jsonb))"));
                }
                return Ok(if matches!(args.first(), Some(Expr::Star)) || args.is_empty() {
                    "count(*)".into()
                } else {
                    format!("count({d}{})", self.expr(&args[0], None)?)
                })
            }
            // Over values typed only at run time (UNWIND, WITH, `row.a`) there
            // is no sum(jsonb) (D34). A sum is numeric, so a sum of integers
            // is an integer; avg is a float. min/max take numbers before
            // strings before booleans for min and the reverse for max, as
            // Neo4j's do over mixed values; lists and maps take no part.
            // One aggregate reading each value once (D44); DISTINCT is over
            // the values summed, which the SQL forms below keep.
            "sum" if !distinct && matches!(&args[0], Expr::Binary(op, l, r) if self.rust_arith(*op, l, r)) => {
                let Expr::Binary(op, l, r) = &args[0] else { unreachable!() };
                let (lj, rj) = (self.as_json(l)?, self.as_json(r)?);
                return Ok(format!("og__sum({lj}, {rj}, {})", self.arith_code(*op, l, r)));
            }
            "sum" if !distinct
                && (self.dynamic_value(&args[0]) || matches!(args[0], Expr::Param(_)))
                && !matches!(&args[0], Expr::Binary(op, l, r) if self.arith_is_dynamic(*op, l, r))
                && self.value_fns() =>
            {
                let j = self.as_json(&args[0])?;
                return Ok(format!("og__sum({j})"));
            }
            "sum" | "avg" if matches!(&args[0], Expr::Binary(op, l, r) if self.arith_is_dynamic(*op, l, r)) => {
                let Expr::Binary(op, l, r) = &args[0] else { unreachable!() };
                // A float is summed as float8, as the write path sums f64s
                // (E45); a sum whose total has no fraction had only integers.
                if self.dyn_float(*op, l, r) {
                    let f = self.dyn_arith_as(*op, l, r, Out::Float)?;
                    return Ok(match lname.as_str() {
                        "sum" => format!("COALESCE({}, 0)", float_out(&format!("sum({d}{f})"))),
                        _ => format!("avg({d}{f})"),
                    });
                }
                if lname == "avg" {
                    let n = self.dyn_arith_numeric(*op, l, r)?;
                    return Ok(format!("avg({d}({n})::float8)"));
                }
                if self.static_int(l) == Some(true) && self.static_int(r) == Some(true) {
                    let n = self.dyn_arith_numeric(*op, l, r)?;
                    return Ok(format!("COALESCE(sum({d}{n}), 0)"));
                }
                let i = self.dyn_arith_as(*op, l, r, Out::IntPart)?;
                let f = self.dyn_arith_as(*op, l, r, Out::FloatPart)?;
                return Ok(dyn_sum(&format!("sum({d}{i})"), &format!("sum({d}{f})")));
            }
            "sum" | "avg" | "min" | "max" if self.dynamic_value(&args[0]) || matches!(args[0], Expr::Param(_)) => {
                let j = self.as_json(&args[0])?;
                let v = format!("NULLIF({j}, 'null'::jsonb)");
                return Ok(match lname.as_str() {
                    // Integers exactly; if any is a float (the total has a
                    // fraction), the float8 sum the write path's f64 gives (E45).
                    "sum" => dyn_sum(
                        &format!("sum({d}(CASE WHEN scale(({v})::numeric) = 0 THEN ({v})::numeric END))"),
                        &format!("sum({d}(CASE WHEN scale(({v})::numeric) > 0 THEN ({v})::float8 END))"),
                    ),
                    "avg" => format!("avg({d}({v})::float8)"),
                    _ => {
                        let pick = |kind: &str, sql: String| {
                            format!("(CASE WHEN jsonb_typeof({j}) = '{kind}' THEN {sql} END)")
                        };
                        let num = format!("to_jsonb({lname}({d}{}))", pick("number", format!("({j})::numeric")));
                        let txt = format!("to_jsonb({lname}({d}{}))", pick("string", format!("({j} #>> '{{}}')")));
                        let agg = if lname == "min" { "bool_and" } else { "bool_or" };
                        let boo = format!("to_jsonb({agg}({}))", pick("boolean", format!("({j})::bool")));
                        // Cypher orders strings before booleans before
                        // numbers: min looks for a string first, max for a
                        // number (D38; it was numbers first for min).
                        if lname == "min" {
                            format!("COALESCE({txt}, {boo}, {num})")
                        } else {
                            format!("COALESCE({num}, {boo}, {txt})")
                        }
                    }
                });
            }
            // The sum of nothing is 0, not null (D38).
            "sum" => {
                let a = self.expr(&args[0], None)?;
                // A float sum keeps its fraction; the sum of nothing is 0 (E45).
                if self.float_typed(&args[0]) {
                    return Ok(format!("COALESCE({}, 0)", float_out(&format!("sum({d}{a})"))));
                }
                return Ok(format!("COALESCE(sum({d}{a}), 0)"));
            }
            // A float, also of integers, as the write path's f64 mean (E45).
            "avg" => {
                let a = self.expr(&args[0], None)?;
                return Ok(format!("avg({d}({a})::float8)"));
            }
            "min" | "max" => {
                let a = self.expr(&args[0], None)?;
                return Ok(format!("{lname}({d}{a})"));
            }
            "collect" => {
                // A property without a column keeps its JSON type: read as
                // text, `collect(m.a)` of an unlabelled m gave ["2"] (D38).
                // A map key likewise (D44: `collect(m.f)` gave ["7.0"]).
                let untyped = self.untyped_prop(&args[0]) || self.scalar_key(&args[0]);
                let a = if untyped { self.expr_for_output(&args[0])? } else { self.expr(&args[0], None)? };
                // Cypher 의 collect 는 대상이 없으면 빈 리스트를 낸다.
                // `jsonb_agg` 는 NULL 을 내므로 그대로 두면 호출부가
                // `[]` 를 기대하는 자리에서 None 을 받는다.
                // Nulls are not collected (D38: an unwound null, an OPTIONAL
                // MATCH miss, a missing property were).
                let keep = if untyped || self.is_jsonb_valued(&args[0]) {
                    format!("({a}) IS NOT NULL AND jsonb_typeof({a}) <> 'null'")
                } else {
                    format!("({a}) IS NOT NULL")
                };
                // Floats keep their fraction (E45).
                let v = if !untyped && self.float_typed(&args[0]) { self.float_json(&a) } else { a.clone() };
                return Ok(format!("coalesce(jsonb_agg({d}{v}) FILTER (WHERE {keep}), '[]'::jsonb)"));
            }
            "stdev" => {
                let a = self.expr(&args[0], None)?;
                return Ok(format!("stddev_samp(({a})::float8)"));
            }
            // Of a value typed at run time or a string literal, as the write
            // path's (D45): a cast of jsonb or text failed on "3" or 2.7.
            "tointeger" if self.dyn_unary(name, args) => {
                let j = self.as_json(&args[0])?;
                return Ok(format!("og__arith({j}, '0'::jsonb, {})", super::value_fn::OP_TOINT));
            }
            // Of a value typed at run time there was no abs at all (`abs(jsonb)
            // does not exist`); an integer's is exact, and abs of i64::MIN an
            // overflow (D45).
            "abs" if self.dyn_unary(name, args) => {
                let j = self.as_json(&args[0])?;
                return Ok(format!("og__arith({j}, '0'::jsonb, {})", super::value_fn::OP_ABS));
            }
            // Of a value the compiler does not know to be a number: a number
            // as before, anything else the write path's answer (D47).
            "ceil" | "floor" | "round" | "sqrt" | "sign" | "tofloat" if self.checked_num_fn(name, args) => {
                let j = self.as_json(&args[0])?;
                let n = format!("({j})");
                let (num, ty) = match lname.as_str() {
                    "ceil" => (format!("ceil({n}::float8)"), "float8"),
                    "floor" => (format!("floor({n}::float8)"), "float8"),
                    "round" => (format!("(round({n}::numeric))::float8"), "float8"),
                    "sqrt" => (format!("sqrt((CASE WHEN {n}::float8 >= 0 THEN {n}::float8 END))"), "float8"),
                    "sign" => (format!("sign({n}::float8)::int8"), "int8"),
                    _ => (format!("{n}::float8"), "float8"),
                };
                let string = if lname == "tofloat" {
                    format!(
                        "WHEN 'string' THEN (og__arith({j}, '0'::jsonb, {}))::float8 ",
                        super::value_fn::OP_TOFLOAT
                    )
                } else {
                    String::new()
                };
                let fname = match lname.as_str() {
                    "tofloat" => "toFloat()".to_string(),
                    other => format!("{other}()"),
                };
                let err = self.raise_type_error(&format!(
                    "'Cypher type error: cannot apply {fname} to ' || jsonb_typeof({j})"
                ));
                return Ok(format!(
                    "(CASE jsonb_typeof({j}) WHEN 'number' THEN {num} WHEN 'null' THEN NULL \
                     {string}ELSE (CASE WHEN {j} IS NOT NULL THEN ({err})::{ty} END) END)"
                ));
            }
            // Functions that consume a *list*. An undeclared property is read
            // with `->>`, which is text, and jsonb has no operator against
            // text — `hr.coupled_domains[0]` reached PostgreSQL as
            // `text -> integer`. Reading the container the way a result is
            // read keeps it jsonb; a declared column gets wrapped. Both
            // shapes then arrive as the array they actually are.
            "size" | "length"
                if matches!(&args[0], Expr::Var(v)
                    if matches!(self.binds.get(v), Some(Bind::Scalar { sql }) if self.rel_list_sizes.contains_key(sql))) =>
            {
                let Expr::Var(v) = &args[0] else { unreachable!() };
                let Some(Bind::Scalar { sql }) = self.binds.get(v) else { unreachable!() };
                return Ok(self.rel_list_sizes[sql].clone());
            }
            // `size()` / `length()` of a *string* is its length in characters. Both
            // went to `jsonb_array_length` whatever the argument was, so
            // `size(toString(n.no))` reached PostgreSQL as
            // `jsonb_array_length(text)` ("function does not exist").
            "size" | "length" if self.type_of(&args[0]).as_deref() == Some("text") => {
                let a = self.text_arg(&args[0])?;
                return Ok(format!("char_length({a})"));
            }
            // A value whose type is only known when it is read — an undeclared
            // property, an unwound element, `head(xs)` — may be either.
            "size" | "length" if self.maybe_string(&args[0]) => {
                let c = self.expr_for_output(&args[0])?;
                return Ok(format!(
                    "(CASE jsonb_typeof({c}) WHEN 'string' THEN char_length({c} #>> '{{}}') \
                     WHEN 'null' THEN NULL ELSE jsonb_array_length({c}) END)"
                ));
            }
            "head" | "last" | "element_at" | "size" | "length" => {
                // A parameter as the JSON it is (`->>` made `$l[1]` `text ->
                // integer`, D48).
                let c = match &args[0] {
                    p @ Expr::Param(_) if lname != "size" && lname != "length" => self.as_json(p)?,
                    a => self.expr_for_output(a)?,
                };
                // Out of range is NULL, not an error — `head([])` is null in
                // Cypher and callers lean on that.
                return Ok(match lname.as_str() {
                    "head" => format!("({c} -> 0)"),
                    "last" => format!("({c} -> -1)"),
                    "size" | "length" => format!("jsonb_array_length({c})"),
                    _ => {
                        let i = self.expr(&args[1], None)?;
                        // ⚠ `x[i]` 는 **한 문법에 두 연산**이다 — `i` 가 숫자면 리스트
                        // 색인, 문자열이면 맵 조회다. 무조건 `::int` 로 만들면
                        // `n[k] for k IN keys(n)` — 노드의 속성을 도는 **보통의 길** —
                        // 이 `cannot cast jsonb string to type integer` 로 죽는다.
                        //
                        // ⚠ 2026-10-29 실측: 상류 고침(9b88b3a)이 아래쪽 함수 갈래에
                        // 같은 판단을 더했는데, **여기서 먼저 잡아** 닿지 않았다.
                        // 한 이름을 두 곳에서 다루면 앞의 것이 이긴다.
                        //
                        // 키의 타입을 컴파일 시점에 알면 연산자를 바로 내고, 모르면
                        // (리스트 내포의 바인더는 jsonb 다) 값의 json 타입으로 고른다.
                        match self.type_of(&args[1]).as_deref() {
                            Some("int8") => format!("({c} -> ({i})::int)"),
                            Some("text") => format!("({c} -> ({i})::text)"),
                            _ => format!(
                                "(CASE WHEN jsonb_typeof(to_jsonb({i})) = 'number' \
                                 THEN {c} -> ((to_jsonb({i}) #>> '{{}}')::int) \
                                 ELSE {c} -> (to_jsonb({i}) #>> '{{}}') END)"
                            ),
                        }
                    }
                });
            }
            "date" | "datetime" | "localdatetime" | "duration" | "date.truncate" | "datetime.truncate" => {
                return self.temporal(&lname, args);
            }
            _ => {}
        }

        // id(), elementId(), labels() and type() of a bound variable read its
        // id or type id, not its value: building the value (a node's json,
        // with its `_type` names) was most of what labels() cost a compile
        // (D44), and an unlabelled node's union computed it per row for
        // nothing.
        let by_var = matches!(lname.as_str(), "id" | "elementid" | "labels" | "type")
            && matches!(args, [Expr::Var(v)] if self.binds.contains_key(v));
        let mut a = Vec::new();
        for x in args {
            a.push(if by_var { String::new() } else { self.expr(x, None)? });
        }
        // A string carried as jsonb, read as text, keeps its JSON quotes:
        // `toUpper(v)` of an unwound 'a' was "\"A\"" (D34).
        let text_args = match lname.as_str() {
            "toupper" | "upper" | "tolower" | "lower" | "trim" | "substring" => 1,
            "replace" => 3,
            "split" => 2,
            _ => 0,
        };
        for (x, sql) in args.iter().zip(a.iter_mut()).take(text_args) {
            if self.is_jsonb_valued(x) && !matches!(x, Expr::List(_) | Expr::Map(_)) {
                *sql = format!("(({sql}) #>> '{{}}')");
            }
        }

        Ok(match lname.as_str() {
            "id" => {
                let Some(Expr::Var(v)) = args.first() else {
                    return Err("id() expects a pattern variable".into());
                };
                self.element_id_sql(v, "id")?
            }
            // `elementId()` is Neo4j's stable string handle for an element.
            // Ours is the int8 identifier; rendering it as text is the whole
            // difference, and it round-trips through `id()` unchanged.
            "elementid" => {
                let Some(Expr::Var(v)) = args.first() else {
                    return Err("elementId() expects a pattern variable".into());
                };
                let inner = self.element_id_sql(v, "elementId")?;
                format!("({inner})::text")
            }
            // `type(r)` is one name. `labels(n)` is a *list* in Cypher, and here
            // a node genuinely carries every name on its supertype chain — that
            // is what the type hierarchy means. Returning the chain is what lets
            // `'Foo' IN labels(n)` and `[l IN labels(n) …]` mean what they mean
            // in Neo4j against a `(:Super:Sub)`-shaped graph.
            "labels" => {
                let Some(Expr::Var(v)) = args.first() else {
                    return Err("labels() expects a pattern variable".into());
                };
                // An unlabelled binding's type is a constant in each branch of
                // its union, and so are its labels: computed here, not per row.
                if let Some(Bind::Node { alias, tid: None }) = self.binds.get(v) {
                    if let Some(n) = self.unlabelled.borrow_mut().get_mut(alias) {
                        n.labels = true;
                        return Ok(format!("{alias}.og_l"));
                    }
                }
                let tid = self.type_id_sql(v, "labels")?;
                let per_row = format!(
                    "to_jsonb(ARRAY(SELECT og_type_name(t) FROM unnest(og_supertypes({tid})) AS t))"
                );
                // A node read per id (reached by a hop, named by id): its
                // type is one of the graph's stored types, whose labels are
                // constants here — a CASE on the type id instead of a
                // catalog walk per row (about 60µs a row, D31). Any other
                // type id (none expected) still takes the per-row walk.
                // So is a node carried through WITH (E44): its type id is
                // its identifier's, one of the same stored types.
                if let Some(Bind::Node { tid: None, .. } | Bind::Scalar { .. }) = self.binds.get(v) {
                    let types = self.stored_node_types();
                    if !types.is_empty() {
                        if schema_changed_in_this_transaction(self.gid) {
                            views::mark_uncacheable();
                        }
                        // Written in once (D44), not asked of the catalog per type.
                        let arms = self.labels_of_types(&types.iter().map(|t| t.tid).collect::<Vec<_>>());
                        return Ok(per_type_sql(&tid, &arms, &per_row, true));
                    }
                }
                // A labelled binding is its type or one of its subtypes: the
                // same constants (E44), for any number of them (D44).
                if let Some(&Bind::Node { tid: Some(t), .. }) = self.binds.get(v) {
                    let arms = match self.graph_types_read().filter(|g| g.knows(t)) {
                        Some(g) => Some(g.subtypes(t).into_iter().map(|s| (s, g.labels(s))).collect()),
                        None => self.subtree_labels(t).or_else(|| {
                            let g = self.graph_types().filter(|g| g.knows(t))?;
                            Some(g.subtypes(t).into_iter().map(|s| (s, g.labels(s))).collect())
                        }),
                    };
                    if let Some(arms) = arms {
                        return Ok(per_type_sql(&tid, &arms, &per_row, true));
                    }
                    if let Some(subs) = crate::catalog::labeling::subtype_names(t, 16) {
                        if !subs.is_empty() {
                            let mut known: HashMap<i32, Option<String>> =
                                subs.iter().map(|(s, n)| (*s, Some(n.clone()))).collect();
                            let arms: Vec<String> = subs
                                .iter()
                                .map(|(s, _)| format!("WHEN {s} THEN {}", type_labels_json_in(*s, &mut known)))
                                .collect();
                            return Ok(format!("(CASE {tid} {} ELSE {per_row} END)", arms.join(" ")));
                        }
                    }
                }
                per_row
            }
            "type" => {
                // A relationship value (`type(r[0])` of a variable-length
                // hop's list, D48): the type it carries.
                let Some(Expr::Var(v)) = args.first() else {
                    let j = self.as_json(&args[0])?;
                    return Ok(format!("(CASE WHEN ({j}) ? '_src' THEN ({j}) ->> '_type' END)"));
                };
                let tid = self.type_id_sql(v, "type")?;
                match self.binds.get(v) {
                    // A typed relationship: its type and subtypes' names as
                    // constants, not a catalog lookup per row (E44).
                    Some(Bind::Rel { alias: Some(_), tid: Some(t), .. }) => self.type_name_sql(&tid, *t),
                    // Any other: one of the graph's relationship types, whose
                    // names are constants too (D44). A type id not listed (a
                    // node, an element of another graph) asks the catalog.
                    _ => {
                        let per_row = format!("og_type_name({tid})");
                        let arms: Vec<(i32, serde_json::Value)> = match self.graph_types() {
                            Some(g) => g
                                .rel_types
                                .iter()
                                .map(|t| (*t, serde_json::Value::String(g.names[t].clone())))
                                .collect(),
                            None => crate::catalog::labeling::relationship_type_names(self.gid, PER_TYPE_MAX)
                                .unwrap_or_default()
                                .into_iter()
                                .map(|(t, n)| (t, serde_json::Value::String(n)))
                                .collect(),
                        };
                        per_type_sql(&tid, &arms, &per_row, false)
                    }
                }
            }
            "toupper" | "upper" => format!("upper(({})::text)", a[0]),
            "tolower" | "lower" => format!("lower(({})::text)", a[0]),
            "trim" => format!("btrim(({})::text)", a[0]),
            // Neo4j's left() / right() / ltrim() / rtrim(), and padding (APOC's
            // apoc.text.lpad / rpad, also under their SQL names). PostgreSQL has
            // each under the same name; with constant arguments a foreign source
            // can evaluate them too. `right('00000000' + toString(n.no), 8)` is how
            // a zero-padded code is rebuilt from a number to join on it.
            "left" | "right" | "ltrim" | "rtrim" | "lpad" | "rpad" | "apoc.text.lpad" | "apoc.text.rpad" => {
                let f = lname.rsplit('.').next().unwrap_or(&lname);
                let want = match f {
                    "ltrim" | "rtrim" => 1..=1,
                    "left" | "right" => 2..=2,
                    _ => 2..=3,
                };
                if !want.contains(&args.len()) {
                    return Err(format!("{name}() got {} argument(s) it does not take", args.len()));
                }
                let s = self.text_arg(&args[0])?;
                match f {
                    "ltrim" | "rtrim" => format!("{f}({s})"),
                    "left" | "right" => format!("{f}({s}, ({})::int)", a[1]),
                    _ => {
                        let fill = match args.get(2) {
                            Some(x) => self.text_arg(x)?,
                            None => "' '".into(),
                        };
                        format!("{f}({s}, ({})::int, {fill})", a[1])
                    }
                }
            }
            "substring" => {
                if a.len() == 3 {
                    format!("substring(({})::text from ({})::int + 1 for ({})::int)", a[0], a[1], a[2])
                } else {
                    format!("substring(({})::text from ({})::int + 1)", a[0], a[1])
                }
            }
            "replace" => format!("replace(({})::text, ({})::text, ({})::text)", a[0], a[1], a[2]),
            "split" => format!("to_jsonb(string_to_array(({})::text, ({})::text))", a[0], a[1]),
            // `coalesce(n.maybe_untyped, 0)` is ordinary Cypher, but SQL insists
            // every branch have one type — and an undeclared property reads out
            // as text. Pick the first branch whose type is known and read the
            // untyped ones at that type.
            "coalesce" => {
                // `coalesce(us.tags, [])` mixes a property — which reads out as
                // text — with a jsonb literal, and SQL has no operator for the
                // pair. When any branch is jsonb-valued the answer is jsonb, so
                // every branch is compiled that way; the property gets its `->`
                // reading instead of `->>`.
                // Integers and floats together likewise: as jsonb, each value
                // keeping its kind (D44).
                let whole = Expr::Func { name: name.to_string(), args: args.to_vec(), distinct: false };
                if self.coalesce_json(&whole) {
                    let mut branches = Vec::with_capacity(args.len());
                    for x in args {
                        if !matches!(x, Expr::Prop(..)) && !self.is_jsonb_valued(x) && self.float_typed(x) {
                            let f = self.expr(x, None)?;
                            branches.push(self.float_json(&f));
                            continue;
                        }
                        let sql = self.expr_for_output(x)?;
                        branches.push(if self.is_jsonb_valued(x) || matches!(x, Expr::Prop(..)) {
                            sql
                        } else {
                            // A bare literal reaches SQL with no type, and
                            // `to_jsonb('')` cannot resolve its polymorphic
                            // argument. Naming the type the literal already has
                            // settles it.
                            match self.type_of(x) {
                                Some(t) => format!("to_jsonb(({sql})::{t})"),
                                None => format!("to_jsonb({sql})"),
                            }
                        });
                    }
                    return Ok(format!("coalesce({})", branches.join(", ")));
                }
                let want = args.iter().find_map(|x| self.type_of(x));
                let branches: Vec<String> = match &want {
                    Some(t) => args
                        .iter()
                        .zip(&a)
                        .map(|(x, sql)| {
                            if self.type_of(x).is_none() {
                                format!("({sql})::{t}")
                            } else {
                                sql.clone()
                            }
                        })
                        .collect(),
                    None => a.clone(),
                };
                format!("coalesce({})", branches.join(", "))
            }
            // `range(start, end[, step])`: the list of integers, both ends
            // included.
            "range" => {
                if !(2..=3).contains(&args.len()) {
                    return Err("range(start, end[, step]) takes two or three arguments".into());
                }
                let int = |slf: &mut Self, e: &Expr| -> CResult<String> {
                    Ok(if slf.is_jsonb_valued(e) || matches!(e, Expr::Param(_)) {
                        format!("({})::int8", slf.as_json(e)?)
                    } else {
                        format!("({})::int8", slf.expr(e, Some("int8"))?)
                    })
                };
                let from = int(self, &args[0])?;
                let to = int(self, &args[1])?;
                let step = match args.get(2) {
                    Some(e) => int(self, e)?,
                    None => "1::int8".into(),
                };
                format!(
                    "(SELECT coalesce(jsonb_agg(_r), '[]'::jsonb) FROM generate_series({from}, {to}, {step}) _r)"
                )
            }
            "abs" => format!("abs({})", a[0]),
            "ceil" => format!("ceil(({})::float8)", a[0]),
            "floor" => format!("floor(({})::float8)", a[0]),
            // A float, as Cypher's round is (E45); halves away from zero.
            "round" => format!("(round(({})::numeric))::float8", a[0]),
            // No real root of a negative number: null, as on the write path
            // and as `^` and `/` by zero are (D44; PostgreSQL raised an error).
            "sqrt" => format!("sqrt((CASE WHEN ({0})::float8 >= 0 THEN ({0})::float8 END))", a[0]),
            // -1, 0 or 1, an integer, as in Neo4j (D47: unknown).
            "sign" => format!("sign(({})::float8)::int8", a[0]),
            "rand" => "random()".into(),
            // Neo4j 의 randomUUID(). PostgreSQL 13+ 는 gen_random_uuid() 를
            // 내장으로 제공한다. 없으면 SET 안에서 조용히 null 이 되어
            // "만들었는데 id 가 비어 있는" 노드가 생긴다.
            "randomuuid" => "gen_random_uuid()::text".into(),
            // jsonb 로 실려 온 값에 `::text` 를 씌우면 JSON 표현이 나온다 —
            // 문자열이면 따옴표까지 붙어 `"2026-08-31T…"` 가 된다.
            // 스칼라를 꺼내는 `#>> '{}'` 이어야 Neo4j 와 같은 값이 된다.
            "tostring" if self.is_jsonb_valued(&args[0]) => {
                format!("(({}) #>> '{{}}')", a[0])
            }
            // A float as it prints in a result, with its fraction at every
            // magnitude (D45: `toString(2.0)` was "2", `toString(1.0e17)`
            // "1e+17"; an unwound float was "2.0" and "100000000000000000.0").
            "tostring" if self.float_typed(&args[0]) => self.float_text(&a[0]),
            "tostring" => format!("({})::text", a[0]),
            // Toward zero, as the write path (D45: the float8 cast rounded,
            // 2.7 was 3); past i64 an overflow either way.
            "tointeger" if self.float_typed(&args[0]) => format!("trunc(({})::float8)::int8", a[0]),
            "tointeger" => format!("({})::int8", a[0]),
            // NaN and the infinities have no JSON form: null, as the write
            // path's `toFloat('NaN')` is (D44; it came out as the string "NaN").
            "tofloat" => format!("NULLIF(NULLIF(NULLIF(({})::float8, 'NaN'), 'Infinity'), '-Infinity')", a[0]),
            "timestamp" => "extract(epoch from now())::int8".into(),
            "exists" => format!("({} IS NOT NULL)", a[0]),
            // A node's or relationship's property names, not the identity
            // fields its value carries (D38: `_id` and `_type` were listed).
            "keys" => format!("to_jsonb(ARRAY(SELECT jsonb_object_keys({})))", self.props_of(&args[0], &a[0])?),
            // `properties(n)` is the map a node or relationship already
            // compiles to — the same value `keys()` reads. Neo4j has it and
            // drivers reach for it whenever they want the whole property bag
            // rather than a named one.
            //
            // The bookkeeping keys come off. In Neo4j this returns a *map*, and
            // leaving `_id`/`_type` in would both invent properties the caller
            // never set and make the driver hydrate the result as a node.
            "properties" => self.props_of(&args[0], &a[0])?,
            // ⚠ `element_at` 는 **여기 오지 않는다** — 위쪽 리스트 갈래에서
            // early return 된다(그쪽에 타입 판단이 들어 있다). 상류 9b88b3a 가
            // 여기에 같은 갈래를 더했었는데 닿지 않아 걷어냈다. 한 이름을 두
            // 곳에서 다루면 앞의 것이 이기고, 뒤의 것은 **고친 줄 알고 넘어가게**
            // 만든다(2026-10-29 에 실제로 그랬다).
            "nodes" | "relationships" => match &args[0] {
                // A path variable (D47): its nodes, its relationships.
                Expr::Var(v) => match self.binds.get(v).cloned() {
                    Some(Bind::Path { nodes_expr: Some(n), .. }) if lname == "nodes" => match self.path_value_parts.get(&n).cloned() {
                        Some((parts, missing)) => self.path_node_values(&parts, missing.as_deref()),
                        None => self.path_elements(&n, false),
                    },
                    Some(Bind::Path { hops_expr, nodes_expr: Some(_) }) => self.path_elements(&hops_expr, true),
                    _ => return Err(not_a_path(&lname)),
                },
                _ => return Err(not_a_path(&lname)),
            },
            // spec 004 — vector surface
            "vector.similarity" | "similarity" => {
                format!("(1 - (({})::vector <=> ({})::vector))", a[0], a[1])
            }
            "vector.distance" => format!("(({})::vector <=> ({})::vector)", a[0], a[1]),
            "vector.l2" => format!("(({})::vector <-> ({})::vector)", a[0], a[1]),
            // Neo4j's `genai.vector.encode(resource, provider, configuration)`.
            // Off by default, and the endpoint is configuration rather than an
            // argument — see `compat::genai`.
            "genai.vector.encode" => {
                if a.is_empty() {
                    return Err("genai.vector.encode(resource, provider, configuration) needs \
                                the text to encode"
                        .into());
                }
                let provider = a.get(1).cloned().unwrap_or_else(|| "NULL".into());
                let config = a.get(2).cloned().unwrap_or_else(|| "'{}'".into());
                format!(
                    "og_genai_encode(({})::text, ({provider})::text, ({config})::jsonb)",
                    a[0]
                )
            }
            other => {
                return Err(format!(
                    "unknown function '{other}'. supported: count, sum, avg, min, max, collect, \
                     id, elementId, labels, type, length, size, head, last, range, toUpper, toLower, \
                     trim, ltrim, rtrim, left, right, lpad, rpad, substring, \
                     replace, split, coalesce, abs, ceil, floor, round, sqrt, sign, rand, toString, \
                     toInteger, toFloat, timestamp, date, datetime, localdatetime, duration, \
                     date.truncate, datetime.truncate, exists, keys, vector.similarity, \
                     vector.distance, genai.vector.encode"
                ))
            }
        })
    }
}

/// `nodes(x)` / `relationships(x)` of what is not a path a pattern bound
/// (D48): before, the value itself came back — a path's relationship ids as
/// its "nodes".
fn not_a_path(f: &str) -> String {
    format!(
        "{f}() takes a path variable bound by MATCH p = …, carried through WITH, or unwound from \
         a collect(p) list; a path taken out of a list in any other way is not supported"
    )
}

/// Does this SQL mention the alias as a whole word?
///
/// `n1` must not match inside `n10`, and aliases are always followed by `.` in
/// generated SQL, so the check is anchored on both sides.
fn mentions_alias(sql: &str, alias: &str) -> bool {
    let needle = format!("{alias}.");
    sql.match_indices(&needle).any(|(i, _)| {
        i == 0 || !sql.as_bytes()[i - 1].is_ascii_alphanumeric() && sql.as_bytes()[i - 1] != b'_'
    })
}

/// Aliases referenced as `alias.` in a SQL fragment.
fn alias_refs(sql: &str) -> Vec<String> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    for (i, _) in sql.match_indices('.') {
        if i + 1 >= b.len() || !(b[i + 1].is_ascii_alphabetic() || b[i + 1] == b'_') {
            continue;
        }
        let mut j = i;
        while j > 0 && (b[j - 1].is_ascii_alphanumeric() || b[j - 1] == b'_') {
            j -= 1;
        }
        if j == i {
            continue;
        }
        // Schema-qualified names (`og_data.og_node`) are not aliases.
        if j > 0 && (b[j - 1] == b'.' || b[j - 1] == b'"') {
            continue;
        }
        let name = &sql[j..i];
        if name.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        if !out.iter().any(|x: &String| x == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// Drop a leading `LEFT JOIN` / `CROSS JOIN` / `JOIN` (with `LATERAL`).
fn strip_join_prefix(entry: &str) -> String {
    for p in ["LEFT JOIN LATERAL ", "CROSS JOIN LATERAL ", "JOIN LATERAL ",
              "LEFT JOIN ", "CROSS JOIN ", "JOIN "] {
        if let Some(rest) = entry.strip_prefix(p) {
            return if p.ends_with("LATERAL ") { format!("LATERAL {rest}") } else { rest.to_string() };
        }
    }
    entry.to_string()
}

/// SQL identifier with proper quoting. Cypher names are case-sensitive and may
/// contain anything a backtick allows, so they are always quoted.
/// Did the current transaction (or one of its subtransactions) record a schema
/// change of this graph? Every DDL the engine runs bumps the schema version
/// with a row in `og_catalog.schema_version`; a row this transaction wrote is
/// one a rollback takes back. Only the latest rows can be ours.
pub(crate) fn schema_changed_in_this_transaction(gid: i32) -> bool {
    let xids: Vec<i64> = pgrx::spi::Spi::connect(|client| {
        client
            .select(
                "SELECT xmin::text::int8 FROM og_catalog.schema_version
                  WHERE graph_id = $1 ORDER BY version DESC LIMIT 64",
                None,
                &[gid.into()],
            )
            .map(|rows| rows.filter_map(|r| r.get::<i64>(1).ok().flatten()).collect())
            .unwrap_or_default()
    });
    xids.into_iter().any(|x| unsafe {
        pgrx::pg_sys::TransactionIdIsCurrentTransactionId(pgrx::pg_sys::TransactionId::from_inner(
            x as u32,
        ))
    })
}

/// Stand-in for an unlabelled binding's relation until the statement is
/// assembled (`Compiler::resolve_unlabelled`). A comment, so nothing that
/// inspects FROM entries for alias references mistakes it for one.
fn unlabelled_token(alias: &str) -> String {
    format!("/*og_unlabelled {alias}*/")
}

/// Variables a WHERE pins to explicit ids: `id(v) = e`, `e = id(v)`, the same
/// with `elementId`, and `id(v) IN <list or parameter>`, in any conjunct.
fn id_pinned_vars(e: &Expr) -> Vec<String> {
    fn id_var(e: &Expr) -> Option<&String> {
        match e {
            Expr::Func { name, args, .. }
                if matches!(name.to_ascii_lowercase().as_str(), "id" | "elementid") =>
            {
                match args.as_slice() {
                    [Expr::Var(v)] => Some(v),
                    _ => None,
                }
            }
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut stack = vec![e];
    while let Some(e) = stack.pop() {
        match e {
            Expr::Binary(BinOp::And, a, b) => {
                stack.push(a);
                stack.push(b);
            }
            Expr::Binary(BinOp::Eq, a, b) => {
                out.extend(id_var(a).or(id_var(b)).cloned());
            }
            Expr::Binary(BinOp::In, a, b) if matches!(**b, Expr::List(_) | Expr::Param(_)) => {
                out.extend(id_var(a).cloned());
            }
            _ => {}
        }
    }
    out
}

/// Most types a compiled per-type constant lists (D44): past it, the
/// catalog per row, as before.
const PER_TYPE_MAX: usize = 4096;

/// The most stored types `element_by_id_sql` writes an arm for (D48).
const ELEMENT_ARMS_MAX: usize = 32;

/// `col`, a type id, mapped to a constant per type — a name (`json` false,
/// SQL text) or a JSON value (`json` true, jsonb) — and to `fallback` for any
/// id not listed. Up to 16 types, a CASE on the id (E44); more, an array
/// subscripted by the id (`'[lo:hi]={…}'::text[]` / `jsonb[]`), so a row
/// costs one lookup however many types there are (D44) — the CASE tries its
/// arms in turn, and listing nothing left a catalog query per row
/// (`og_type_name`, `og_supertypes`). An id outside the bounds or in a gap
/// (a type of another graph) is NULL there and takes the fallback.
fn per_type_sql(col: &str, arms: &[(i32, serde_json::Value)], fallback: &str, json: bool) -> String {
    let (Some(lo), Some(hi)) = (arms.iter().map(|a| a.0).min(), arms.iter().map(|a| a.0).max()) else {
        return fallback.to_string();
    };
    let span = (hi as i64 - lo as i64 + 1) as usize;
    if arms.len() <= 16 || span > PER_TYPE_MAX {
        if arms.len() > PER_TYPE_MAX {
            return fallback.to_string();
        }
        let lit = |v: &serde_json::Value| match (json, v) {
            (false, serde_json::Value::String(n)) => sql_str(n),
            _ => format!("{}::jsonb", sql_str(&v.to_string())),
        };
        let whens: Vec<String> = arms.iter().map(|(t, v)| format!("WHEN {t} THEN {}", lit(v))).collect();
        return format!("(CASE {col} {} ELSE {fallback} END)", whens.join(" "));
    }
    // An array literal's element: double-quoted, `\` and `"` escaped.
    let elem = |v: &serde_json::Value| {
        let text = match (json, v) {
            (false, serde_json::Value::String(n)) => n.clone(),
            _ => v.to_string(),
        };
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    };
    let mut list = vec!["NULL".to_string(); span];
    for (t, v) in arms {
        list[(*t - lo) as usize] = elem(v);
    }
    let ty = if json { "jsonb" } else { "text" };
    format!(
        "COALESCE(({}::{ty}[])[{col}], {fallback})",
        sql_str(&format!("[{lo}:{hi}]={{{}}}", list.join(",")))
    )
}

/// The column of `_src` / `_dst` in a relationship view aliased `alias`.
fn rel_end(alias: &str, prop: &str) -> Option<String> {
    match prop {
        "_src" => Some(format!("{alias}.src")),
        "_dst" => Some(format!("{alias}.dst")),
        _ => None,
    }
}

/// `labels(n)` for a node of type `tid`, as the per-row expression computes
/// it — the names of `og_supertypes(tid)`, in that order — with the type
/// names already looked up in `known`.
fn type_labels_json_in(tid: i32, known: &mut HashMap<i32, Option<String>>) -> String {
    format!("{}::jsonb", sql_str(&type_labels_value(tid, known).to_string()))
}

/// [`type_labels_json_in`] as a JSON value.
fn type_labels_value(tid: i32, known: &mut HashMap<i32, Option<String>>) -> serde_json::Value {
    let sups = crate::catalog::labeling::og_supertypes(tid);
    // The names not known yet, in one query rather than one per type.
    let missing: Vec<i32> = sups.iter().copied().filter(|t| !known.contains_key(t)).collect();
    if missing.len() > 1 {
        let found: Vec<(i32, String)> = pgrx::spi::Spi::connect(|client| {
            client
                .select(
                    "SELECT type_id, name FROM og_catalog.type WHERE type_id = ANY($1)",
                    None,
                    &[missing.clone().into()],
                )
                .map(|rows| {
                    rows.filter_map(|r| Some((r.get::<i32>(1).ok()??, r.get::<String>(2).ok()??))).collect()
                })
                .unwrap_or_default()
        });
        for t in &missing {
            known.insert(*t, found.iter().find(|(f, _)| f == t).map(|(_, n)| n.clone()));
        }
    }
    let names: Vec<serde_json::Value> = sups
        .into_iter()
        .map(|t| match known.entry(t).or_insert_with(|| types::try_type_name(t)).clone() {
            Some(n) => serde_json::Value::String(n),
            None => serde_json::Value::Null,
        })
        .collect();
    serde_json::Value::Array(names)
}

/// The stored node types matching `cond` (on `og_catalog.type t`, with `$1`
/// bound to `arg`), each with its graph: what `og_node_json` reads of them —
/// the table, whether it has `__ext`, and the declared properties present in
/// it.
fn query_stored_node_types(cond: &str, arg: i32) -> Vec<(i32, StoredNodeType)> {
    query_stored_types(cond, arg, false)
}

/// [`query_stored_node_types`], with `edges` the relationship types stored in
/// tables here as well — what `og_edge_json` reads of them.
fn query_stored_types(cond: &str, arg: i32, edges: bool) -> Vec<(i32, StoredNodeType)> {
    let edge_tables = if edges { " OR t.storage_table LIKE 'og\\_data.e\\_%'" } else { "" };
    let sql = format!(
        "SELECT t.type_id, t.name, t.storage_table,
                EXISTS (SELECT 1 FROM pg_attribute a
                         WHERE a.attrelid = c.oid AND a.attname = '__ext'
                           AND a.attnum > 0 AND NOT a.attisdropped),
                COALESCE((
                  SELECT jsonb_agg(jsonb_build_array(p.name, p.column_name,
                                     a.atttypid IN ('json'::regtype, 'jsonb'::regtype),
                                     CASE WHEN a.atttypid IN ('int2'::regtype, 'int4'::regtype, 'int8'::regtype) THEN 'i'
                                          WHEN a.atttypid IN ('text'::regtype, 'varchar'::regtype) THEN 's'
                                          WHEN a.atttypid IN ('float4'::regtype, 'float8'::regtype) THEN 'f' END)
                                   ORDER BY p.name)
                    FROM og_catalog.property p
                    JOIN pg_attribute a
                      ON a.attrelid = c.oid AND a.attname = p.column_name
                     AND a.attnum > 0 AND NOT a.attisdropped
                   WHERE p.type_id = t.type_id), '[]'::jsonb),
                t.graph_id,
                t.storage_table LIKE 'og\\_data.e\\_%'
           FROM og_catalog.type t
           JOIN pg_class c ON c.oid = to_regclass(t.storage_table)
          WHERE {cond} AND c.relkind = 'r'
            AND (t.storage_table LIKE 'og\\_data.n\\_%'
                 OR t.storage_table LIKE 'og\\_data.a\\_%'{edge_tables})
          ORDER BY t.type_id"
    );
    pgrx::spi::Spi::connect(|client| {
        client
            .select(&sql, None, &[arg.into()])
            .map(|rows| {
                rows.filter_map(|r| {
                    let listed = r
                        .get::<pgrx::JsonB>(5)
                        .ok()
                        .flatten()
                        .and_then(|j| j.0.as_array().cloned())
                        .unwrap_or_default();
                    let col_kinds = listed
                        .iter()
                        .filter_map(|p| {
                            let k = p.get(3)?.as_str()?.chars().next()?;
                            Some((p.get(1)?.as_str()?.to_string(), k))
                        })
                        .collect();
                    let props = listed
                        .into_iter()
                        .filter_map(|p| {
                            Some((
                                p.get(0)?.as_str()?.to_string(),
                                p.get(1)?.as_str()?.to_string(),
                                p.get(2)?.as_bool()?,
                            ))
                        })
                        .collect();
                    Some((
                        r.get::<i32>(6).ok().flatten()?,
                        StoredNodeType {
                            tid: r.get::<i32>(1).ok().flatten()?,
                            name: r.get::<String>(2).ok().flatten()?,
                            table: r.get::<String>(3).ok().flatten()?,
                            has_ext: r.get::<bool>(4).ok().flatten().unwrap_or(false),
                            props,
                            col_kinds,
                            edge: r.get::<bool>(7).ok().flatten().unwrap_or(false),
                        },
                    ))
                })
                .collect()
            })
            // An empty list would be an empty answer that looks like one.
            .unwrap_or_else(|e| pgrx::error!("could not list the node types of this graph: {e}"))
    })
}

/// The stored node types of the graph type `tid` belongs to, with that
/// graph — see [`query_stored_node_types`].
pub(crate) fn stored_node_types_beside(tid: i32) -> Vec<(i32, StoredNodeType)> {
    query_stored_node_types(
        "t.graph_id = (SELECT graph_id FROM og_catalog.type WHERE type_id = $1)",
        tid,
    )
}

/// [`stored_node_types_beside`] with the graph's stored relationship types
/// as well (D45).
pub(crate) fn stored_types_beside(tid: i32) -> Vec<(i32, StoredNodeType)> {
    query_stored_types(
        "t.graph_id = (SELECT graph_id FROM og_catalog.type WHERE type_id = $1)",
        tid,
        true,
    )
}

impl StoredNodeType {
    pub(crate) fn tid(&self) -> i32 {
        self.tid
    }

    /// Whether it is a relationship type.
    pub(crate) fn is_edge(&self) -> bool {
        self.edge
    }

    /// The table its rows are stored in.
    pub(crate) fn table(&self) -> &str {
        &self.table
    }

    /// Whether column `c` holds floats (E45).
    fn is_float(&self, c: &str) -> bool {
        self.col_kinds.iter().any(|(k, kind)| k == c && *kind == 'f')
    }
}

/// The statement `og__node_json` / `og__node_prop` run for one node of type
/// `t`, `$1` being its id: the whole node as `og_node_json` builds it, or one
/// property of it as `og_node_json(id) -> prop` gives it. The same
/// expressions the unlabelled scan's branches use.
pub(crate) fn stored_node_read_sql(t: &StoredNodeType, prop: Option<&str>) -> String {
    let what = match prop {
        None => stored_node_json(t),
        Some(p) => stored_node_prop(t, p),
    };
    format!("SELECT {what} FROM {} WHERE id = $1{}", t.table, stored_visible(t, "$1"))
}

/// The condition, after a row of `t` is found by `id = <id_expr>`, under
/// which `og_node_json` / `og_edge_json` would show it. A node's row-level
/// security is its table's own, which the statement reads. A relationship's
/// is `og_edge`'s (D20: hidden when either end is), which its table does not
/// have: `og_edge_json` reads `og_edge` first, so must this (D45).
pub(crate) fn stored_visible(t: &StoredNodeType, id_expr: &str) -> String {
    if t.edge {
        format!(" AND EXISTS (SELECT 1 FROM og_data.og_edge e WHERE e.id = {id_expr})")
    } else {
        String::new()
    }
}

/// `jsonb_build_object` takes at most 100 arguments.
const JSON_PAIRS_PER_CALL: usize = 50;

/// The whole node, as `og_node_json` builds it, from one branch's columns:
/// `{_id, _type} || <declared properties that are not null> || <__ext object>`.
pub(crate) fn stored_node_json(t: &StoredNodeType) -> String {
    // A relationship's head carries its ends, as `og_edge_json` writes them.
    let (head, head_pairs) = if t.edge {
        (format!("'_id', id, '_type', {}, '_src', src, '_dst', dst", sql_str(&t.name)), 4)
    } else {
        (format!("'_id', id, '_type', {}", sql_str(&t.name)), 2)
    };
    let mut parts: Vec<String> = Vec::new();
    let plain: Vec<&(String, String, bool)> = t.props.iter().filter(|p| !p.2).collect();
    let json: Vec<&(String, String, bool)> = t.props.iter().filter(|p| p.2).collect();
    // A scalar or array column has no nested object, so stripping nulls is
    // stripping exactly the null properties. `_id` and `_type` go first in the
    // same call — never null, and a property of the same name, later in the
    // list, still wins over them as it does in og_node_json.
    for (i, chunk) in plain.chunks(JSON_PAIRS_PER_CALL - head_pairs).enumerate() {
        let mut pairs: Vec<String> = chunk
            .iter()
            .map(|(n, c, _)| {
                if t.is_float(c) {
                    format!("{}, {}", sql_str(n), float_num(c))
                } else {
                    format!("{}, {c}", sql_str(n))
                }
            })
            .collect();
        if i == 0 {
            pairs.insert(0, head.clone());
        }
        parts.push(format!("jsonb_strip_nulls(jsonb_build_object({}))", pairs.join(", ")));
    }
    if parts.is_empty() {
        parts.push(format!("jsonb_build_object({head})"));
    }
    // A json value can hold nulls of its own, which jsonb_strip_nulls would
    // remove too; take out only the properties that are null as a whole.
    for chunk in json.chunks(JSON_PAIRS_PER_CALL) {
        let pairs: Vec<String> =
            chunk.iter().map(|(n, c, _)| format!("{}, {c}", sql_str(n))).collect();
        let nulls: Vec<String> = chunk
            .iter()
            .map(|(n, c, _)| {
                format!(
                    "CASE WHEN {c} IS NULL OR jsonb_typeof(to_jsonb({c})) = 'null' THEN {} END",
                    sql_str(n)
                )
            })
            .collect();
        parts.push(format!(
            "(jsonb_build_object({}) - array_remove(ARRAY[{}]::text[], NULL))",
            pairs.join(", "),
            nulls.join(", ")
        ));
    }
    if t.has_ext {
        parts.push(
            "(CASE WHEN jsonb_typeof(__ext) = 'object' THEN __ext ELSE '{}'::jsonb END)".into(),
        );
    }
    format!("({})", parts.join(" || "))
}

/// Property `prop` of one branch's node as jsonb, with the precedence
/// `og_node_json` gives it: `__ext` over the declared column over `_type`.
pub(crate) fn stored_node_prop(t: &StoredNodeType, prop: &str) -> String {
    stored_node_prop_as(t, prop, false)
}

/// `stored_node_prop`; with `fj` a float column through og__float_json (D44).
fn stored_node_prop_as(t: &StoredNodeType, prop: &str, fj: bool) -> String {
    let mut alts: Vec<String> = Vec::new();
    if t.has_ext {
        // `->` on a non-object __ext is NULL, as og_node_json ignores one.
        alts.push(format!("(__ext -> {})", sql_str(prop)));
    }
    for (n, c, is_json) in &t.props {
        if n == prop {
            alts.push(if *is_json {
                format!("NULLIF(to_jsonb({c}), 'null'::jsonb)")
            } else if t.is_float(c) && fj {
                format!("og__float_json({c})")
            } else if t.is_float(c) {
                format!("to_jsonb({})", float_num(c))
            } else {
                format!("to_jsonb({c})")
            });
        }
    }
    match prop {
        "_type" => alts.push(format!("to_jsonb({}::text)", sql_str(&t.name))),
        "_id" => alts.push("to_jsonb(id)".into()),
        "_src" | "_dst" if t.edge => alts.push(format!("to_jsonb({})", &prop[1..])),
        _ => {}
    }
    match alts.len() {
        0 => "NULL::jsonb".into(),
        1 => alts.pop().unwrap(),
        _ => format!("COALESCE({})", alts.join(", ")),
    }
}

/// Property `prop` of one branch's node as a number (`num`: numeric) or a
/// string (text), NULL when `stored_node_prop` would give anything else (D41).
/// An integer or text column is read as it is, `__ext` taking precedence as
/// there; any other case goes through that jsonb.
pub(crate) fn stored_node_view(t: &StoredNodeType, prop: &str, num: bool) -> String {
    let (ty, want, kind) = if num { ("numeric", "number", 'i') } else { ("text", "string", 's') };
    let read = |j: &str| {
        if num {
            format!("({j})::numeric")
        } else {
            format!("({j} #>> '{{}}')")
        }
    };
    let cols: Vec<&(String, String, bool)> = t.props.iter().filter(|(n, _, _)| n == prop).collect();
    let col_kind = |c: &str| t.col_kinds.iter().find(|(k, _)| k == c).map(|(_, k)| *k);
    let col = match cols.as_slice() {
        [] if prop != "_type" => format!("NULL::{ty}"),
        [(_, c, false)] if prop != "_type" => match col_kind(c) {
            Some(k) if k == kind => format!("{c}::{ty}"),
            Some('f') => String::new(),
            Some(_) => format!("NULL::{ty}"),
            None => String::new(),
        },
        _ => String::new(),
    };
    if col.is_empty() {
        let j = stored_node_prop(t, prop);
        return format!("(CASE WHEN jsonb_typeof({j}) = '{want}' THEN {} END)", read(&j));
    }
    if !t.has_ext {
        return col;
    }
    let e = format!("(__ext -> {})", sql_str(prop));
    format!("(CASE WHEN {e} IS NULL THEN {col} WHEN jsonb_typeof({e}) = '{want}' THEN {} END)", read(&e))
}

pub fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// SQL string literal with proper escaping.
/// `doc.key` for a jsonb document, read out at the SQL type the context asks
/// for: text by default (`->>`), jsonb as is (`->`), anything else cast from
/// the text.
/// The `ORDER BY` keys of a jsonb value `v` in Cypher's order — maps, lists,
/// strings, booleans, numbers, then null — each type in its own order (D33).
/// The first key decides alone between two numbers (numeric, the order jsonb
/// gives numbers) and puts every other type below them; then the type rank,
/// a text key that decides between two strings (the collation order jsonb
/// gives strings), and the value for the rest (D41). As one rank and one
/// jsonb key, every pair of rows was a jsonb comparison.
fn json_sort_keys(v: &str) -> [String; 4] {
    [
        format!(
            "(CASE jsonb_typeof({v}) WHEN 'number' THEN ({v})::numeric WHEN 'string' THEN '-Infinity' \
             WHEN 'boolean' THEN '-Infinity' WHEN 'array' THEN '-Infinity' WHEN 'object' THEN '-Infinity' END)"
        ),
        format!(
            "(CASE jsonb_typeof({v}) WHEN 'object' THEN 0 WHEN 'array' THEN 1 \
             WHEN 'string' THEN 2 WHEN 'boolean' THEN 3 WHEN 'number' THEN 4 END)"
        ),
        format!("(CASE WHEN jsonb_typeof({v}) = 'string' THEN {v} #>> '{{}}' END)"),
        v.to_string(),
    ]
}

fn json_key(doc: &str, key: &str, hint: Option<&str>) -> String {
    let k = sql_str(key);
    match hint {
        Some("jsonb") => format!("({doc} -> {k})"),
        Some(t) if t != "text" => format!("({doc} ->> {k})::{t}"),
        _ => format!("({doc} ->> {k})"),
    }
}

/// [`json_key`] for the value `v` (jsonb) already read out of its document.
fn json_key_of(v: &str, hint: Option<&str>) -> String {
    match hint {
        Some("jsonb") => v.to_string(),
        Some(t) if t != "text" => format!("({v} #>> '{{}}')::{t}"),
        _ => format!("({v} #>> '{{}}')"),
    }
}

/// PostgreSQL passes a function at most 100 arguments (FUNC_MAX_ARGS), so
/// one `jsonb_build_array` call takes 100 elements and one
/// `jsonb_build_object` 50 pairs. Anything longer is built in pieces joined
/// with `||`: arrays append, and in objects a later key wins, as it does
/// within one call (D28).
const FUNC_MAX_ARGS: usize = 100;

/// `jsonb_build_array(items…)`, in pieces when there are more than 100.
fn json_array_sql(items: &[String]) -> String {
    if items.len() <= FUNC_MAX_ARGS {
        return format!("jsonb_build_array({})", items.join(", "));
    }
    let parts: Vec<String> = items
        .chunks(FUNC_MAX_ARGS)
        .map(|c| format!("jsonb_build_array({})", c.join(", ")))
        .collect();
    format!("({})", parts.join(" || "))
}

/// One jsonb array of `parts` in order: runs of single values (`false`) as
/// `jsonb_build_array`, arrays (`true`) spliced in with `||` (D47).
fn jsonb_concat_sql(parts: &[(String, bool)]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut run: Vec<String> = Vec::new();
    for (sql, is_array) in parts {
        if *is_array {
            if !run.is_empty() {
                out.push(json_array_sql(&std::mem::take(&mut run)));
            }
            out.push(sql.clone());
        } else {
            run.push(sql.clone());
        }
    }
    if !run.is_empty() {
        out.push(json_array_sql(&run));
    }
    match out.len() {
        0 => "'[]'::jsonb".into(),
        1 => out.pop().unwrap_or_default(),
        _ => format!("({})", out.join(" || ")),
    }
}

/// The nodes a variable-length hop from `start` (an int8) walked through,
/// in order, ending at its end node, as a jsonb array of ids; `[]` for a
/// zero-length walk. `hops` is the jsonb array of the relationships it
/// walked. Each relationship's far end is the one it was not entered from:
/// node k = src_k + dst_k − node (k−1), whatever the direction, which
/// unrolls to the alternating sum below — one window over the relationships,
/// no recursion (D47). The ids are made an int8 array first: under
/// row-level security a join on `(jsonb)::int8` — a function that is not
/// leakproof — cannot probe og_edge's index below its read policy, and each
/// path scanned the whole table (13 s for 38 paths of the standard graph).
fn trail_nodes_sql(start: &str, hops: &str, edges: &str) -> String {
    format!(
        "(SELECT coalesce(jsonb_agg(_pt.n ORDER BY _pt.k), '[]'::jsonb) FROM (\
           SELECT _pk.k, (1 - 2 * (_pk.k % 2)) * ({start} + sum((1 - 2 * (_pk.k % 2)) * (_pe.src::numeric + _pe.dst)) \
                  OVER (ORDER BY _pk.k)) AS n \
             FROM unnest(ARRAY(SELECT jsonb_array_elements_text({hops})::int8)) WITH ORDINALITY _pk(eid, k) \
             JOIN {edges} _pe ON _pe.id = _pk.eid) _pt)"
    )
}

/// `jsonb_build_object(pairs…)` — each item is `key, value` — in pieces
/// when there are more than 50.
fn json_object_sql(pairs: &[String]) -> String {
    if pairs.len() <= FUNC_MAX_ARGS / 2 {
        return format!("jsonb_build_object({})", pairs.join(", "));
    }
    let parts: Vec<String> = pairs
        .chunks(FUNC_MAX_ARGS / 2)
        .map(|c| format!("jsonb_build_object({})", c.join(", ")))
        .collect();
    format!("({})", parts.join(" || "))
}

/// The JSON text of a list or map literal built only of constants (nested
/// ones included), as `jsonb_build_array`/`jsonb_build_object` would have
/// built it; `None` when any element needs evaluating.
///
/// A float literal compiles to `{f}::float8` and `to_jsonb` renders that
/// through float8out, the shortest text that reads back as the same double —
/// which is what Rust's `{f}` prints too (without an exponent, but jsonb
/// stores a numeric, so `1e+20` and `100000000000000000000` are the same
/// value); `1.0` is `1` either way.
fn const_json(e: &Expr) -> Option<String> {
    fn float(f: f64) -> Option<String> {
        // With a fraction: 2.0, not 2 (D38), and 1e17 as
        // 100000000000000000.0, which jsonb keeps as a float — `1e17` is
        // a numeric of scale 0 there, an integer (D45).
        f.is_finite().then(|| super::value_fn::float_json_text(f))
    }
    Some(match e {
        Expr::Lit(Lit::Int(i)) => i.to_string(),
        Expr::Lit(Lit::Float(f)) => float(*f)?,
        Expr::Lit(Lit::Bool(b)) => b.to_string(),
        Expr::Lit(Lit::Null) => "null".into(),
        Expr::Lit(Lit::Str(s)) => serde_json::Value::String(s.clone()).to_string(),
        Expr::Neg(a) => match &**a {
            Expr::Lit(Lit::Int(i)) => (-(*i as i128)).to_string(),
            Expr::Lit(Lit::Float(f)) => float(-*f)?,
            _ => return None,
        },
        Expr::List(xs) => {
            let items: Vec<String> = xs.iter().map(const_json).collect::<Option<_>>()?;
            format!("[{}]", items.join(","))
        }
        Expr::Map(kv) => {
            let mut pairs = Vec::with_capacity(kv.len());
            for (k, v) in kv {
                pairs.push(format!("{}:{}", serde_json::Value::String(k.clone()), const_json(v)?));
            }
            format!("{{{}}}", pairs.join(","))
        }
        _ => return None,
    })
}

/// The Cypher kind of the values a declared column holds, for the column
/// types that hold exactly one kind and nothing that is written as another
/// (a date is written as a string, so it has none here).
fn sql_kind(t: &str) -> Option<&'static str> {
    match t {
        "int8" | "int4" | "int2" | "float8" | "float4" | "numeric" => Some("number"),
        "text" => Some("string"),
        "bool" => Some("boolean"),
        _ => None,
    }
}

/// The elements of list parameter `p` that can equal a value of a column of
/// SQL type `t`, as a sub-select of `t` values (D35): numbers for a number
/// column (whole ones within bigint's range for an integer column), strings
/// for text, booleans for bool, any non-null element for a jsonb value —
/// exactly the elements the jsonb containment this replaces could match, so
/// the answer is the same. The parameter is read
/// as `x IN $p` read it before: a string holding JSON is parsed, a scalar is a
/// list of one, null or missing is no elements. Uncorrelated and in FROM, so
/// it is read once per execution whether the plan is custom or generic. None
/// for other column types (dates are compared as before).
fn param_elems(p: &str, t: &str) -> Option<String> {
    let (filter, elem) = match t {
        // A CASE, not AND: the cast must not run on an element that is not a
        // number, and AND does not promise an order.
        "int8" | "int4" | "int2" => (
            "CASE WHEN jsonb_typeof(e) = 'number' THEN (e)::numeric = trunc((e)::numeric) \
             AND (e)::numeric BETWEEN -9223372036854775808 AND 9223372036854775807 END",
            "(e)::numeric::int8",
        ),
        "float8" | "float4" => ("jsonb_typeof(e) = 'number'", "(e)::float8"),
        "numeric" => ("jsonb_typeof(e) = 'number'", "(e)::numeric"),
        "text" => ("jsonb_typeof(e) = 'string'", "(e #>> '{}')"),
        "bool" => ("jsonb_typeof(e) = 'boolean'", "(e)::bool"),
        // A value typed only at run time (an unlabelled node's property):
        // compared as jsonb, so every element but null can match.
        "jsonb" => ("jsonb_typeof(e) <> 'null'", "e"),
        _ => return None,
    };
    let k = sql_str(p);
    let src = format!(
        "(CASE jsonb_typeof({PARAM} -> {k}) WHEN 'string' THEN ({PARAM} ->> {k})::jsonb ELSE {PARAM} -> {k} END)"
    );
    Some(format!(
        "SELECT {elem} FROM jsonb_array_elements(CASE jsonb_typeof({src}) WHEN 'array' THEN {src} \
         ELSE jsonb_build_array({src}) END) AS _in(e) WHERE {filter}"
    ))
}

/// The kind of JSON value a column of SQL type `t` compares with, and the
/// SQL type such a value is read at (empty for an integer column, see
/// `column_vs_json`; `text` for the strings, read with `#>>`); None for a
/// type not listed (jsonb, arrays, vectors: compared as before).
fn json_at_column(t: &str) -> Option<(&'static str, &'static str)> {
    Some(match t {
        "int8" | "int4" | "int2" => ("number", ""),
        "float8" | "float4" => ("number", "float8"),
        "numeric" => ("number", "numeric"),
        "text" | "varchar" => ("string", "text"),
        "bool" => ("boolean", "bool"),
        "date" => ("string", "date"),
        "timestamptz" => ("string", "timestamptz"),
        "timestamp" => ("string", "timestamp"),
        "time" => ("string", "time"),
        "timetz" => ("string", "timetz"),
        _ => return None,
    })
}

/// `col op j` (a comparison) for a column of SQL type `t` and a value `j`
/// (jsonb) typed only at run time (D48), as Cypher answers it: a value of
/// another kind is not equal (`=` false, `<>` true) and not ordered (null),
/// as a literal of another kind already was (`n.k = 'x'`).
///
/// The value is read at the column's type, or NULL when it is of another
/// kind, so the column is compared with a value of its own type and its
/// index serves the comparison. An integer column is compared with integers
/// only: `= 2.5` reads as NULL (no integer equals it); `< 2.5` as `<= 2`,
/// `> 2.5` as `>= 3`; past the int8 range the bound is the range's end where
/// every value lies on the asked side and NULL where none does. The value
/// is tested and read by one SQL/JSON path query, so `j` — which can be a
/// map built per row, when a WITH is flattened into its reader — is
/// evaluated once (six times as a CASE: 3.8 → 11 ms for 1,000 rows).
///
/// Where that NULL would be read as a value — `filter` false: the result is
/// returned or negated, not only filtered on — it is made the answer Cypher
/// gives (false, or true for `<>`) when the column has a value and `j` is
/// one of some kind; in a filter NULL and false drop the row alike and the
/// plain comparison keeps its index. `<>` is never an index condition, so it
/// always has its exact form.
fn column_vs_json(col: &str, t: &str, j: &str, op: BinOp, filter: bool) -> Option<String> {
    let (kind, at) = json_at_column(t)?;
    const MIN: &str = "-9223372036854775808";
    const MAX: &str = "9223372036854775807";
    let first = |path: String| format!("jsonb_path_query_first({j}, {})", sql_str(&format!("strict $ ? (@.type() == \"{kind}\"{path}")));
    // Past the int8 range on the side where every integer lies: the range's end.
    let clamp = |cond: &str, end: &str| {
        format!(
            "CASE WHEN jsonb_path_exists({j}, {}) THEN '{end}'::int8 END",
            sql_str(&format!("strict $ ? (@.type() == \"number\" && @ {cond})"))
        )
    };
    let (sym, b) = match (at, op) {
        ("", BinOp::Eq | BinOp::Ne) => (
            if op == BinOp::Eq { "=" } else { "<>" },
            format!("({})::int8", first(format!(" && @ == @.floor() && @ >= {MIN} && @ <= {MAX})"))),
        ),
        // `< x` is `<= ceil(x) - 1`, `<= x` is `<= floor(x)`.
        ("", BinOp::Lt) => (
            "<=",
            format!(
                "coalesce(({})::int8 - 1, {})",
                first(format!(").ceiling() ? (@ > {MIN} && @ <= {MAX})")),
                clamp(&format!("> {MAX}"), MAX)
            ),
        ),
        ("", BinOp::Le) => (
            "<=",
            format!(
                "coalesce(({})::int8, {})",
                first(format!(").floor() ? (@ >= {MIN} && @ <= {MAX})")),
                clamp(&format!("> {MAX}"), MAX)
            ),
        ),
        // `> x` is `>= floor(x) + 1`, `>= x` is `>= ceil(x)`.
        ("", BinOp::Gt) => (
            ">=",
            format!(
                "coalesce(({})::int8 + 1, {})",
                first(format!(").floor() ? (@ >= {MIN} && @ < {MAX})")),
                clamp(&format!("< {MIN}"), MIN)
            ),
        ),
        ("", _) => (
            ">=",
            format!(
                "coalesce(({})::int8, {})",
                first(format!(").ceiling() ? (@ >= {MIN} && @ <= {MAX})")),
                clamp(&format!("< {MIN}"), MIN)
            ),
        ),
        (at, _) => (
            match op {
                BinOp::Eq => "=",
                BinOp::Ne => "<>",
                BinOp::Lt => "<",
                BinOp::Le => "<=",
                BinOp::Gt => ">",
                _ => ">=",
            },
            match at {
                "text" => format!("({} #>> '{{}}')", first(")".into())),
                "date" | "timestamptz" | "timestamp" | "time" | "timetz" => {
                    format!("({} #>> '{{}}')::{at}", first(")".into()))
                }
                _ => format!("({})::{at}", first(")".into())),
            },
        ),
    };
    let plain = format!("({col} {sym} {b})");
    Some(match op {
        BinOp::Eq if filter => plain,
        BinOp::Eq | BinOp::Ne => format!(
            "coalesce({plain}, CASE WHEN {col} IS NOT NULL AND jsonb_typeof({j}) <> 'null' THEN {} END)",
            op == BinOp::Ne
        ),
        _ if filter => plain,
        _ => format!("coalesce({plain}, CASE WHEN {col} IS NOT NULL AND jsonb_typeof({j}) = '{kind}' THEN false END)"),
    })
}

/// The comparison `r op l` means what `l op r` does.
fn flip_cmp(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Le => BinOp::Ge,
        BinOp::Gt => BinOp::Lt,
        BinOp::Ge => BinOp::Le,
        o => o,
    }
}

/// `sql_kind`, plus `temporal` for the date and time columns.
fn col_kind(t: &str) -> Option<&'static str> {
    sql_kind(t).or_else(|| {
        matches!(t, "date" | "timestamptz" | "timestamp" | "time" | "timetz").then_some("temporal")
    })
}

/// Whether values of these two kinds can never compare: a temporal value is
/// written as a string, so those two may.
fn kinds_clash(a: &str, b: &str) -> bool {
    a != b && !matches!((a, b), ("temporal", "string") | ("string", "temporal"))
}

/// The kind of a literal (`-1` included), named as `jsonb_typeof` names it.
fn lit_kind(e: &Expr) -> Option<&'static str> {
    match e {
        Expr::Lit(Lit::Int(_) | Lit::Float(_)) => Some("number"),
        Expr::Lit(Lit::Str(_)) => Some("string"),
        Expr::Lit(Lit::Bool(_)) => Some("boolean"),
        Expr::Neg(a) if matches!(&**a, Expr::Lit(Lit::Int(_) | Lit::Float(_))) => Some("number"),
        Expr::List(_) => Some("array"),
        Expr::Map(_) => Some("object"),
        _ => None,
    }
}

/// `l ^ r` of two float8s. What has no real value — 0 to a negative power,
/// a negative number to a fraction — is null, as the write path's is
/// (PostgreSQL raised an error).
fn pow_sql(l: &str, r: &str) -> String {
    // A whole exponent of 0 or more, written in the query (`x ^ 2`): neither
    // case can arise, and the CASE read `l` three more times per row (D44).
    let lit = r.strip_prefix('(').and_then(|x| x.strip_suffix(")::float8")).unwrap_or("");
    if !lit.is_empty() && lit.bytes().all(|b| b.is_ascii_digit()) {
        return format!("({l} ^ {r})");
    }
    format!("(CASE WHEN ({l} = 0 AND {r} < 0) OR ({l} < 0 AND {r} <> trunc({r})) THEN NULL ELSE {l} ^ {r} END)")
}

/// A float8 expression as a numeric that keeps a fraction: `8` comes out
/// as 8.0, as a Cypher float does (D38). Through the float's text, which is
/// its shortest exact form; `+ 0.0` gives an integral value its one decimal
/// (a numeric sum has the larger scale of the two).
fn float_out(f: &str) -> String {
    format!("((({f}))::text::numeric + 0.0)")
}

/// `float_out` for a float8 `f` that is cheap to read more than once (a
/// column of the select below, a table column, a literal), without the
/// text round trip where it is not needed (E45): a fractional value is its
/// shortest text, a whole one below 1e15 its int8 with one decimal, the
/// rest (larger, NaN, ±Infinity) `float_out`. About half the cost of
/// `float_out` per value; anything else goes through `float_out`, which
/// evaluates `f` once.
fn float_num(f: &str) -> String {
    let plain = !f.is_empty()
        && f.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '"' | ':'))
        && !f.starts_with(|c: char| c.is_ascii_digit() || c == '.');
    if !plain {
        return float_out(f);
    }
    format!(
        "(CASE WHEN {f} <> trunc({f}) THEN ({f})::text::numeric \
         WHEN abs({f}) < 1e15 THEN ({f})::int8::numeric + 0.0 \
         ELSE ({f})::text::numeric + 0.0 END)"
    )
}

/// A sum of values typed at run time from its two parts (E45): `i`, the
/// exact numeric sum of the integers, and `f`, the float8 sum of the floats
/// — doubles added as the write path adds f64s. Only integers: their sum, an
/// integer (0 for none). Any float: a float, the floats' sum plus the
/// integers' (for a mix that is the doubles' sum up to rounding order). The
/// split costs an integer test per value where summing every value twice,
/// as numeric and as float8, made `sum(v + 1)` 50% slower.
fn dyn_sum(i: &str, f: &str) -> String {
    format!(
        "(CASE WHEN {f} IS NULL THEN COALESCE({i}, 0) ELSE {} END)",
        float_out(&format!("{f} + COALESCE({i}, 0)::float8"))
    )
}

/// A declared column's value as a `jsonb_build_object` argument: as it is,
/// a float with its fraction (E45).
fn col_json(c: &str, dt: &str) -> String {
    if matches!(dt, "float8" | "float4") {
        float_num(c)
    } else {
        format!("to_jsonb({c})")
    }
}

/// Cypher's `%` of two float8s, exactly the write path's f64 `%` (fmod); by
/// zero is null. The numeric `%` it replaces worked on the float's 15-digit
/// decimal (5.1 % 2 was 1.1, not 1.0999999999999996), and `x - y *
/// trunc(x / y)` rounds the product (1 % 0.1 was 0.0). fmod's result is a
/// double, `x - n*y` for n the truncated quotient; with the product split
/// into the double `p` and its exact error `e` (Dekker's product, there is
/// no fma in SQL), `(x - p) - e` is that double: `x - p` is exact (p lies
/// within a factor of two of x). The quotient can round to the next
/// integer, so n moves by one when the remainder comes out with the wrong
/// sign or too big. Outside the range where the split cannot overflow,
/// numeric `%` (E45).
fn float_mod(l: &str, r: &str) -> String {
    let rem = |n: &str| {
        let s = |v: &str| format!("((134217729 * {v}) - ((134217729 * {v}) - {v}))");
        let (nh, yh) = (s(n), s("m.y"));
        let (nl, yl) = (format!("({n} - {nh})"), format!("(m.y - {yh})"));
        let p = format!("({n} * m.y)");
        format!("((m.x - {p}) - ((({nh} * {yh} - {p}) + {nh} * {yl} + {nl} * {yh}) + {nl} * {yl}))")
    };
    let guard = "abs(m.x) < 1e290 AND abs(m.y) < 1e290 AND abs(m.y) > 1e-290 AND abs(m.x) < 4e15 * abs(m.y)";
    format!(
        "(SELECT CASE WHEN m.y = 0 THEN NULL \
           WHEN NOT ({guard}) THEN ((m.x)::numeric % (m.y)::numeric)::float8 \
           WHEN sign(r0.r) * sign(m.x) < 0 THEN {} \
           WHEN abs(r0.r) >= abs(m.y) THEN {} \
           ELSE r0.r END \
         FROM (SELECT ({l})::float8 AS x, ({r})::float8 AS y) m, \
         LATERAL (SELECT CASE WHEN m.y <> 0 AND {guard} THEN trunc(m.x / m.y) END AS n) q, \
         LATERAL (SELECT {} AS r) r0)",
        rem("(q.n - sign(m.x) * sign(m.y))"),
        rem("(q.n + sign(m.x) * sign(m.y))"),
        rem("q.n"),
    )
}

/// How run-time typed arithmetic hands back its value: jsonb, a numeric
/// (an integer, or a float with its fraction), or a float8 when the result
/// is always a float.
/// `IntPart` and `FloatPart` split a sum (see `dyn_sum`): the value when it
/// is an integer (numeric) / a float (float8), else null; only `IntPart`
/// raises the type errors.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Out {
    Json,
    Numeric,
    Float,
    IntPart,
    FloatPart,
}

pub fn sql_str(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}


#[cfg(test)]
mod long_literal_tests {
    use super::*;

    #[test]
    fn per_type_constants() {
        let s = |x: &str| serde_json::Value::String(x.into());
        // Up to 16 types: the CASE of E44, unchanged.
        let few: Vec<(i32, serde_json::Value)> = vec![(3, s("A")), (5, s("B"))];
        assert_eq!(
            per_type_sql("n.type_id", &few, "og_type_name(n.type_id)", false),
            "(CASE n.type_id WHEN 3 THEN 'A' WHEN 5 THEN 'B' ELSE og_type_name(n.type_id) END)"
        );
        // More: an array with the ids as its bounds, NULL in the gaps, the
        // elements quoted for an array literal and the whole for SQL (D44).
        let mut many: Vec<(i32, serde_json::Value)> = (10..28).map(|t| (t, s(&format!("T{t}")))).collect();
        many[1] = (11, s("q\"x\\y,{}'"));
        many.remove(2);
        let sql = per_type_sql("n.type_id", &many, "f", false);
        assert!(sql.starts_with(r#"COALESCE(('[10:27]={"T10","q\"x\\y,{}''",NULL,"T13","#), "{sql}");
        assert!(sql.ends_with(r#""T27"}'::text[])[n.type_id], f)"#), "{sql}");
        let labels: Vec<(i32, serde_json::Value)> =
            (1..=17).map(|t| (t, serde_json::json!(["A", format!("T{t}")]))).collect();
        let sql = per_type_sql("x", &labels, "f", true);
        assert!(sql.starts_with(r#"COALESCE(('[1:17]={"[\"A\",\"T1\"]","#), "{sql}");
        assert!(sql.ends_with("}'::jsonb[])[x], f)"), "{sql}");
        assert_eq!(per_type_sql("x", &[], "f", true), "f");
    }

    #[test]
    fn pieces_of_at_most_100_arguments() {
        let items: Vec<String> = (0..250).map(|i| i.to_string()).collect();
        let sql = json_array_sql(&items);
        assert_eq!(sql.matches("jsonb_build_array(").count(), 3);
        assert!(sql.starts_with("(jsonb_build_array(0, ") && sql.ends_with(", 249))"));
        assert_eq!(json_array_sql(&items[..100]), format!("jsonb_build_array({})", items[..100].join(", ")));
        let pairs: Vec<String> = (0..120).map(|i| format!("'k{i}', {i}")).collect();
        assert_eq!(json_object_sql(&pairs).matches("jsonb_build_object(").count(), 3);
        assert_eq!(json_object_sql(&pairs[..50]).matches("jsonb_build_object(").count(), 1);
    }

    #[test]
    fn constant_literals() {
        let q = super::super::parser::parse(
            "RETURN [1, -2, 1.0, 0.1, 1e20, 'it\\'s', \"q\\\"\", true, null, [1], {a: {b: []}}] AS x",
        )
        .unwrap();
        let Some(Clause::Return(p)) = q.clauses.last() else { panic!() };
        assert_eq!(
            const_json(&p.items[0].expr).as_deref(),
            // 1e20 written out with a fraction, a float in jsonb (D45)
            Some(r#"[1,-2,1.0,0.1,100000000000000000000.0,"it's","q\"",true,null,[1],{"a":{"b":[]}}]"#)
        );
        let q = super::super::parser::parse("WITH 1 AS z RETURN [1, z] AS x").unwrap();
        let Some(Clause::Return(p)) = q.clauses.last() else { panic!() };
        assert_eq!(const_json(&p.items[0].expr), None);
    }
}
