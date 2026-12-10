//! The built-in stores and caches.
pub mod cache;
pub mod persistence;

#[cfg(feature = "docker")]
pub(crate) mod container;
#[cfg(feature = "yaml")]
pub(crate) mod executors;

/// Runs schema statements one at a time (Postgres prepares only one per query), in one transaction under an advisory
/// lock: processes that start together on an empty database would otherwise race to create the same tables, and
/// `IF NOT EXISTS` does not prevent that.
#[cfg(feature = "postgres")]
pub(crate) async fn create_postgres_schema(
    pool: &sqlx::postgres::PgPool,
    statements: Vec<&'static str>,
) -> std::result::Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    // An arbitrary key that only this function uses ("jackdaw" in ASCII).
    sqlx::query("SELECT pg_advisory_xact_lock(29943427162726775)")
        .execute(&mut *transaction)
        .await?;
    for statement in statements {
        if !statement.trim().is_empty() {
            sqlx::query(statement).execute(&mut *transaction).await?;
        }
    }
    transaction.commit().await
}
