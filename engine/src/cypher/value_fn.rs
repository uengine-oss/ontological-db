//! Values typed only at run time, in C-callable helpers the compiled SQL can
//! use instead of a CASE over `jsonb_typeof` (D44): `og__arith`, the `og__sum`
//! aggregates, `og__float_json` and `og__type_error`.
//!
//! The SQL these replace (`Compiler::dyn_arith_as`, `dyn_sum`, `float_out`)
//! read each operand several times per row — its JSON type, whether its
//! number has a fraction, the number as numeric, again as float8 — and a sum
//! ran two aggregates, one for the integers and one for the floats. Here an
//! operand's jsonb is read once: its type from the container header, its
//! number straight from the numeric's digits. The answers are the SQL's:
//!
//! * a JSON number without a fraction (numeric scale 0) is an integer, any
//!   other a float; integers compute exactly (in i64, past that in numeric),
//!   anything with a float in f64 — with PostgreSQL's float8 overflow and
//!   underflow errors;
//! * `/` of two integers truncates, `/` and `%` by zero are null, `^` is a
//!   float and null where it has no real value;
//! * `+` also concatenates lists (`jsonb_concat`, the SQL `||`) and strings
//!   (with a string, a number or a boolean); a JSON or SQL null gives null;
//!   anything else is a Cypher type error;
//! * a float comes out as a numeric with a fraction: the double's shortest
//!   digits, `.0` for a whole one (what `x::text::numeric + 0.0` gave).
//!
//! Type errors are raised as SQLSTATE 22000 with the evaluator's text and
//! without the statement as context: the compiled SQL is not the user's
//! query (the failing cast these replace printed all of it).
//!
//! The compiled SQL uses these only when the database has them
//! (`Compiler::value_fns`); a database whose SQL predates them gets the SQL
//! forms, which give the same answers.

use pgrx::pg_sys;
use pgrx::pg_sys::{Datum, FunctionCallInfo};
use pgrx::prelude::*;
use std::ffi::CString;

extern "C" {
    /// src/common/d2s.c, in the server: float8out's digits, no allocation.
    fn double_to_shortest_decimal_bufn(f: f64, result: *mut std::ffi::c_char) -> std::ffi::c_int;
}

const JB_FSCALAR: u32 = 0x1000_0000;
const JB_FOBJECT: u32 = 0x2000_0000;
const JENTRY_OFFLENMASK: u32 = 0x0FFF_FFFF;
const JENTRY_TYPEMASK: u32 = 0x7000_0000;
const JENTRY_ISSTRING: u32 = 0x0000_0000;
const JENTRY_ISNUMERIC: u32 = 0x1000_0000;
const JENTRY_ISBOOL_FALSE: u32 = 0x2000_0000;
const JENTRY_ISBOOL_TRUE: u32 = 0x3000_0000;
const JENTRY_ISNULL: u32 = 0x4000_0000;

/// Operator codes of `og__arith` / `og__sum(l, r, op)`; `FLOAT` added makes
/// the result a float whatever the operands are (`^`, or an operand the
/// compiler knows is a float — `Compiler::dyn_float`).
pub const OP_ADD: i32 = 1;
pub const OP_SUB: i32 = 2;
pub const OP_MUL: i32 = 3;
pub const OP_DIV: i32 = 4;
pub const OP_MOD: i32 = 5;
pub const OP_POW: i32 = 6;
pub const OP_FLOAT: i32 = 8;
/// Unary codes of `og__arith(x, '0', op)`, the right operand unused (D45):
/// `-x` and `abs(x)` of a value typed at run time.
pub const OP_NEG: i32 = 16;
pub const OP_ABS: i32 = 32;
/// `toInteger(x)` of a value typed at run time (D45), as `eval::to_integer`.
pub const OP_TOINT: i32 = 64;
/// `toFloat(x)` of a string the compiler cannot parse itself (D47), as the
/// write path's `eval::to_float`.
pub const OP_TOFLOAT: i32 = 128;
/// Every unary code: the right operand is unused.
const OP_UNARY: i32 = OP_NEG | OP_ABS | OP_TOINT | OP_TOFLOAT;

fn sym(op: i32) -> &'static str {
    match op & 7 {
        OP_ADD => "+",
        OP_SUB => "-",
        OP_MUL => "*",
        OP_DIV => "/",
        OP_MOD => "%",
        _ => "^",
    }
}

/// A number read out of jsonb.
#[derive(Clone, Copy)]
enum Num {
    Int(i64),
    Float(f64),
    /// An integer outside i64: the numeric itself.
    Big(Datum),
}

/// A jsonb value, read as far as arithmetic needs.
#[derive(Clone, Copy)]
enum J {
    Null,
    Bool(bool),
    Num(Num, *const u8),
    Str(*const u8, usize),
    Array,
    Object,
}

impl J {
    fn kind(&self) -> &'static str {
        match self {
            J::Null => "null",
            J::Bool(_) => "boolean",
            J::Num(..) => "number",
            J::Str(..) => "string",
            J::Array => "array",
            J::Object => "object",
        }
    }
}

/// A Cypher type error: SQLSTATE 22000, the evaluator's words, and no
/// context lines — the statement it would name is the compiled SQL.
pub fn type_error(msg: &str) -> ! {
    unsafe {
        pg_sys::error_context_stack = std::ptr::null_mut();
    }
    pgrx::ereport!(ERROR, PgSqlErrorCode::ERRCODE_DATA_EXCEPTION, msg.to_string());
}

