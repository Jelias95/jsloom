use anyhow::{Context, Result, ensure};
use node_semver::{Range, Version};

#[derive(Clone, Debug)]
pub(crate) enum Requirement {
    Single(Range),
    Alternatives(Vec<Range>),
}

impl Requirement {
    pub(crate) fn parse(spec: &str) -> Result<Self> {
        let mut rest = spec.trim();
        let first = conjunction(&mut rest)?;
        if rest.is_empty() {
            return Ok(match first {
                Some(range) => Self::Single(range),
                None => Self::Alternatives(Vec::new()),
            });
        }
        let mut ranges: Vec<_> = first.into_iter().collect();
        while !rest.is_empty() {
            take_word(&mut rest)?;
            if let Some(range) = conjunction(&mut rest)? {
                ranges.push(range);
            }
        }
        Ok(Self::Alternatives(ranges))
    }

    pub(crate) fn satisfies(&self, version: &Version) -> bool {
        match self {
            Self::Single(range) => range.satisfies(version),
            Self::Alternatives(ranges) => ranges.iter().any(|range| range.satisfies(version)),
        }
    }
}

fn take_word<'a>(input: &mut &'a str) -> Result<&'a str> {
    let word = input
        .split_whitespace()
        .next()
        .context("expected a version")?;
    *input = input[word.len()..].trim_start();
    Ok(word)
}

fn bound(input: &mut &str) -> Result<Range> {
    let start = *input;
    let token = take_word(input)?;
    let op = [">=", "<=", "~>", ">", "<", "^", "~", "="]
        .into_iter()
        .find(|op| token.starts_with(op));
    let value = match op {
        Some(op) if token == op => take_word(input)?,
        Some(op) => &token[op.len()..],
        None => token,
    };
    ensure!(partial_ok(value), "invalid version component {value:?}");
    if op.is_none() && input.split_whitespace().next() == Some("-") {
        take_word(input)?;
        let end = take_word(input)?;
        ensure!(partial_ok(end), "invalid range endpoint {end:?}");
    }
    Ok(Range::parse(start[..start.len() - input.len()].trim_end())?)
}

// node-semver 2.2 parses disjoint adjacent comparators as a union. Only `||`
// can start a new alternative; keep parsing after an empty intersection to reject junk.
fn conjunction(rest: &mut &str) -> Result<Option<Range>> {
    let mut range = Some(bound(rest)?);
    while !rest.is_empty() && rest.split_whitespace().next() != Some("||") {
        let next = bound(rest)?;
        range = range.and_then(|current| current.intersect(&next));
    }
    Ok(range)
}

fn partial_ok(token: &str) -> bool {
    let token = token.strip_prefix(['v', 'V']).unwrap_or(token);
    let core_end = token.find(['-', '+']).unwrap_or(token.len());
    let (core, qualifier) = token.split_at(core_end);
    if !qualifier.is_empty() {
        let identifiers = qualifier
            .trim_start_matches(['-', '+'])
            .split('.')
            .all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        if !identifiers {
            return false;
        }
    }
    let mut count = 0;
    for part in core.split('.') {
        count += 1;
        if count > 3
            || part.is_empty()
            || !(matches!(part, "x" | "X" | "*") || part.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
    }
    qualifier.is_empty() || count == 3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_alternatives_can_restart_an_empty_intersection() -> Result<()> {
        let current = Version::parse("24.14.0")?;
        for spec in [">24 <25", "<25 >24", "22 24", ">24 <25 >=23"] {
            assert!(!Requirement::parse(spec)?.satisfies(&current), "{spec}");
        }
        let alternatives = Requirement::parse(">24 <25 || 20.1 - 20.4 || >= 26 < 28")?;
        assert!(!alternatives.satisfies(&current));
        assert!(alternatives.satisfies(&Version::parse("20.4.10")?));
        assert!(alternatives.satisfies(&Version::parse("27.0.1")?));
        for spec in ["22 24 junk", "22 ||", "24||25", "24 -", ">= <24"] {
            assert!(Requirement::parse(spec).is_err(), "{spec}");
        }
        Ok(())
    }
}
