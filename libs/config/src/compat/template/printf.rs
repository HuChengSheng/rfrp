//! Keep Go's argument order and types. Delegate ordinary scalar verbs to the
//! template engine, limiting expansion before formatting collections.
use gtmpl_ng::{FuncError, NumberKind, Value};

const LIMIT: usize = 1_000_000;

fn limit() -> FuncError {
    FuncError::Generic("template formatting limit exceeded".into())
}

fn append(out: &mut String, part: &str) -> Result<(), FuncError> {
    if part.len() > LIMIT.saturating_sub(out.len()) {
        return Err(limit());
    }
    out.push_str(part);
    Ok(())
}

fn kind(v: &Value, legacy: bool) -> &'static str {
    match v {
        Value::Number(n) if n.is_byte() => "uint8",
        Value::Number(n) => match n.kind() {
            NumberKind::Signed(n) if n >= 0 => "int64",
            NumberKind::Float(_) => "float64",
            _ => "int",
        },
        Value::String(_) => "string",
        Value::Bool(_) => "bool",
        Value::Slice(view) => view.type_name,
        Value::Struct { type_name: "*config.Values", .. } if legacy => "*legacy.Values",
        Value::Struct { type_name, .. } => type_name,
        Value::Map(_) => "map[string]string",
        _ => "<nil>",
    }
}

#[derive(Default)]
struct Spec {
    legacy: bool,
    flags: String,
    width: usize,
    precision: Option<usize>,
}

impl Spec {
    fn scalar(&self, verb: char, value: &Value) -> Result<String, FuncError> {
        let sharp = self.flags.contains('#');
        let plus = self.flags.contains('+');
        if verb == 'T' {
            return self.scalar('s', &Value::String(kind(value, self.legacy).into()));
        }
        if let Value::Number(n) = value {
            if n.is_byte() && verb == 'v' && sharp {
                return self.scalar('x', value);
            }
            match n.kind() {
                NumberKind::Float(f)
                    if matches!(verb, 'x' | 'X' | 'b')
                        || sharp && matches!(verb, 'g' | 'G' | 'f' | 'F' | 'e' | 'E') =>
                {
                    return Ok(self.float(f, verb));
                }
                NumberKind::Signed(_) | NumberKind::Unsigned(_)
                    if matches!(verb, 'e' | 'E' | 'f' | 'F' | 'g' | 'G') =>
                {
                    let digits = self.scalar('d', value)?;
                    return Ok(format!("%!{verb}({}={digits})", kind(value, self.legacy)));
                }
                _ => {}
            }
        }
        let (verb, flags) = if verb == 'v' && sharp && matches!(value, Value::String(_)) {
            ('q', self.flags.replace(['#', '+'], ""))
        } else if verb == 'v' && plus {
            ('v', self.flags.replace('+', ""))
        } else {
            (verb, self.flags.clone())
        };
        let precision = self.precision.map(|n| format!(".{n}")).unwrap_or_default();
        let width = if self.width == 0 {
            String::new()
        } else {
            self.width.to_string()
        };
        let fmt = Value::String(format!("%{flags}{width}{precision}{verb}"));
        let args = [fmt, value.clone()];
        match gtmpl_ng::funcs::printf(&args)? {
            Value::String(s) => Ok(s),
            _ => Err(FuncError::UnableToConvertFromValue),
        }
    }

    fn float(&self, value: f64, verb: char) -> String {
        use gtmpl_ng::{format_float, FloatFormat};
        let magnitude = value.abs();
        let mut base = match verb {
            'b' | 'x' | 'X' => binary(magnitude, verb, self.precision),
            'f' | 'F' => format_float(magnitude, FloatFormat::Fixed, self.precision),
            'e' => format_float(magnitude, FloatFormat::Exponent, self.precision),
            'E' => format_float(magnitude, FloatFormat::ExponentUpper, self.precision),
            'G' => format_float(magnitude, FloatFormat::GeneralUpper, self.precision),
            _ => format_float(magnitude, FloatFormat::General, self.precision),
        };
        if self.flags.contains('#') && verb != 'b' {
            let exponent = if matches!(verb, 'x' | 'X') {
                base.find(['p', 'P'])
            } else {
                base.find(['e', 'E'])
            };
            let tail = exponent.map(|at| base.split_off(at)).unwrap_or_default();
            let significant = base
                .trim_start_matches(['0', '.'])
                .bytes()
                .filter(|&b| b != b'.')
                .count()
                .max(1);
            if !base.contains('.') {
                base.push('.');
            }
            if matches!(verb, 'g' | 'G' | 'x') {
                let zeros = self.precision.unwrap_or(6).saturating_sub(significant);
                base.extend(std::iter::repeat_n('0', zeros));
            }
            base.push_str(&tail);
        }
        let sign = if value.is_sign_negative() {
            "-"
        } else if self.flags.contains('+') {
            "+"
        } else if self.flags.contains(' ') {
            " "
        } else {
            ""
        };
        let pad = self.width.saturating_sub(base.len() + sign.len());
        if self.flags.contains('-') {
            format!("{sign}{base}{}", " ".repeat(pad))
        } else if self.flags.contains('0') {
            format!("{sign}{}{base}", "0".repeat(pad))
        } else {
            format!("{}{sign}{base}", " ".repeat(pad))
        }
    }