/// An integer overflow (D45): SQLSTATE 22003, the evaluator's words
/// (`eval::int_overflow`), no context lines.
pub fn overflow_error(what: &str) -> ! {
    unsafe {
        pg_sys::error_context_stack = std::ptr::null_mut();
    }
    pgrx::ereport!(ERROR, PgSqlErrorCode::ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, super::eval::int_overflow(what));
}

/// An error of the write path's evaluator: a Cypher type error as SQLSTATE
/// 22000, as the read path raises it (D44), an integer overflow as 22003
/// (D45); anything else as before.
pub fn raise(msg: &str) -> ! {
    if msg.starts_with(super::eval::TYPE_ERROR) {
        pgrx::ereport!(ERROR, PgSqlErrorCode::ERRCODE_DATA_EXCEPTION, msg.to_string());
    }
    if msg.starts_with(super::eval::INT_OVERFLOW) {
        pgrx::ereport!(ERROR, PgSqlErrorCode::ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, msg.to_string());
    }
    pgrx::error!("{msg}")
}

/// The operation an int2/int4/int8 function of PostgreSQL that failed with
/// "… out of range" computed, by its C name (`int8pl`, `int84mul`, `int8um`,
/// `dtoi8`, …), as `eval::int_overflow` names it; None when it is not one
/// of those (then the message is the bare `INT_OVERFLOW`).
fn int_function_op(f: &str) -> Option<&'static str> {
    let ints = f.starts_with("int2") || f.starts_with("int4") || f.starts_with("int8");
    if ints {
        for (suffix, op) in [("pl", "+"), ("mi", "-"), ("mul", "*"), ("div", "/"), ("um", "unary -"), ("abs", "abs()")] {
            if f.ends_with(suffix) {
                return Some(op);
            }
        }
        return None;
    }
    matches!(f, "dtoi8" | "ftoi8" | "dtoi4" | "ftoi4").then_some("toInteger()")
}

/// The message of a float8 overflow left to PostgreSQL's operators (D45).
pub const FLOAT_OVERFLOW: &str = "Cypher float overflow: the result is outside the float range";

/// Run a Cypher statement, turning PostgreSQL's integer overflow errors into
/// Cypher's (D45). The read path computes declared integers with
/// PostgreSQL's own operators — what a foreign source receives and an index
/// or the planner understands, so they stay — and those fail with
/// `bigint out of range` and the whole compiled SQL as context. Caught here,
/// that is SQLSTATE 22003 `Cypher integer overflow in +`, as the write path
/// says it, without the compiled SQL. Any other error passes unchanged.
pub fn overflow_net<T>(f: impl FnOnce() -> T) -> T {
    pgrx::PgTryBuilder::new(std::panic::AssertUnwindSafe(f))
        .catch_when(PgSqlErrorCode::ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, |e| {
            let op = match &e {
                pgrx::pg_sys::panic::CaughtError::PostgresError(r)
                    if matches!(r.message(), "bigint out of range" | "integer out of range" | "smallint out of range") =>
                {
                    int_function_op(r.function_name().unwrap_or(""))
                }
                // A text read as an integer (`toInteger(n.code)`, a string
                // parameter against an integer column): the operation is not
                // known, the overflow is.
                pgrx::pg_sys::panic::CaughtError::PostgresError(r)
                    if r.message().ends_with("is out of range for type bigint") =>
                {
                    None
                }
                // What float8's operators still raise where og__float_op is
                // not used — an aggregate over a declared float, a graph with
                // mapped types: the same error, without the compiled SQL.
                pgrx::pg_sys::panic::CaughtError::PostgresError(r)
                    if matches!(r.message(), "value out of range: overflow" | "value out of range: underflow")
                        || r.message().ends_with("is out of range for type double precision") =>
                {
                    Some("float")
                }
                _ => e.rethrow(),
            };
            unsafe {
                // The original error is still on PostgreSQL's error stack.
                pg_sys::FlushErrorState();
            }
            let msg = match op {
                Some("float") => FLOAT_OVERFLOW.to_string(),
                Some(op) => super::eval::int_overflow(op),
                None => super::eval::INT_OVERFLOW.to_string(),
            };
            pgrx::ereport!(ERROR, PgSqlErrorCode::ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE, msg);
        })
        .execute()
}

/// A row's JSON text as `og_cypher` hands it to jsonb: serde_json's, except
/// that a float of 1e16 or more keeps a fraction (D45). serde writes those
/// in exponent form (`1e17`, `1.2345678901234568e16`), which jsonb stores
/// as a numeric of scale 0 — an integer, printed `100000000000000000`; with
/// the digits written out and `.0` it is a numeric of scale 1, a float,
/// printed `100000000000000000.0` on both paths. Below 1e16 serde writes a
/// fraction or a negative exponent already.
pub fn json_text(v: &serde_json::Value) -> String {
    struct Cypher;
    impl serde_json::ser::Formatter for Cypher {
        fn write_f64<W: ?Sized + std::io::Write>(&mut self, w: &mut W, f: f64) -> std::io::Result<()> {
            if f.abs() >= 1e16 {
                // Display has no exponent: the shortest digits, then zeros.
                write!(w, "{f}.0")
            } else {
                serde_json::ser::CompactFormatter.write_f64(w, f)
            }
        }
    }
    let mut out = Vec::with_capacity(128);
    let mut ser = serde_json::Serializer::with_formatter(&mut out, Cypher);
    serde::Serialize::serialize(v, &mut ser).expect("a JSON value serializes");
    // serde_json writes UTF-8 only.
    unsafe { String::from_utf8_unchecked(out) }
}

