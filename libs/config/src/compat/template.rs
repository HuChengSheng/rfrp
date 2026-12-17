mod comparison;
mod printf;

use anyhow::{anyhow, Context as _, Result};
use gtmpl_ng::{Context, FuncError, Number, ParseError, Slice, Template, Value};
use std::{path::Path, sync::LazyLock, time::Duration};

// frp exposes a process-wide snapshot shared by main files and includes.
static VALUES: LazyLock<Context> = LazyLock::new(|| {
    let envs = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, Value::String(value.into_string().ok()?))))
        .collect();
    Context::from(Value::Struct {
        type_name: "*config.Values",
        fields: Box::new([("Envs", Value::Map(envs))]),
    })
});

const MAX_NUMBERS: usize = 65_536;

fn numbers(arg: &Value) -> Result<Vec<i64>, FuncError> {
    let Value::String(text) = arg else { return Err(FuncError::UnableToConvertFromValue) };
    let mut result = Vec::new();
    for item in text.split(',') {
        let (start, end) = item.split_once('-').unwrap_or((item, item));
        let parse = |s: &str| s.trim().parse::<i64>().map_err(|_| FuncError::Generic("invalid number range".into()));
        let first = parse(start)?;
        let last = parse(end)?;
        if first < 0 || last < first {
            return Err(FuncError::Generic("invalid number range".into()));
        }
        if last - first >= (MAX_NUMBERS - result.len()) as i64 {
            return Err(FuncError::Generic("number range exceeds 65536 elements".into()));
        }
        result.extend(first..=last);
    }
    Ok(result)
}

fn number_range(args: &[Value]) -> Result<Value, FuncError> {
    let [arg] = args else { return Err(FuncError::ExactlyXArgs("parseNumberRange".into(), 1)) };
    Ok(Value::Slice(Slice::new("[]int64", numbers(arg)?.into_iter().map(range_value).collect())))
}

// Positive literals and loop indices are stored as unsigned int values
// by gtmpl. Retain the signed int64 type of frp's non-negative ranges.
fn range_value(n: i64) -> Value { Value::Number(Number::signed(n)) }

fn number_pairs(args: &[Value]) -> Result<Value, FuncError> {
    let [a, b] = args else { return Err(FuncError::ExactlyXArgs("parseNumberRangePair".into(), 2)) };
    let first = numbers(a)?;
    let second = numbers(b)?;
    if first.len() != second.len() {
        return Err(FuncError::Generic("number ranges differ in length".into()));
    }
    let pairs = first.into_iter().zip(second).map(|(a, b)| Value::Struct {
        type_name: "config.NumberPair",
        fields: Box::new([("First", range_value(a)), ("Second", range_value(b))]),
    });
    Ok(Value::Slice(Slice::new("[]config.NumberPair", pairs.collect())))
}

fn index(args: &[Value]) -> Result<Value, FuncError> {
    // Envs is map[string]string. Go's index returns the element's zero value
    // on a miss, while a field expression on the same map renders <no value>.
    match args {
        [Value::Map(envs), Value::String(name), rest @ ..] if !envs.contains_key(name) => {
            if !rest.is_empty() { return Err(FuncError::Generic("index of empty string".into())); }
            Ok(Value::String(String::new()))
        }
        [Value::Map(_), key, ..] if !matches!(key, Value::String(_)) => Err(FuncError::UnableToConvertFromValue),
        _ => gtmpl_ng::funcs::index(args),
    }
}

pub(super) fn read(path: &Path, legacy: bool) -> Result<String> {
    let input = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    render(input, path, legacy)
}

pub(super) fn render(input: String, path: &Path, legacy: bool) -> Result<String> {
    if !input.contains("{{") { return Ok(input); }
    let mut template = Template::with_name("frp");
    template.limits.deadline = Some(Duration::from_secs(8));
    template.add_func("index", index);
    template.add_func("printf", if legacy { printf::format::<true> } else { printf::format::<false> });
    comparison::register(&mut template);
    if !legacy {
        template.add_func("parseNumberRange", number_range);
        template.add_func("parseNumberRangePair", number_pairs);
    }
    // Engine error messages may contain source fragments or values from Envs.
    template.parse(input).map_err(|err| match err {
        ParseError::WithContext(pos, _) => anyhow!("invalid frp template in {} at {}:{}", path.display(), pos.line, pos.col),
        _ => anyhow!("invalid frp template in {}", path.display()),
    })?;
    template.render(&VALUES).map_err(|err| match err.as_structured() {
        Some(e) => anyhow!("frp template evaluation failed in {} at {}:{}", path.display(), e.context.line, e.context.col),
        None => anyhow!("frp template evaluation failed in {}", path.display()),
    })
}
