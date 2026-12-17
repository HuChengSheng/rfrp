use gtmpl_value_ng::Value;

// Go template strings distinguish byte escapes from Unicode escapes.
// Every step consumes a scalar or a full escape. Incomplete escapes fail
// without slicing through a UTF-8 character or retrying the same input.
enum Literal {
    Byte(u8),
    Rune(char),
}

fn digits(chars: &mut std::str::Chars<'_>, count: usize, radix: u32) -> Option<u32> {
    let mut number = 0;
    for _ in 0..count {
        number = number * radix + chars.next()?.to_digit(radix)?;
    }
    Some(number)
}

fn literal(chars: &mut std::str::Chars<'_>, quote: char) -> Option<Literal> {
    let c = chars.next()?;
    if c == '\n' || c == quote {
        return None;
    }
    if c != '\\' {
        return Some(Literal::Rune(c));
    }
    let rune = match chars.next()? {
        'a' => '\x07',
        'b' => '\x08',
        'f' => '\x0c',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\x0b',
        '\\' => '\\',
        c if c == quote => c,
        'x' => return Some(Literal::Byte(digits(chars, 2, 16)? as u8)),
        c @ '0'..='7' => {
            let byte = c.to_digit(8)? * 64 + digits(chars, 2, 8)?;
            return Some(Literal::Byte(u8::try_from(byte).ok()?));
        }
        'u' => char::from_u32(digits(chars, 4, 16)?)?,
        'U' => char::from_u32(digits(chars, 8, 16)?)?,
        _ => return None,
    };
    Some(Literal::Rune(rune))
}

pub fn unquote_char(s: &str, quote: char) -> Option<char> {
    let mut chars = s.strip_prefix(quote)?.strip_suffix(quote)?.chars();
    let rune = match literal(&mut chars, quote)? {
        Literal::Byte(byte) => char::from(byte),
        Literal::Rune(rune) => rune,
    };
    chars.next().is_none().then_some(rune)
}

pub fn unquote_str(s: &str) -> Option<String> {
    if let Some(raw) = s.strip_prefix('`') {
        let raw = raw.strip_suffix('`')?;
        return (!raw.contains('`')).then(|| raw.replace('\r', ""));
    }
    let raw = s.strip_prefix('"')?.strip_suffix('"')?;
    let mut chars = raw.chars();
    let mut bytes = Vec::with_capacity(raw.len());
    while !chars.as_str().is_empty() {
        match literal(&mut chars, '"')? {
            Literal::Byte(byte) => bytes.push(byte),
            Literal::Rune(c) => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    // rfrp configuration text must be valid UTF-8 after decoding. Do not
    // alter credentials or proxy names by substituting replacement runes.
    String::from_utf8(bytes).ok()
}

/// Whether `val` is *absent*: a lookup that found nothing, which Go represents as an
/// invalid value and renders as `<no value>`.
///
/// Absent is not the same as nil, and the difference is load-bearing. A field access
/// on an absent receiver yields another absent value, however deep the chain, while a
/// field access on nil is an error -- Go draws the same line between an invalid
/// `reflect.Value` and a nil interface. Anything deciding emptiness or truthiness,
/// on the other hand, treats the two alike; use [`is_absent_or_nil`] there.
pub fn is_absent(val: &Value) -> bool {
    matches!(val, Value::NoValue)
}

/// Whether `val` carries no data, either because a lookup found nothing or because it
/// is explicitly nil. This is the right test for emptiness and truthiness; see
/// [`is_absent`] for the cases that have to tell the two apart.
pub fn is_absent_or_nil(val: &Value) -> bool {
    matches!(val, Value::NoValue | Value::Nil)
}

pub fn is_true(val: &Value) -> bool {
    match *val {
        Value::Bool(ref b) => *b,
        Value::String(ref s) => !s.is_empty(),
        Value::Array(ref a) => !a.is_empty(),
        Value::Slice(ref view) => !view.items().is_empty(),
        Value::Struct { .. } => true,
        Value::Object(ref o) => !o.is_empty(),
        Value::Map(ref m) => !m.is_empty(),
        Value::Function(_) => true,
        Value::NoValue | Value::Nil => false,
        Value::Number(ref n) => n.as_f64().map_or_else(|| n.as_u64() != Some(0), |f| f != 0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unquote_char() {
        let s = "'→'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, Some('→'));
        let s = "'→←'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, None);
        let s = r"'\xf0\x9f\x92\xa9'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, None);
        let s = r"'\xf0\x9f\x92\xa'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, None);
        let s = r"'\xf0\x9f\x92\xa99'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, None);
        let s = r"'\u263a'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, Some('☺'));
        let s = r"'\uD83D\uDCA9'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, None);
        let s = r"'\uD83\uDCA9'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, None);
        let s = r"'\uD83D\uDCA9B'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, None);
        let s = r"'\U0001F4A9'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, Some('💩'));
        let s = r"'\U0001F4A'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, None);
        let s = r"'\U0001F4A99'";
        let c = unquote_char(s, '\'');
        assert_eq!(c, None);
    }

    #[test]
    fn template_literal_boundaries() {
        assert_eq!(unquote_char(r"'\xff'", '\''), Some('ÿ'));
        assert_eq!(unquote_char(r"'\377'", '\''), Some('ÿ'));
        assert_eq!(unquote_str(r#""\xc3\251-\U0001F63A-tail""#).as_deref(), Some("é-😺-tail"));
        assert_eq!(unquote_str("`a\\b\r\nc`").as_deref(), Some("a\\b\nc"));
        for bad in [r#""\x""#, r#""\u1""#, r#""\U猫""#, r#""\x1猫""#,
                    r#""\uD800""#, r#""\400""#, r#""\xff""#] {
            assert!(unquote_str(bad).is_none());
        }
    }

    #[test]
    fn test_unquote_str() {
        let s = r#""Fran & Freddie's Diner""#;
        let u = unquote_str(s);
        assert_eq!(u, Some("Fran & Freddie's Diner".to_owned()));
        let s = r#""Fran & Freddie's Diner\t\u263a""#;
        let u = unquote_str(s);
        assert_eq!(u, Some("Fran & Freddie's Diner\t☺".to_owned()));
    }

    #[test]
    fn test_is_true() {
        let t = Value::from(1i8);
        assert!(is_true(&t));
        let t = Value::from(0u32);
        assert!(!is_true(&t));
    }
}