/// A float as a JSON number text for compiled SQL: `json_text`'s form.
pub fn float_json_text(f: f64) -> String {
    json_text(&serde_json::Value::from(f))
}

/// A Cypher value as `og_cypher` returns it: jsonb, written by `json_text`
/// (pgrx's `JsonB` writes serde's text, see there). Declared as jsonb, so
/// the SQL signatures do not change.
pub struct CypherJson(pub serde_json::Value);

impl pgrx::datum::IntoDatum for CypherJson {
    fn into_datum(self) -> Option<Datum> {
        let c = CString::new(json_text(&self.0)).expect("JSON text has no NUL");
        unsafe { pgrx::fcinfo::direct_function_call_as_datum(pg_sys::jsonb_in, &[Some(Datum::from(c.as_ptr()))]) }
    }

    fn type_oid() -> pg_sys::Oid {
        pg_sys::JSONBOID
    }
}

unsafe impl pgrx::callconv::BoxRet for CypherJson {
    unsafe fn box_into<'fcx>(self, fcinfo: &mut pgrx::callconv::FcInfo<'fcx>) -> pgrx::datum::Datum<'fcx> {
        use pgrx::datum::IntoDatum;
        fcinfo.return_optional_datum(self.into_datum())
    }
}

pgrx::pgrx_sql_entity_graph::impl_sql_translatable!(CypherJson, "jsonb");

unsafe fn detoast(d: Datum) -> *const u8 {
    pg_sys::pg_detoast_datum(d.cast_mut_ptr::<pg_sys::varlena>()) as *const u8
}

/// The value of a jsonb datum.
unsafe fn read(d: Datum) -> J {
    let p = detoast(d);
    let root = p.add(4);
    let header = std::ptr::read_unaligned(root as *const u32);
    if header & JB_FSCALAR == 0 {
        return if header & JB_FOBJECT != 0 { J::Object } else { J::Array };
    }
    let je = std::ptr::read_unaligned(root.add(4) as *const u32);
    let data = root.add(8);
    match je & JENTRY_TYPEMASK {
        JENTRY_ISNULL => J::Null,
        JENTRY_ISBOOL_FALSE => J::Bool(false),
        JENTRY_ISBOOL_TRUE => J::Bool(true),
        JENTRY_ISSTRING => J::Str(data, (je & JENTRY_OFFLENMASK) as usize),
        JENTRY_ISNUMERIC => J::Num(numeric(data), data),
        _ => J::Object,
    }
}

/// A numeric (as stored in jsonb: a varlena, never NaN or infinite) as a
/// Cypher number: scale 0 is an integer, anything else a float.
unsafe fn numeric(q: *const u8) -> Num {
    let b0 = *q;
    let (len, hdr) = if b0 & 0x01 == 0x01 {
        ((b0 >> 1) as usize, 1usize)
    } else {
        ((std::ptr::read_unaligned(q as *const u32) >> 2) as usize, 4usize)
    };
    let n = q.add(hdr);
    let h = std::ptr::read_unaligned(n as *const u16);
    let (neg, dscale, weight, digits) = if h & 0x8000 != 0 {
        // NUMERIC_SHORT (NUMERIC_SPECIAL, NaN and infinities, are not in jsonb)
        let weight = if h & 0x0040 != 0 { (!0x003Fu16 | (h & 0x003F)) as i16 } else { (h & 0x003F) as i16 };
        (h & 0x2000 != 0, (h & 0x1F80) >> 7, weight as i32, n.add(2))
    } else {
        let weight = std::ptr::read_unaligned(n.add(2) as *const i16);
        (h & 0xC000 == 0x4000, h & 0x3FFF, weight as i32, n.add(4))
    };
    let hdr_total = digits as usize - q as usize;
    let nd = len.saturating_sub(hdr_total) / 2;
    let digit = |i: usize| std::ptr::read_unaligned(digits.add(2 * i) as *const i16) as i64;
    if dscale == 0 {
        // value = d0 d1 … (base 10000) × 10000^(weight − nd + 1), in i128
        // so that i64::MIN, whose magnitude is no i64, is read (D45).
        let mut acc: Option<i128> = Some(0);
        for i in 0..nd {
            acc = acc.and_then(|a| a.checked_mul(10000)).and_then(|a| a.checked_add(digit(i) as i128));
        }
        let zeros = weight - nd as i32 + 1;
        for _ in 0..zeros.max(0) {
            acc = acc.and_then(|a| a.checked_mul(10000));
        }
        return match acc.map(|a| if neg { -a } else { a }).and_then(|a| i64::try_from(a).ok()) {
            Some(v) if nd == 0 || zeros >= 0 => Num::Int(v),
            _ => Num::Big(Datum::from(q)),
        };
    }
    // A float. Its digits as one integer M times 10^(4·e): when M and 10^|4e|
    // are both exact doubles, one multiplication or division rounds the
    // value correctly — float8in's answer — without any text.
    let e4 = weight - nd as i32 + 1;
    if nd <= 4 && (-5..=5).contains(&e4) {
        let mut m: i64 = 0;
        for i in 0..nd {
            m = m * 10000 + digit(i);
        }
        if m < (1i64 << 53) {
            const P10: [f64; 23] = [
                1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
                1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
            ];
            let mf = m as f64;
            let v = if e4 >= 0 { mf * P10[(4 * e4) as usize] } else { mf / P10[(-4 * e4) as usize] };
            return Num::Float(if neg { -v } else { v });
        }
    }
    // Otherwise its decimal digits, parsed (correctly rounded, as float8in).
    let mut s = String::with_capacity(4 * nd + 8);
    if neg {
        s.push('-');
    }
    for i in 0..nd {
        if i == 0 {
            s.push_str(&digit(0).to_string());
        } else {
            s.push_str(&format!("{:04}", digit(i)));
        }
    }
    if nd == 0 {
        s.push('0');
    }
    s.push_str(&format!("e{}", 4 * (weight - nd as i32 + 1)));
    let f: f64 = s.parse().unwrap_or(f64::NAN);
    if !f.is_finite() {
        // Out of float8's range: PostgreSQL's own error, as the cast gave.
        let d = call(pg_sys::numeric_float8, &[Datum::from(q)]);
        return Num::Float(f64::from_bits(d.value() as u64));
    }
    Num::Float(f)
}

