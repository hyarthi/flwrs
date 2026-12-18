//! Paged lists in the API: `offset`, `limit` and `q` (search words) in, a
//! page plus `total` (how many match the search) out. Every list resource
//! takes these; each says which fields its search reads.

use crate::storage::PageQuery;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

/// The largest page any list sends.
pub(crate) const MAX_LIMIT: i64 = 200;
/// The page sent when none is asked for.
pub(crate) const DEFAULT_LIMIT: i64 = 50;

/// Which page of a list, and its search.
#[derive(Deserialize, IntoParams, Debug, Default, Clone)]
#[into_params(parameter_in = Query)]
pub(crate) struct PageParams {
    /// Rows to skip; default 0.
    pub offset: Option<i64>,
    /// Rows in the page: 1–200; default 50. Values outside are clamped.
    pub limit: Option<i64>,
    /// Words that must each be in one of the list's searched fields (case
    /// aside; at most 8 count).
    pub q: Option<String>,
}

impl PageParams {
    pub(crate) fn query(&self) -> PageQuery {
        PageQuery::new(
            self.offset.unwrap_or(0).max(0),
            self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT),
        )
        .searching(self.q.as_deref().unwrap_or(""))
    }
}

/// Where a page sits: what every paged answer carries beside its rows.
#[derive(Serialize, ToSchema, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PageOf {
    /// How many rows match the search in all.
    pub total: u64,
    pub offset: i64,
    pub limit: i64,
}

impl PageOf {
    pub(crate) fn new(query: &PageQuery, total: u64) -> Self {
        Self {
            total,
            offset: query.offset,
            limit: query.limit,
        }
    }
}

/// Whether every word of `query` is in one of `fields` (lowercased): a list
/// searched in memory.
pub(crate) fn matches<'a>(query: &PageQuery, fields: impl IntoIterator<Item = &'a str>) -> bool {
    if query.search.is_empty() {
        return true;
    }
    let fields: Vec<String> = fields.into_iter().map(str::to_lowercase).collect();
    query
        .search
        .iter()
        .all(|w| fields.iter().any(|f| f.contains(w.as_str())))
}

/// The page of `rows` (already searched and ordered) `query` asks for, and
/// how many there were: a list cut in memory.
pub(crate) fn cut<T>(rows: Vec<T>, query: &PageQuery) -> (Vec<T>, PageOf) {
    let total = rows.len() as u64;
    let page = rows
        .into_iter()
        .skip(usize::try_from(query.offset).unwrap_or(usize::MAX))
        .take(usize::try_from(query.limit).unwrap_or(0))
        .collect();
    (page, PageOf::new(query, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_are_clamped_and_words_lowercased() {
        let q = PageParams::default().query();
        assert_eq!((q.offset, q.limit, q.search.len()), (0, DEFAULT_LIMIT, 0));
        let q = PageParams {
            offset: Some(-5),
            limit: Some(10_000),
            q: Some("  Foo   BAR ".into()),
        }
        .query();
        assert_eq!((q.offset, q.limit), (0, MAX_LIMIT));
        assert_eq!(q.search, ["foo", "bar"]);
        assert_eq!(
            PageParams {
                limit: Some(0),
                ..Default::default()
            }
            .query()
            .limit,
            1
        );
        assert_eq!(
            PageQuery::new(0, 1).searching("50%_!x").like_patterns(),
            ["%50!%!_!!x%"]
        );
        let q = PageQuery::new(1, 2).searching("B");
        let rows: Vec<&str> = ["a", "ab", "b", "bc", "c"]
            .into_iter()
            .filter(|r| matches(&q, [*r]))
            .collect();
        assert_eq!(
            cut(rows, &q),
            (
                vec!["b", "bc"],
                PageOf {
                    total: 3,
                    offset: 1,
                    limit: 2
                }
            )
        );
        let many = "a b c d e f g h i j";
        assert_eq!(
            PageQuery::new(0, 1).searching(many).search.len(),
            PageQuery::MAX_WORDS
        );
    }
}
