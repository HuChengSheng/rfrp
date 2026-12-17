//! frp enumerates one literal directory and applies Go filepath.Match to file names.
use std::{
    fs,
    path::{Path, PathBuf},
    str::Chars,
};

use anyhow::{Context, Result};

enum Atom {
    AnyMany,
    AnyOne,
    Literal(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl Atom {
    fn accepts(&self, ch: char) -> bool {
        match self {
            Self::AnyMany | Self::AnyOne => true,
            Self::Literal(expected) => *expected == ch,
            Self::Class { negated, ranges } => {
                ranges.iter().any(|(lo, hi)| *lo <= ch && ch <= *hi) != *negated
            }
        }
    }
}

fn class_char(chars: &mut std::iter::Peekable<Chars<'_>>) -> Option<char> {
    match chars.next()? {
        ']' | '-' => None,
        '\\' if !cfg!(windows) => chars.next(),
        literal => Some(literal),
    }
}

// As with filepath.Match, a malformed pattern contributes no matching entries.
fn compile(pattern: &str) -> Option<Vec<Atom>> {
    let mut atoms = Vec::new();
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        let atom = match ch {
            '*' => Atom::AnyMany,
            '?' => Atom::AnyOne,
            '\\' if !cfg!(windows) => Atom::Literal(chars.next()?),
            '[' => {
                let negated = chars.next_if_eq(&'^').is_some();
                let mut ranges = Vec::new();
                loop {
                    let lo = class_char(&mut chars)?;
                    let hi = if chars.next_if_eq(&'-').is_some() {
                        class_char(&mut chars)?
                    } else {
                        lo
                    };
                    ranges.push((lo, hi));
                    if chars.next_if_eq(&']').is_some() {
                        break;
                    }
                }
                Atom::Class { negated, ranges }
            }
            literal => Atom::Literal(literal),
        };
        atoms.push(atom);
    }
    Some(atoms)
}

fn matches(atoms: &[Atom], name: &str) -> bool {
    let name: Vec<_> = name.chars().collect();
    let (mut pos, mut atom) = (0, 0);
    let mut last_star = None;
    while pos < name.len() {
        if matches!(atoms.get(atom), Some(Atom::AnyMany)) {
            atom += 1;
            last_star = Some((atom, pos));
        } else if atoms.get(atom).is_some_and(|a| a.accepts(name[pos])) {
            atom += 1;
            pos += 1;
        } else if let Some((next, consumed)) = last_star {
            // Extend the most recent * by one character and retry its suffix.
            pos = consumed + 1;
            atom = next;
            last_star = Some((next, pos));
        } else {
            return false;
        }
    }
    atoms[atom..].iter().all(|a| matches!(a, Atom::AnyMany))
}

/// A new JSON file must not become a member of the source INI's include
/// set. Compare directory identities even if the pattern uses a symlink.
pub(super) fn covers(pattern: &str, output: &Path) -> Result<bool> {
    let source = Path::new(pattern);
    let directory = |p: &Path| fs::canonicalize(
        p.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."))
    );
    let Some(atoms) = source.file_name().and_then(|s| s.to_str()).and_then(compile) else {
        return Ok(false);
    };
    let name = output.file_name().and_then(|s| s.to_str()).context("invalid output name")?;
    Ok(matches(&atoms, name) && directory(source)? == directory(output)?)
}

pub fn files(pattern: &str) -> Result<Vec<PathBuf>> {
    let path = Path::new(pattern);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = std::path::absolute(parent)?;
    let entries = fs::read_dir(&dir)
        .with_context(|| format!("reading include directory {}", dir.display()))?;
    let Some(atoms) = path.file_name().and_then(|s| s.to_str()).and_then(compile) else {
        return Ok(Vec::new());
    };
    let mut matched = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
        if matches(&atoms, &entry.file_name().to_string_lossy())
            && !entry
                .file_type()
                .with_context(|| format!("reading include entry {}", entry.path().display()))?
                .is_dir()
        {
            matched.push(entry.path());
        }
    }
    matched.sort();
    Ok(matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_filename_patterns() {
        for (pattern, name, expected) in [
            ("*.toml", ".hidden.toml", true),
            ("a**b*c", "aabcabc", true),
            ("[α-γ]?.toml", "β猫.toml", true),
            ("[^0-9]*", "42", false),
            ("[!a]", "!", true),
            ("*x?", "x", false),
            ("a[", "a[", false),
        ] {
            assert_eq!(
                compile(pattern).is_some_and(|p| matches(&p, name)),
                expected,
                "{pattern} / {name}"
            );
        }
        #[cfg(unix)]
        assert!(matches(
            &compile(r"literal\*.toml").unwrap(),
            "literal*.toml"
        ));
    }
}
