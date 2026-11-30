//! Paging of listings: the requested page, the page of rows a service returns, and paged searches.

use serde::Deserialize;
use serde_json::Value;

use super::Failure;

#[derive(Clone, Copy, Deserialize)]
pub(crate) struct Page {
    #[serde(default)]
    pub(crate) page: u32,
    #[serde(default = "page_size")]
    pub(crate) size: u32,
}

pub(crate) const fn page_size() -> u32 {
    100
}

impl Page {
    pub(crate) fn new(page: u32, size: u32) -> Self {
        Self { page, size }
    }

    pub(crate) fn bounds(self) -> Result<(i64, i64), Failure> {
        if !(1..=200).contains(&self.size) {
            return Err(Failure::Invalid(
                "Page size must be between 1 and 200".into(),
            ));
        }
        Ok((
            i64::from(self.size) + 1,
            i64::from(self.page) * i64::from(self.size),
        ))
    }

    /// The requested page of `rows`, which were fetched with one look-ahead row (see `bounds`).
    pub(crate) fn paged<T>(self, mut rows: Vec<T>) -> Paged<T> {
        let more = rows.len() > self.size as usize;
        rows.truncate(self.size as usize);
        Paged {
            rows,
            more,
            private: false,
        }
    }
}

/// One page that PostgreSQL rendered as a JSON array (see [`raw_page_sql`]); it is sent without decoding.
pub(crate) struct RawPage {
    pub(crate) json: String,
    pub(crate) more: bool,
    pub(crate) private: bool,
}

impl RawPage {
    /// The page as JSON values, for callers that inspect the rows.
    pub(crate) fn into_paged(self) -> Result<Paged, Failure> {
        let rows = serde_json::from_str(&self.json)
            .map_err(|error| Failure::Database(sqlx::Error::Decode(Box::new(error))))?;
        Ok(Paged {
            rows,
            more: self.more,
            private: self.private,
        })
    }
}

/// Renders a page in SQL. `rows_sql` selects `v jsonb` and its 1-based position `n`, with one look-ahead row
/// (see [`Page::bounds`]); `size_sql` is the page size. Top-level `_private` markers are removed and, like
/// `output::redact`, any `privateResource` or `_private` flag marks the page private. Projections with nested
/// `_private` markers must keep using [`Paged`].
pub(crate) fn raw_page_sql(rows_sql: &str, size_sql: &str) -> String {
    format!(
        "SELECT '['||coalesce(string_agg((v-'_private')::text,',' ORDER BY n) FILTER (WHERE n<={size_sql}),'')||']',
           count(*)>{size_sql},
           coalesce(bool_or(v @? '$.**.privateResource ? (@ == true)' OR v @? '$.**._private ? (@ == true)')
             FILTER (WHERE n<={size_sql}),false)
         FROM ({rows_sql}) rows"
    )
}

/// One page of a listing and whether more rows follow.
pub(crate) struct Paged<T = Value> {
    pub(crate) rows: Vec<T>,
    pub(crate) more: bool,
    /// Marks the page as private inventory even when no row carries a private marker.
    pub(crate) private: bool,
}

impl<T: serde::Serialize> Paged<T> {
    /// The page with its rows as JSON values.
    pub(crate) fn into_values(self) -> Paged {
        Paged {
            rows: self
                .rows
                .into_iter()
                .map(|row| serde_json::to_value(row).unwrap_or(Value::Null))
                .collect(),
            more: self.more,
            private: self.private,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct CatalogQuery {
    #[serde(default)]
    pub(crate) page: u32,
    #[serde(default = "default_page_size")]
    pub(crate) size: u32,
    #[serde(default)]
    pub(crate) search: String,
}

impl CatalogQuery {
    pub(crate) fn validate(&self) -> Result<&str, Failure> {
        if !(1..=200).contains(&self.size) {
            return Err(Failure::Invalid(
                "Page size must be between 1 and 200".into(),
            ));
        }
        let search = self.search.trim();
        if search.chars().count() > 255 {
            return Err(Failure::Invalid(
                "Search must be at most 255 characters".into(),
            ));
        }
        Ok(search)
    }
}

pub(crate) fn default_page_size() -> u32 {
    50
}
