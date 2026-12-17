//! Shared pflag decoding for the frpc CLI and SSH declarations.
use anyhow::{bail, ensure, Context, Result};

// pflag StringSlice and multi-pair StringToString read one CSV record.
pub fn flag_list(input: &str) -> Result<Vec<String>> {
    if input.is_empty() { return Ok(Vec::new()); }
    let mut chars = input.chars().peekable();
    let mut result = Vec::new();
    loop {
        let mut field = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next().context("unclosed CSV quote")? {
                    '"' if chars.next_if_eq(&'"').is_none() => break,
                    ch => field.push(ch),
                }
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if matches!(ch, ',' | '\n' | '\r') { break; }
                ensure!(ch != '"', "unexpected CSV quote");
                field.push(ch);
                chars.next();
            }
        }
        result.push(field);
        match chars.next() {
            None | Some('\n') => return Ok(result),
            Some('\r') if chars.peek() == Some(&'\n') || chars.peek().is_none() => return Ok(result),
            Some(',') => {}
            _ => bail!("expected a CSV separator"),
        }
    }
}

/// pflag treats a single '=' as one pair even if the value contains commas.
pub fn flag_pairs(raw: &str) -> Result<Vec<String>> {
    if raw.matches('=').count() == 1 {
        Ok(vec![raw.trim_matches('"').to_owned()])
    } else {
        ensure!(!raw.is_empty(), "expected KEY=VALUE");
        flag_list(raw)
    }
}
