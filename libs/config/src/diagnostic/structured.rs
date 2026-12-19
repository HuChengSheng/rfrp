//! Look up one schema path after validation fails. JSON is a subset of
//! YAML flow syntax. Decoding and duplicate checks stay format-specific.
use super::Position;
use serde_saphyr::granit_parser::{Event, Parser};

// Only keep the unmatched suffix at each nesting level. In particular, never
// build paths from input values or materialize a second configuration tree.
enum Container<'a> {
    // None means the map expects a key. Some(None) skips an unrelated value.
    Map {
        path: Option<&'a str>,
        value: Option<Option<&'a str>>,
    },
    Seq {
        wanted: Option<(usize, &'a str)>,
        index: usize,
    },
}

fn key_suffix<'a>(path: &'a str, key: &str) -> Option<&'a str> {
    let tail = path.strip_prefix(key)?;
    if tail.is_empty() || tail.starts_with('[') {
        Some(tail)
    } else {
        tail.strip_prefix('.')
    }
}

fn index_suffix(path: &str) -> Option<(usize, &str)> {
    let (index, tail) = path.strip_prefix('[')?.split_once(']')?;
    Some((index.parse().ok()?, tail.strip_prefix('.').unwrap_or(tail)))
}

pub(super) fn locate(input: &str, name: &str) -> Option<Position> {
    let mut stack = Vec::new();
    let mut best = None;
    let mut remaining = name.len();
    for next in Parser::new_from_str(input) {
        let (event, span) = next.ok()?;
        if !event.is_node() {
            if matches!(event, Event::MappingEnd { .. } | Event::SequenceEnd { .. }) {
                stack.pop()?;
            }
            continue;
        }
        let at = Position(span.start.line(), span.start.col() + 1);
        let path = match stack.last_mut() {
            None => Some(name),
            Some(Container::Seq { wanted, index }) => {
                let child = wanted.filter(|(n, _)| *n == *index).map(|(_, tail)| tail);
                *index += 1;
                child
            }
            Some(Container::Map { path, value }) => match value.take() {
                Some(child) => child,
                None => {
                    let Event::Scalar { value: key, .. } = event else {
                        return None;
                    };
                    *value = Some(path.and_then(|p| key_suffix(p, &key)));
                    // Keep the alias as a fallback so an exact key wins.
                    if matches!((*path, key.as_ref()),
                        (Some("port"), "listen") | (Some("dynamic_backends"), "dynamic_plugins")) {
                        *value = Some(*path);
                    }
                    continue;
                }
            },
        };
        if let Some(tail) = path.filter(|_| !stack.is_empty()) {
            if tail.is_empty() {
                return Some(at);
            }
            if !tail.starts_with('[') && tail.len() <= remaining {
                remaining = tail.len();
                best = Some(at);
            }
        }
        match event {
            Event::MappingStart { .. } => {
                let path = path.map(|tail| {
                    if name.strip_suffix(tail).and_then(|s| s.rsplit('.').next()) == Some("proxy") {
                        tail.strip_prefix("[0]")
                            .map(|s| s.strip_prefix('.').unwrap_or(s))
                            .unwrap_or(tail)
                    } else {
                        tail
                    }
                });
                if path == Some("") {
                    return Some(at);
                }
                stack.push(Container::Map { path, value: None });
            }
            Event::SequenceStart { .. } => {
                stack.push(Container::Seq {
                    wanted: path.and_then(index_suffix),
                    index: 0,
                });
            }
            _ => {}
        }
    }
    best
}
