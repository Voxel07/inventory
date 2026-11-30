//! SQL assembled from the filters a request actually uses, so PostgreSQL can cache one plan per filter set
//! instead of re-planning catch-all `($n IS NULL OR …)` predicates on every call.

use sqlx::{Arguments, Encode, Postgres, Type, error::BoxDynError, postgres::PgArguments};

use super::Failure;

/// Bound parameters in placeholder order.
#[derive(Default)]
pub(crate) struct SqlArgs {
    arguments: PgArguments,
    error: Option<BoxDynError>,
}

impl SqlArgs {
    /// Binds `value` as the next parameter and returns its placeholder (`$n`).
    pub(crate) fn bind<'t, T>(&mut self, value: T) -> String
    where
        T: Encode<'t, Postgres> + Type<Postgres>,
    {
        if let Err(error) = self.arguments.add(value) {
            self.error.get_or_insert(error);
        }
        format!("${}", self.arguments.len())
    }

    /// The arguments for `sqlx::query_*_with`, or the first encoding error.
    pub(crate) fn finish(self) -> Result<PgArguments, Failure> {
        match self.error {
            Some(error) => Err(Failure::Database(sqlx::Error::Encode(error))),
            None => Ok(self.arguments),
        }
    }
}