    fn render(&self, out: &mut String, verb: char, v: &Value) -> Result<(), FuncError> {
        let sharp = verb == 'v' && self.flags.contains('#');
        if verb != 'T' {
            match v {
                Value::Slice(view) => {
                    if sharp {
                        append(out, kind(v, self.legacy))?;
                    }
                    append(out, if sharp { "{" } else { "[" })?;
                    for (i, item) in view.items().iter().enumerate() {
                        if i > 0 {
                            append(out, if sharp { ", " } else { " " })?;
                        }
                        self.render(out, verb, item)?;
                    }
                    return append(out, if sharp { "}" } else { "]" });
                }
                Value::Struct { type_name, fields } => {
                    if type_name.starts_with('*') {
                        append(out, "&")?;
                    }
                    if sharp {
                        append(out, kind(v, self.legacy).trim_start_matches('*'))?;
                    }
                    append(out, "{")?;
                    for (i, (k, field)) in fields.iter().enumerate() {
                        if i > 0 {
                            append(out, if sharp { ", " } else { " " })?;
                        }
                        if sharp || (verb == 'v' && self.flags.contains('+')) {
                            append(out, k)?;
                            append(out, ":")?;
                        }
                        self.render(out, verb, field)?;
                    }
                    return append(out, "}");
                }
                Value::Map(map) => {
                    let mut entries: Vec<_> = map.iter().collect();
                    entries.sort_unstable_by_key(|(key, _)| *key);
                    append(out, if sharp { "map[string]string{" } else { "map[" })?;
                    for (i, (key, entry)) in entries.into_iter().enumerate() {
                        if i > 0 {
                            append(out, if sharp { ", " } else { " " })?;
                        }
                        self.render(out, verb, &Value::String(key.clone()))?;
                        append(out, ":")?;
                        self.render(out, verb, entry)?;
                    }
                    return append(out, if sharp { "}" } else { "]" });
                }
                _ => {}
            }
        }
        append(out, &self.scalar(verb, v)?)
    }
}

// For %b retain the original significand. For %x normalize subnormals,
// round the requested nibbles to nearest even, then handle a carry.
fn binary(value: f64, verb: char, precision: Option<usize>) -> String {
    let bits = value.to_bits();
    let biased = (bits >> 52) as i32;
    let mut exponent = biased.max(1) - 1023;
    let mut mantissa = bits & ((1u64 << 52) - 1);
    if biased != 0 {
        mantissa |= 1u64 << 52;
    }
    if verb == 'b' {
        return format!("{mantissa}p{:+}", exponent - 52);
    }
    if mantissa == 0 {
        exponent = 0;
    } else {
        let shift = mantissa.leading_zeros() - 11;
        mantissa <<= shift;
        exponent -= shift as i32;
    }
    let places = precision.unwrap_or(13);
    if places < 13 {
        let shift = 52 - 4 * places;
        let half = 1u64 << (shift - 1);
        let rest = mantissa & ((1u64 << shift) - 1);
        mantissa >>= shift;
        if rest > half || (rest == half && mantissa & 1 == 1) {
            mantissa += 1;
        }
        mantissa <<= shift;
        if mantissa == 1u64 << 53 {
            mantissa >>= 1;
            exponent += 1;
        }
    }
    let mut fraction = format!("{:013x}", mantissa & ((1u64 << 52) - 1));
    fraction.truncate(places);
    if precision.is_none() {
        fraction.truncate(fraction.trim_end_matches('0').len());
    } else if places > 13 {
        fraction.extend(std::iter::repeat_n('0', places - 13));
    }
    let point = if fraction.is_empty() { "" } else { "." };
    let mut text = format!("0x{}{point}{fraction}p{exponent:+03}", mantissa >> 52);
    if verb == 'X' {
        text.make_ascii_uppercase();
    }
    text
}

struct Arguments<'a> {
    args: &'a [Value],
    next: usize,
    indexed: bool,
}