/// A PostgreSQL function called directly (its errors are PostgreSQL's).
unsafe fn call(f: unsafe fn(FunctionCallInfo) -> Datum, args: &[Datum]) -> Datum {
    let a: Vec<Option<Datum>> = args.iter().map(|d| Some(*d)).collect();
    pgrx::fcinfo::direct_function_call_as_datum(f, &a).unwrap_or(Datum::from(0usize))
}

unsafe fn numeric_from_str(s: &str) -> Datum {
    let c = CString::new(s).unwrap();
    call(pg_sys::numeric_in, &[Datum::from(c.as_ptr()), Datum::from(pg_sys::InvalidOid), Datum::from(-1i32)])
}

/// NaN and the infinities as numeric's text (they have no JSON number).
fn float_text(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f > 0.0 {
        "Infinity".into()
    } else {
        "-Infinity".into()
    }
}

/// A finite float as the numeric `x::text::numeric + 0.0` gives — its
/// shortest digits, scale at least 1 — built directly in numeric's own
/// format (base-10000 digits, the short header where it fits, as
/// `make_result` writes it) rather than printed and parsed.
unsafe fn float_numeric(f: f64) -> Datum {
    if !f.is_finite() {
        return numeric_from_str(&float_text(f));
    }
    Datum::from(float_numeric_after(f, 0))
}

/// A finite float as a jsonb number (`numeric_jsonb(float_numeric(f))` in
/// one allocation).
unsafe fn float_jsonb(f: f64) -> Datum {
    let p = float_numeric_after(f, 12);
    let nlen = (std::ptr::read_unaligned(p.add(12) as *const u32) >> 2) as usize;
    jsonb_header(p, nlen);
    Datum::from(p)
}

/// `float_numeric`'s numeric written `pre` bytes into a fresh palloc.
unsafe fn float_numeric_after(f: f64, pre: usize) -> *mut u8 {
    // float8out's digits (PostgreSQL's own shortest form — Rust's Display
    // picks another of two equally short candidates now and then): "123.45",
    // "1.5e-07", "4.2121970708085456e+16".
    let mut buf = [0u8; 40];
    let n = double_to_shortest_decimal_bufn(f.abs(), buf.as_mut_ptr() as *mut std::ffi::c_char) as usize;
    let text = &buf[..n];
    let (mant, exp) = match text.iter().position(|b| *b == b'e') {
        Some(i) => {
            let mut e = 0i32;
            for b in &text[i + 2..] {
                e = e * 10 + (b - b'0') as i32;
            }
            (&text[..i], if text[i + 1] == b'-' { -e } else { e })
        }
        None => (text, 0),
    };
    let int_len = mant.iter().position(|b| *b == b'.').unwrap_or(mant.len()) as i32;
    // At most 17 significant digits, and "0.0001"-style leading zeros.
    let mut dec = [0u8; 32];
    let mut nd = 0;
    for b in mant {
        if b.is_ascii_digit() {
            dec[nd] = b - b'0';
            nd += 1;
        }
    }
    let dec = &dec[..nd];
    // `dec` with the decimal point after `ip` digits.
    let ip = int_len + exp;
    let dscale = ((nd as i32 - ip).max(1)) as u16;
    let zero = dec.iter().all(|d| *d == 0);
    // Base-10000 groups: the first group holds decimal positions
    // [4*weight .. 4*weight+3] counted from the point.
    let mut weight = (ip - 1).div_euclid(4);
    let start = ip - 4 * (weight + 1); // position of dec[0] in the first group, ≤ 0
    let mut groups = [0i16; 12];
    let mut ng = 0;
    let mut acc = 0i16;
    let mut k = 0;
    let lead = (-start) as usize;
    for i in 0..(lead + nd).div_ceil(4) * 4 {
        let d = if i < lead || i - lead >= nd { 0 } else { dec[i - lead] as i16 };
        acc = acc * 10 + d;
        k += 1;
        if k == 4 {
            groups[ng] = acc;
            ng += 1;
            acc = 0;
            k = 0;
        }
    }
    let mut first = 0;
    while first < ng && groups[first] == 0 {
        first += 1;
        weight -= 1;
    }
    let mut last = ng;
    while last > first && groups[last - 1] == 0 {
        last -= 1;
    }
    let digits = &groups[first..last];
    let (neg, weight) = if zero || digits.is_empty() { (false, 0) } else { (f.is_sign_negative(), weight) };
    let short = dscale <= 0x3F && (-64..=63).contains(&weight);
    let hdr = if short { 2 } else { 4 };
    let len = 4 + hdr + 2 * digits.len();
    let base = pg_sys::palloc(pre + len) as *mut u8;
    let p = base.add(pre);
    std::ptr::write_unaligned(p as *mut u32, (len as u32) << 2);
    if short {
        let h: u16 = 0x8000
            | if neg { 0x2000 } else { 0 }
            | (dscale << 7)
            | if weight < 0 { 0x0040 } else { 0 }
            | ((weight as i16 as u16) & 0x003F);
        std::ptr::write_unaligned(p.add(4) as *mut u16, h);
    } else {
        std::ptr::write_unaligned(p.add(4) as *mut u16, if neg { 0x4000 } else { 0 } | (dscale & 0x3FFF));
        std::ptr::write_unaligned(p.add(6) as *mut i16, weight as i16);
    }
    for (i, g) in digits.iter().enumerate() {
        std::ptr::write_unaligned(p.add(4 + hdr + 2 * i) as *mut i16, *g);
    }
    base
}

