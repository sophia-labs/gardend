//! Reading a layer a page at a time: one block by address, a range of blocks by their first and
//! last address, or a division; in reading order, `limit` blocks per page, and a cursor for the
//! next page. The cursor is `o:<ordinal>` (the next block to read); send it back with the same
//! selection.

use crate::{Block, TextLayer};

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub address: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub division: Option<String>,
    /// Blocks per page.
    pub limit: usize,
    pub cursor: Option<String>,
    /// Also return the notes the page's blocks call (those not already on the page).
    pub include_notes: bool,
    /// Stop a page early once its text passes this many characters (0: no bound). A page always
    /// has at least one block.
    pub max_chars: usize,
}

#[derive(Debug)]
pub struct Page<'a> {
    /// What was selected, in words.
    pub selection: String,
    /// Blocks the selection holds, all pages together.
    pub matched: usize,
    pub blocks: Vec<&'a Block>,
    pub notes: Vec<&'a Block>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectError {
    /// Parameters that cannot go together.
    Conflict(String),
    /// `key` names an address the layer does not have; `near` are addresses like it.
    UnknownAddress {
        key: &'static str,
        address: String,
        near: Vec<String>,
    },
    UnknownDivision {
        division: String,
        near: Vec<String>,
    },
    BadRange(String),
    BadCursor(String),
}

impl std::fmt::Display for SelectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let near = |near: &[String]| {
            if near.is_empty() {
                String::new()
            } else {
                format!("; addresses like it: {}", near.join(", "))
            }
        };
        match self {
            SelectError::Conflict(message) => write!(f, "{message}"),
            SelectError::UnknownAddress {
                key,
                address,
                near: list,
            } => {
                write!(f, "{key}: no block has the address {address}{}", near(list))
            }
            SelectError::UnknownDivision {
                division,
                near: list,
            } => {
                write!(
                    f,
                    "division: no division has the address {division}{}",
                    near(list)
                )
            }
            SelectError::BadRange(message) => write!(f, "{message}"),
            SelectError::BadCursor(message) => write!(f, "cursor: {message}"),
        }
    }
}

impl std::error::Error for SelectError {}

fn nearest<'a>(wanted: &str, candidates: impl Iterator<Item = &'a str>) -> Vec<String> {
    let common = |a: &str, b: &str| a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    let scored: Vec<(usize, &str)> = candidates.map(|c| (common(wanted, c), c)).collect();
    let best = scored.iter().map(|(score, _)| *score).max().unwrap_or(0);
    if best < 2 {
        return Vec::new();
    }
    scored
        .into_iter()
        .filter(|(score, _)| *score == best)
        .take(5)
        .map(|(_, c)| c.to_string())
        .collect()
}

fn find<'a>(
    layer: &'a TextLayer,
    key: &'static str,
    address: &str,
) -> Result<&'a Block, SelectError> {
    layer
        .block(address)
        .ok_or_else(|| SelectError::UnknownAddress {
            key,
            address: address.to_string(),
            near: nearest(
                address,
                layer.blocks.iter().map(|block| block.address.as_str()),
            ),
        })
}

fn division_addresses(layer: &TextLayer) -> Vec<&str> {
    fn walk<'a>(divisions: &'a [crate::Division], out: &mut Vec<&'a str>) {
        for division in divisions {
            out.push(&division.address);
            walk(&division.children, out);
        }
    }
    let mut out = Vec::new();
    walk(&layer.divisions, &mut out);
    out
}

