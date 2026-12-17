//! Go type checks for the values supplied by frp. In particular, the text
//! of an environment variable must not silently compare unequal to a number.
use gtmpl_ng::{FuncError, NumberKind, Template, Value};
use std::cmp::Ordering;

fn incompatible() -> FuncError {
    FuncError::Generic("incompatible types for comparison".into())
}

fn integer(n: NumberKind) -> Option<i128> {
    match n {
        NumberKind::Unsigned(n) => Some(n.into()),
        NumberKind::Signed(n) => Some(n.into()),
        _ => None,
    }
}

fn order(a: &Value, b: &Value) -> Result<Ordering, FuncError> {
    match (a, b) {
        (Value::String(a), Value::String(b)) => Ok(a.cmp(b)),
        (Value::Number(a), Value::Number(b)) => match (a.kind(), b.kind()) {
            (NumberKind::Float(a), NumberKind::Float(b)) => a.partial_cmp(&b).ok_or_else(incompatible),
            (a, b) => Ok(integer(a).ok_or_else(incompatible)?.cmp(&integer(b).ok_or_else(incompatible)?)),
        },
        _ => Err(incompatible()),
    }
}

fn equal(a: &Value, b: &Value) -> Result<bool, FuncError> {
    use Value::*;
    match (a, b) {
        (Nil | NoValue, Nil | NoValue) => Ok(true),
        (Nil | NoValue, _) | (_, Nil | NoValue) => Ok(false),
        (Bool(a), Bool(b)) => Ok(a == b),
        // The exposed structs are *Values (always the same root pointer)
        // and NumberPair (two comparable integer fields).
        (Struct { type_name: left, .. }, Struct { type_name: right, .. }) if left == right =>
            Ok(left.starts_with('*') || a == b),
        _ => Ok(order(a, b)?.is_eq()),
    }
}

fn ordered(args: &[Value], test: impl FnOnce(Ordering) -> bool) -> Result<Value, FuncError> {
    let [a, b] = args else { return Err(FuncError::Generic("comparison requires two arguments".into())) };
    Ok(Value::Bool(test(order(a, b)?)))
}

pub(super) fn register(template: &mut Template) {
    template.add_func("eq", |args| {
        let [first, second, rest @ ..] = args else { return Err(FuncError::AtLeastXArgs("eq".into(), 2)) };
        for other in std::iter::once(second).chain(rest) {
            if equal(first, other)? { return Ok(Value::Bool(true)); }
        }
        Ok(Value::Bool(false))
    });
    template.add_func("ne", |args| {
        let [a, b] = args else { return Err(FuncError::ExactlyXArgs("ne".into(), 2)) };
        Ok(Value::Bool(!equal(a, b)?))
    });
    template.add_func("lt", |args| ordered(args, Ordering::is_lt));
    template.add_func("le", |args| ordered(args, Ordering::is_le));
    template.add_func("gt", |args| ordered(args, Ordering::is_gt));
    template.add_func("ge", |args| ordered(args, Ordering::is_ge));
}