/// The 12 bytes before a numeric of `nlen` bytes at `p + 12` that make
/// them a jsonb scalar, as `JsonbValueToJsonb` lays one out: the varlena
/// header, the raw-scalar array header, one numeric entry.
unsafe fn jsonb_header(p: *mut u8, nlen: usize) {
    std::ptr::write_unaligned(p as *mut u32, ((12 + nlen) as u32) << 2);
    std::ptr::write_unaligned(p.add(4) as *mut u32, 0x4000_0000 | JB_FSCALAR | 1);
    std::ptr::write_unaligned(p.add(8) as *mut u32, JENTRY_ISNUMERIC | nlen as u32);
}

/// A numeric as a jsonb scalar, laid out as `JsonbValueToJsonb` lays one
/// out: the raw-scalar array header, one numeric entry, the numeric.
unsafe fn numeric_jsonb(n: Datum) -> Datum {
    let q = pg_sys::pg_detoast_datum(n.cast_mut_ptr::<pg_sys::varlena>()) as *const u8;
    let nlen = (std::ptr::read_unaligned(q as *const u32) >> 2) as usize;
    let p = pg_sys::palloc(12 + nlen) as *mut u8;
    jsonb_header(p, nlen);
    std::ptr::copy_nonoverlapping(q, p.add(12), nlen);
    Datum::from(p)
}

unsafe fn num_datum(n: Num) -> Datum {
    match n {
        Num::Int(i) => Datum::from(pg_sys::int64_to_numeric(i)),
        Num::Float(f) => float_numeric(f),
        Num::Big(d) => d,
    }
}

unsafe fn to_f64(n: Num) -> f64 {
    match n {
        Num::Int(i) => i as f64,
        Num::Float(f) => f,
        Num::Big(d) => {
            let r = call(pg_sys::numeric_float8, &[d]);
            f64::from_bits(r.value() as u64)
        }
    }
}

/// Number op number, None for null. Floats follow float8's operators (their
/// overflow and underflow errors); integers are exact.
unsafe fn arith(op: i32, a: Num, b: Num) -> Option<Num> {
    if let (Num::Int(x), Num::Int(y)) = (a, b) {
        if op & OP_FLOAT == 0 && op & 7 != OP_POW {
            // Exact in i64, and an overflow is an error, as on the write path
            // (D45: past i64 this went on in numeric and printed a number
            // the write path had rounded to a float).
            let r = match op & 7 {
                OP_ADD => x.checked_add(y),
                OP_SUB => x.checked_sub(y),
                OP_MUL => x.checked_mul(y),
                OP_DIV => {
                    if y == 0 {
                        return None;
                    }
                    x.checked_div(y)
                }
                _ => {
                    if y == 0 {
                        return None;
                    }
                    Some(x.checked_rem(y).unwrap_or(0))
                }
            };
            return match r {
                Some(r) => Some(Num::Int(r)),
                None => overflow_error(sym(op)),
            };
        }
    }
    // Anything with a float — or a JSON number past i64, which is no Cypher
    // integer (the write path reads it as a float too) — in f64. A result
    // with no float value, ±Infinity, is null, as `x / 0` and `sqrt(-1)`
    // are (D45: PostgreSQL's overflow error here, null there); one that
    // underflows is the 0 or subnormal it is, not an error.
    let (x, y) = (to_f64(a), to_f64(b));
    let r = match op & 7 {
        OP_ADD => x + y,
        OP_SUB => x - y,
        OP_MUL => x * y,
        OP_DIV => {
            if y == 0.0 {
                return None;
            }
            x / y
        }
        OP_MOD => {
            if y == 0.0 {
                return None;
            }
            x % y
        }
        _ => {
            if (x == 0.0 && y < 0.0) || (x < 0.0 && y != y.trunc()) {
                return None;
            }
            x.powf(y)
        }
    };
    if !r.is_finite() {
        return None;
    }
    Some(Num::Float(r))
}

unsafe fn jsonb_of(v: &mut pg_sys::JsonbValue) -> Datum {
    Datum::from(pg_sys::JsonbValueToJsonb(v))
}

unsafe fn num_jsonb(n: Num) -> Datum {
    if let Num::Float(f) = n {
        if !f.is_finite() {
            // jsonb has no NaN or infinity: to_jsonb wrote them as strings.
            return str_jsonb(float_text(f).as_bytes());
        }
        return float_jsonb(f);
    }
    numeric_jsonb(num_datum(n))
}