pub fn select<'a>(layer: &'a TextLayer, query: &Query) -> Result<Page<'a>, SelectError> {
    let by_range = query.from.is_some() || query.to.is_some();
    let modes = [query.address.is_some(), by_range, query.division.is_some()]
        .iter()
        .filter(|on| **on)
        .count();
    if modes > 1 {
        return Err(SelectError::Conflict(
            "give one of address, from/to, or division".to_string(),
        ));
    }
    let max_ordinal = layer.blocks.len() as u32;
    let (selection, lo, hi, division) = if let Some(address) = &query.address {
        let block = find(layer, "address", address)?;
        (
            format!("address {address}"),
            block.ordinal,
            block.ordinal,
            None,
        )
    } else if by_range {
        let lo = match &query.from {
            Some(from) => find(layer, "from", from)?.ordinal,
            None => 1,
        };
        let hi = match &query.to {
            Some(to) => find(layer, "to", to)?.ordinal,
            None => max_ordinal,
        };
        if lo > hi {
            return Err(SelectError::BadRange(format!(
                "from ({}) comes after to ({}) in reading order",
                query.from.as_deref().unwrap_or(""),
                query.to.as_deref().unwrap_or("")
            )));
        }
        (
            format!(
                "from {} to {}",
                query.from.as_deref().unwrap_or("the start"),
                query.to.as_deref().unwrap_or("the end")
            ),
            lo,
            hi,
            None,
        )
    } else if let Some(division) = &query.division {
        let found = layer
            .division(division)
            .ok_or_else(|| SelectError::UnknownDivision {
                division: division.clone(),
                near: nearest(division, division_addresses(layer).into_iter()),
            })?;
        (
            format!("division {division}"),
            found.first.unwrap_or(1),
            found.last.unwrap_or(0),
            Some(division.as_str()),
        )
    } else {
        ("the whole text".to_string(), 1, max_ordinal, None)
    };
    let in_selection = |block: &Block| {
        block.ordinal >= lo
            && block.ordinal <= hi
            && division.is_none_or(|d| block.division.iter().any(|a| a == d))
    };
    let start = match &query.cursor {
        Some(cursor) => {
            let ordinal: u32 = cursor
                .strip_prefix("o:")
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| {
                    SelectError::BadCursor(format!("{cursor} is not a cursor this tool gave"))
                })?;
            if ordinal < lo || ordinal > hi.saturating_add(1) {
                return Err(SelectError::BadCursor(format!(
                    "{cursor} is outside the selection ({selection})"
                )));
            }
            ordinal
        }
        None => lo,
    };
    let limit = query.limit.max(1);
    let matched = layer
        .blocks
        .iter()
        .filter(|block| in_selection(block))
        .count();
    let mut blocks = Vec::new();
    let mut chars = 0usize;
    let mut next_cursor = None;
    for block in layer
        .blocks
        .iter()
        .filter(|block| block.ordinal >= start && in_selection(block))
    {
        let full = blocks.len() >= limit
            || (query.max_chars > 0 && !blocks.is_empty() && chars >= query.max_chars);
        if full {
            next_cursor = Some(format!("o:{}", block.ordinal));
            break;
        }
        chars += block.text.chars().count();
        blocks.push(block);
    }
    let mut notes = Vec::new();
    if query.include_notes {
        for block in &blocks {
            for note in &block.notes {
                let on_page = blocks.iter().any(|b| &b.address == note);
                let listed = notes.iter().any(|b: &&Block| &b.address == note);
                if !on_page && !listed {
                    if let Some(found) = layer.block(note) {
                        notes.push(found);
                    }
                }
            }
        }
    }
    Ok(Page {
        selection,
        matched,
        blocks,
        notes,
        next_cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{derive_as, Format};

    fn layer() -> TextLayer {
        derive_as(
            br##"<html><body><section id="s1"><h1 id="h1">One</h1><p id="a">Alpha</p><p id="b">Beta<a role="doc-noteref" href="#n">1</a></p></section><section id="s2"><p id="c">Gamma</p><p id="n" role="doc-footnote">Note</p></section></body></html>"##,
            Format::Html,
        )
        .unwrap()
    }

    #[test]
    fn by_address_range_division_and_pages() {
        let layer = layer();
        let one = select(
            &layer,
            &Query {
                address: Some("b".into()),
                limit: 10,
                include_notes: true,
                ..Query::default()
            },
        )
        .unwrap();
        assert_eq!(one.blocks.len(), 1);
        assert_eq!(one.notes[0].address, "n");

        let range = select(
            &layer,
            &Query {
                from: Some("a".into()),
                to: Some("c".into()),
                limit: 2,
                ..Query::default()
            },
        )
        .unwrap();
        assert_eq!(range.matched, 3);
        assert_eq!(
            range
                .blocks
                .iter()
                .map(|b| b.address.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        let cursor = range.next_cursor.clone().unwrap();
        let next = select(
            &layer,
            &Query {
                from: Some("a".into()),
                to: Some("c".into()),
                limit: 2,
                cursor: Some(cursor),
                ..Query::default()
            },
        )
        .unwrap();
        assert_eq!(next.blocks[0].address, "c");
        assert!(next.next_cursor.is_none());

        let division = select(
            &layer,
            &Query {
                division: Some("s2".into()),
                limit: 10,
                ..Query::default()
            },
        )
        .unwrap();
        assert_eq!(division.blocks.len(), 2);
    }

    #[test]
    fn refusals_name_the_problem() {
        let layer = layer();
        let unknown = select(
            &layer,
            &Query {
                address: Some("h2".into()),
                limit: 1,
                ..Query::default()
            },
        )
        .unwrap_err();
        assert!(unknown.to_string().contains("no block has the address h2"));
        let both = select(
            &layer,
            &Query {
                address: Some("a".into()),
                division: Some("s1".into()),
                limit: 1,
                ..Query::default()
            },
        )
        .unwrap_err();
        assert!(matches!(both, SelectError::Conflict(_)));
        let backwards = select(
            &layer,
            &Query {
                from: Some("c".into()),
                to: Some("a".into()),
                limit: 1,
                ..Query::default()
            },
        )
        .unwrap_err();
        assert!(matches!(backwards, SelectError::BadRange(_)));
        let cursor = select(
            &layer,
            &Query {
                cursor: Some("x".into()),
                limit: 1,
                ..Query::default()
            },
        )
        .unwrap_err();
        assert!(matches!(cursor, SelectError::BadCursor(_)));
    }
}