impl<'a> Arguments<'a> {
    fn take(&mut self) -> Option<&'a Value> {
        let value = self.args.get(self.next)?;
        self.next += 1;
        Some(value)
    }

    fn index(&mut self, fmt: &mut &str, valid: &mut bool) -> bool {
        if !fmt.starts_with('[') {
            return false;
        }
        self.indexed = true;
        if let Some((number, tail)) = fmt[1..].split_once(']') {
            *fmt = tail;
            if let Ok(i) = number.parse::<usize>() {
                if i > 0 && i <= self.args.len() {
                    self.next = i - 1;
                } else {
                    *valid = false;
                }
                return true;
            }
        } else {
            *fmt = &fmt[1..];
        }
        *valid = false;
        false
    }

    fn size(
        &mut self,
        fmt: &mut &str,
        out: &mut String,
        precision: bool,
    ) -> Result<Option<i64>, FuncError> {
        if let Some(tail) = fmt.strip_prefix('*') {
            *fmt = tail;
            if let Some(Value::Number(n)) = self.take() {
                if let Some(i) = n
                    .as_i64()
                    .filter(|i| i.unsigned_abs() <= LIMIT as u64 && (!precision || *i >= 0))
                {
                    return Ok(Some(i));
                }
            }
            append(
                out,
                if precision {
                    "%!(BADPREC)"
                } else {
                    "%!(BADWIDTH)"
                },
            )?;
            return Ok(None);
        }
        let digits = fmt.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return Ok(precision.then_some(0));
        }
        let size = fmt[..digits].parse::<i64>().map_err(|_| limit())?;
        if size > LIMIT as i64 {
            return Err(limit());
        }
        *fmt = &fmt[digits..];
        Ok(Some(size))
    }
}

pub(super) fn format<const LEGACY: bool>(args: &[Value]) -> Result<Value, FuncError> {
    let [Value::String(format), values @ ..] = args else {
        return Err(FuncError::UnableToConvertFromValue);
    };
    let mut args = Arguments {
        args: values,
        next: 0,
        indexed: false,
    };
    let mut fmt = format.as_str();
    let mut out = String::new();
    while let Some((literal, tail)) = fmt.split_once('%') {
        append(&mut out, literal)?;
        fmt = tail;
        let mut spec = Spec {
            legacy: LEGACY,
            ..Spec::default()
        };
        while let Some(flag) = fmt.chars().next().filter(|&c| "#0+- ".contains(c)) {
            if !spec.flags.contains(flag) {
                spec.flags.push(flag);
            }
            fmt = &fmt[1..];
        }
        let mut valid = true;
        let mut indexed = args.index(&mut fmt, &mut valid);
        if fmt.starts_with('*') {
            indexed = false;
        }
        if let Some(width) = args.size(&mut fmt, &mut out, false)? {
            if indexed {
                valid = false;
            }
            if width < 0 {
                spec.flags.push('-');
            }
            spec.width = width.unsigned_abs() as usize;
        }
        if fmt.len() > 1 && fmt.starts_with('.') {
            if indexed {
                valid = false;
            }
            fmt = &fmt[1..];
            indexed = args.index(&mut fmt, &mut valid);
            if fmt.starts_with('*') {
                indexed = false;
            }
            spec.precision = args.size(&mut fmt, &mut out, true)?.map(|v| v as usize);
        }
        if !indexed {
            args.index(&mut fmt, &mut valid);
        }
        let Some(verb) = fmt.chars().next() else {
            append(&mut out, "%!(NOVERB)")?;
            break;
        };
        fmt = &fmt[verb.len_utf8()..];
        if verb == '%' {
            append(&mut out, "%")?;
        } else if !valid {
            append(&mut out, &format!("%!{verb}(BADINDEX)"))?;
        } else if let Some(value) = args.take() {
            spec.render(&mut out, verb, value)?;
        } else {
            append(&mut out, &format!("%!{verb}(MISSING)"))?;
        }
    }
    append(&mut out, fmt)?;
    if !args.indexed && args.next < values.len() {
        append(&mut out, "%!(EXTRA ")?;
        for (i, v) in values[args.next..].iter().enumerate() {
            if i > 0 {
                append(&mut out, ", ")?;
            }
            append(&mut out, kind(v, LEGACY))?;
            if !matches!(v, Value::Nil | Value::NoValue) {
                append(&mut out, "=")?;
                Spec {
                    legacy: LEGACY,
                    ..Spec::default()
                }
                .render(&mut out, 'v', v)?;
            }
        }
        append(&mut out, ")")?;
    }
    Ok(Value::String(out))
}