unsafe fn str_jsonb(s: &[u8]) -> Datum {
    let buf = pg_sys::palloc(s.len().max(1)) as *mut u8;
    std::ptr::copy_nonoverlapping(s.as_ptr(), buf, s.len());
    let mut v: pg_sys::JsonbValue = std::mem::zeroed();
    v.type_ = pg_sys::jbvType::jbvString;
    v.val.string.len = s.len() as i32;
    v.val.string.val = buf as *mut std::ffi::c_char;
    jsonb_of(&mut v)
}

/// A scalar's text as `#>> '{}'` gives it, for string concatenation.
unsafe fn scalar_text(j: J) -> Vec<u8> {
    match j {
        J::Str(p, n) => std::slice::from_raw_parts(p, n).to_vec(),
        J::Bool(b) => if b { b"true".to_vec() } else { b"false".to_vec() },
        J::Num(_, q) => {
            let c = call(pg_sys::numeric_out, &[Datum::from(q)]);
            std::ffi::CStr::from_ptr(c.cast_mut_ptr::<std::ffi::c_char>()).to_bytes().to_vec()
        }
        _ => Vec::new(),
    }
}

/// `-x` (OP_NEG) and `abs(x)` (OP_ABS) of a jsonb value, as jsonb; None
/// for null. An integer's is exact, i64::MIN's an overflow; past i64 a JSON
/// number is a float, as in `arith`. `-` or `abs` of anything else is a type
/// error, as on the write path (D47: abs of a string was null here and read
/// as a number there). `toInteger` (OP_TOINT) and `toFloat` (OP_TOFLOAT) as
/// the write path's.
unsafe fn unary_json(x: Datum, op: i32) -> Option<Datum> {
    if op & OP_TOINT != 0 {
        return to_integer_json(x);
    }
    if op & OP_TOFLOAT != 0 {
        return to_float_json(x);
    }
    let neg = op & OP_NEG != 0;
    match read(x) {
        J::Num(Num::Int(i), _) => {
            let r = if neg { i.checked_neg() } else { i.checked_abs() };
            match r {
                Some(r) => Some(numeric_jsonb(Datum::from(pg_sys::int64_to_numeric(r)))),
                None => overflow_error(if neg { "unary -" } else { "abs()" }),
            }
        }
        J::Num(n, _) => {
            let f = to_f64(n);
            Some(num_jsonb(Num::Float(if neg { -f } else { f.abs() })))
        }
        J::Null => None,
        // `abs` of a string is no longer read as a number (D47).
        other => type_error(&format!(
            "{}: cannot apply {} to {}",
            super::eval::TYPE_ERROR,
            if neg { "unary -" } else { "abs()" },
            other.kind()
        )),
    }
}

/// `toFloat(x)` as the write path's `eval::to_float` (D47): a number as a
/// float, a string parsed, null for a string that is no number or a float
/// with no real value; a boolean, list or map a type error.
unsafe fn to_float_json(x: Datum) -> Option<Datum> {
    let f = match read(x) {
        J::Num(n, _) => to_f64(n),
        J::Str(p, n) => {
            let s = std::str::from_utf8(std::slice::from_raw_parts(p, n)).unwrap_or("").trim();
            s.parse::<f64>().ok()?
        }
        J::Null => return None,
        other => type_error(&format!("{}: cannot apply toFloat() to {}", super::eval::TYPE_ERROR, other.kind())),
    };
    f.is_finite().then(|| num_jsonb(Num::Float(f)))
}

/// `toInteger(x)` as the write path's `eval::to_integer`: an integer as
/// itself, a float or a numeric string truncated toward zero, null for any
/// other value; outside i64 an overflow (D45).
unsafe fn to_integer_json(x: Datum) -> Option<Datum> {
    let f = match read(x) {
        J::Num(Num::Int(i), _) => return Some(numeric_jsonb(Datum::from(pg_sys::int64_to_numeric(i)))),
        J::Num(n, _) => to_f64(n),
        J::Str(p, n) => {
            let s = std::str::from_utf8(std::slice::from_raw_parts(p, n)).unwrap_or("").trim();
            if let Ok(i) = s.parse::<i64>() {
                return Some(numeric_jsonb(Datum::from(pg_sys::int64_to_numeric(i))));
            }
            s.parse::<f64>().ok()?
        }
        // 1 or 0, as in Neo4j; a list or map a type error (D47).
        J::Bool(b) => return Some(numeric_jsonb(Datum::from(pg_sys::int64_to_numeric(b as i64)))),
        J::Null => return None,
        other => type_error(&format!("{}: cannot apply toInteger() to {}", super::eval::TYPE_ERROR, other.kind())),
    };
    if f.is_nan() {
        return None;
    }
    let t = f.trunc();
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&t) {
        overflow_error("toInteger()");
    }
    Some(numeric_jsonb(Datum::from(pg_sys::int64_to_numeric(t as i64))))
}

