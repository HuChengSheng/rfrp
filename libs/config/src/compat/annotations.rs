use anyhow::{ensure, Result};
use std::collections::BTreeMap;

fn valid_component(part: &str, name: bool) -> bool {
    let bytes = part.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-'
            || (name && matches!(b, b'_' | b'.')))
}

pub fn validate_annotations(annotations: &BTreeMap<String, String>) -> Result<()> {
    let mut total = 0usize;
    for (key, value) in annotations {
        // frp uses Go's simple Unicode lowercase mapping for validation only.
        let folded: String = key.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect();
        let name = if let Some((prefix, name)) = folded.split_once('/') {
            ensure!(prefix.len() <= 253 && prefix.split('.').all(|part| valid_component(part, false)),
                "invalid annotation key {key:?}: invalid DNS prefix");
            name
        } else {
            &folded
        };
        ensure!(name.len() <= 63 && valid_component(name, true), "invalid annotation key {key:?}: invalid name");
        total += key.len() + value.len();
    }
    ensure!(total <= 256 * 1024, "annotations exceed the 256 KiB limit");
    Ok(())
}