/// `l op r` over two jsonb values, as jsonb; None for null.
unsafe fn arith_json(l: Datum, r: Datum, op: i32) -> Option<Datum> {
    if op & OP_UNARY != 0 {
        return unary_json(l, op);
    }
    let (a, b) = (read(l), read(r));
    if let (J::Num(x, _), J::Num(y, _)) = (a, b) {
        return arith(op, x, y).map(|n| num_jsonb(n));
    }
    if matches!(a, J::Null) || matches!(b, J::Null) {
        return None;
    }
    if op & 7 == OP_ADD {
        if matches!(a, J::Array) || matches!(b, J::Array) {
            return Some(call(pg_sys::jsonb_concat, &[l, r]));
        }
        let text_like = |j: J| matches!(j, J::Str(..) | J::Num(..) | J::Bool(_));
        if (matches!(a, J::Str(..)) && text_like(b)) || (matches!(b, J::Str(..)) && text_like(a)) {
            let mut s = scalar_text(a);
            s.extend(scalar_text(b));
            return Some(str_jsonb(&s));
        }
    }
    type_error(&format!(
        "{}: cannot apply {} to {} and {}",
        super::eval::TYPE_ERROR,
        sym(op),
        a.kind(),
        b.kind()
    ));
}

macro_rules! finfo {
    ($name:ident) => {
        #[no_mangle]
        pub extern "C" fn $name() -> &'static pg_sys::Pg_finfo_record {
            const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
            &V1
        }
    };
}

finfo!(pg_finfo_og__arith);
/// `og__arith(l jsonb, r jsonb, op int4) RETURNS jsonb`, STRICT IMMUTABLE.
#[no_mangle]
#[pg_guard]
pub unsafe extern "C-unwind" fn og__arith(fcinfo: FunctionCallInfo) -> Datum {
    let l = pgrx::fcinfo::pg_getarg_datum_raw(fcinfo, 0);
    let r = pgrx::fcinfo::pg_getarg_datum_raw(fcinfo, 1);
    let op = pgrx::fcinfo::pg_getarg_datum_raw(fcinfo, 2).value() as i32;
    match arith_json(l, r, op) {
        Some(d) => d,
        None => pgrx::fcinfo::pg_return_null(fcinfo),
    }
}

finfo!(pg_finfo_og__float_op);
/// `og__float_op(l float8, r float8, op int4) RETURNS float8`, STRICT
/// IMMUTABLE: `l op r` for `+ - * / ^` as the write path's f64 computes it
/// (D45). Where PostgreSQL's float8 operators raise an overflow error the
/// result has no float value and is null, as `x / 0` (null here too) and
/// `sqrt(-1)` are; an underflow is the 0 or subnormal it is, not an error.
/// `^` with no real value (0 to a negative power, a negative number to a
/// fraction) is null, as `pow_sql` has it.
///
/// Called once per row wherever a declared float is computed, so it is kept
/// to plain f64 arithmetic, without `#[pg_guard]` (nothing here can panic
/// or raise) and without `arith`'s generic path: with both it cost about 6
/// ns a row more than float8's operator (0.99 against 0.88 ms for `WHERE
/// p_f * 2 > 5000` over 20,000 rows), now about 2 (`bench/micro_float.sql`).
#[no_mangle]
pub unsafe extern "C-unwind" fn og__float_op(fcinfo: FunctionCallInfo) -> Datum {
    let args = (*fcinfo).args.as_slice(3);
    let x = f64::from_bits(args[0].value.value() as u64);
    let y = f64::from_bits(args[1].value.value() as u64);
    let r = match args[2].value.value() as i32 & 7 {
        OP_ADD => x + y,
        OP_SUB => x - y,
        OP_MUL => x * y,
        OP_DIV if y != 0.0 => x / y,
        OP_MOD if y != 0.0 => x % y,
        OP_POW if !((x == 0.0 && y < 0.0) || (x < 0.0 && y != y.trunc())) => x.powf(y),
        _ => f64::NAN,
    };
    if r.is_finite() {
        Datum::from(r.to_bits())
    } else {
        (*fcinfo).isnull = true;
        Datum::from(0)
    }
}

finfo!(pg_finfo_og__float_json);
/// `og__float_json(float8) RETURNS jsonb`, STRICT IMMUTABLE: a float as a
/// JSON number that keeps its fraction (`to_jsonb(x::text::numeric + 0.0)`),
/// without the numeric's text being written and read again on the way.
#[no_mangle]
#[pg_guard]
pub unsafe extern "C-unwind" fn og__float_json(fcinfo: FunctionCallInfo) -> Datum {
    let d = pgrx::fcinfo::pg_getarg_datum_raw(fcinfo, 0);
    let f = f64::from_bits(d.value() as u64);
    if !f.is_finite() {
        // No JSON number: null, as the write path's serde_json writes one.
        return pgrx::fcinfo::pg_return_null(fcinfo);
    }
    num_jsonb(Num::Float(f))
}

finfo!(pg_finfo_og__type_error);
/// `og__type_error(message text) RETURNS text`, IMMUTABLE: raises the
/// message as a Cypher type error. Its argument names the operands' types,
/// so it is only folded at plan time where the error is certain.
#[no_mangle]
#[pg_guard]
pub unsafe extern "C-unwind" fn og__type_error(fcinfo: FunctionCallInfo) -> Datum {
    let msg = pgrx::fcinfo::pg_getarg::<String>(fcinfo, 0).unwrap_or_else(|| super::eval::TYPE_ERROR.to_string());
    type_error(&msg)
}

/// The running sum of `og__sum`: integers exactly, in i128 so that no
/// order of the rows can overflow it (only a total outside i64 does, D45),
/// and every value as f64 in order — the write path's sum once a float (or
/// a JSON number past i64, which is no Cypher integer) is seen.
#[repr(C)]
struct SumState {
    int: i128,
    fsum: f64,
    any_float: bool,
}

unsafe fn sum_state(fcinfo: FunctionCallInfo) -> *mut SumState {
    let mut ctx: pg_sys::MemoryContext = std::ptr::null_mut();
    if pg_sys::AggCheckCallContext(fcinfo, &mut ctx) == 0 {
        pgrx::error!("og__sum called outside an aggregate");
    }
    if pgrx::fcinfo::pg_arg_is_null(fcinfo, 0) {
        pg_sys::MemoryContextAllocZero(ctx, std::mem::size_of::<SumState>()) as *mut SumState
    } else {
        pgrx::fcinfo::pg_getarg_datum_raw(fcinfo, 0).cast_mut_ptr::<SumState>()
    }
}

unsafe fn sum_add(st: *mut SumState, n: Num) {
    let s = &mut *st;
    // Past f64 the float sum is infinite, and the result null (D45).
    s.fsum += to_f64(n);
    match n {
        Num::Int(i) => s.int += i as i128,
        _ => s.any_float = true,
    }
}

fn not_summable(kind: &str) -> ! {
    type_error(&format!("{}: cannot apply sum to {kind}", super::eval::TYPE_ERROR))
}

finfo!(pg_finfo_og__sum_step);
/// `og__sum_step(internal, jsonb)`: the transition of `og__sum(jsonb)`.
#[no_mangle]
#[pg_guard]
pub unsafe extern "C-unwind" fn og__sum_step(fcinfo: FunctionCallInfo) -> Datum {
    let st = sum_state(fcinfo);
    if !pgrx::fcinfo::pg_arg_is_null(fcinfo, 1) {
        match read(pgrx::fcinfo::pg_getarg_datum_raw(fcinfo, 1)) {
            J::Null => {}
            J::Num(n, _) => sum_add(st, n),
            other => not_summable(other.kind()),
        }
    }
    Datum::from(st)
}

finfo!(pg_finfo_og__sum_op_step);
/// `og__sum_step(internal, jsonb, jsonb, int4)`: the transition of
/// `og__sum(l, r, op)`, the sum of `l op r` (`og__arith`) over the rows.
#[no_mangle]
#[pg_guard]
pub unsafe extern "C-unwind" fn og__sum_op_step(fcinfo: FunctionCallInfo) -> Datum {
    let st = sum_state(fcinfo);
    if !pgrx::fcinfo::pg_arg_is_null(fcinfo, 1) && !pgrx::fcinfo::pg_arg_is_null(fcinfo, 2) {
        let l = pgrx::fcinfo::pg_getarg_datum_raw(fcinfo, 1);
        let r = pgrx::fcinfo::pg_getarg_datum_raw(fcinfo, 2);
        let op = pgrx::fcinfo::pg_getarg_datum_raw(fcinfo, 3).value() as i32;
        if let (J::Num(x, _), J::Num(y, _)) = (read(l), read(r)) {
            if let Some(n) = arith(op, x, y) {
                sum_add(st, n);
            }
        } else if let Some(v) = arith_json(l, r, op) {
            // `+` of strings or lists: a value, but not one to sum.
            match read(v) {
                J::Num(n, _) => sum_add(st, n),
                J::Null => {}
                other => not_summable(other.kind()),
            }
        }
    }
    Datum::from(st)
}

finfo!(pg_finfo_og__sum_final);
/// `og__sum_final(internal) RETURNS numeric`: an integer when every value
/// was one (0 for none; outside i64 an overflow), else the f64 sum as a
/// float (null when it is infinite).
#[no_mangle]
#[pg_guard]
pub unsafe extern "C-unwind" fn og__sum_final(fcinfo: FunctionCallInfo) -> Datum {
    if pgrx::fcinfo::pg_arg_is_null(fcinfo, 0) {
        return Datum::from(pg_sys::int64_to_numeric(0));
    }
    let s = &*pgrx::fcinfo::pg_getarg_datum_raw(fcinfo, 0).cast_mut_ptr::<SumState>();
    if s.any_float {
        if !s.fsum.is_finite() {
            return pgrx::fcinfo::pg_return_null(fcinfo);
        }
        return num_datum(Num::Float(s.fsum));
    }
    match i64::try_from(s.int) {
        Ok(i) => Datum::from(pg_sys::int64_to_numeric(i)),
        Err(_) => overflow_error("sum()"),
    }
}

#[cfg(test)]
mod tests {
    use super::{float_json_text, float_text, json_text};
    use serde_json::json;

    #[test]
    fn floats_keep_a_fraction_d45() {
        assert_eq!(float_json_text(1e17), "100000000000000000.0");
        assert_eq!(float_json_text(-1e16), "-10000000000000000.0");
        assert_eq!(float_json_text(12345678901234567.5), "12345678901234568.0");
        assert_eq!(float_json_text(1e15), "1000000000000000.0");
        assert_eq!(float_json_text(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(float_json_text(1.5e-7), "1.5e-7");
        assert_eq!(json_text(&json!({"a": [1e17, 2, "x\"y"], "b": i64::MAX})),
                   r#"{"a":[100000000000000000.0,2,"x\"y"],"b":9223372036854775807}"#);
    }

    #[test]
    fn non_finite_floats() {
        assert_eq!(float_text(f64::NAN), "NaN");
        assert_eq!(float_text(f64::INFINITY), "Infinity");
        assert_eq!(float_text(f64::NEG_INFINITY), "-Infinity");
    }
}
