//! The databases `support::postgres` makes on the test server: each test's
//! own is gone once the test is over, and one a run left behind (a test that
//! was interrupted) is removed by a later run once it is over an hour old,
//! while the databases of tests still running are left alone.
//!
//! Test names carry the issue's check numbers `p03_` and `p04_`.

mod support;

use std::{
    error::Error,
    time::{Duration, SystemTime},
};

use nitinol::sqlx::sqlx::{self, AssertSqlSafe, Executor as _, PgPool, postgres::PgPoolOptions};
use support::{
    postgres::{TestDatabase, database_name, drop_stale_databases},
    wait::{REACTION_DEADLINE, eventually},
};

type TestResult = Result<(), Box<dyn Error>>;

const MINUTE: Duration = Duration::from_secs(60);

async fn admin(server_url: &str) -> Result<PgPool, Box<dyn Error>> {
    Ok(PgPoolOptions::new()
        .max_connections(1)
        .connect(server_url)
        .await?)
}

async fn exists(admin: &PgPool, name: &str) -> Result<bool, Box<dyn Error>> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(name)
            .fetch_one(admin)
            .await?,
    )
}

/// A database named as `support::postgres` names one made at `created_at`.
async fn create_made_at(admin: &PgPool, created_at: SystemTime) -> Result<String, Box<dyn Error>> {
    let name = database_name(created_at);
    // A database name cannot be a bind parameter; this one is made of a
    // fixed prefix, digits and hex, so nothing in it was shaped by input.
    admin
        .execute(AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .await?;
    Ok(name)
}

async fn drop_database(admin: &PgPool, name: &str) -> TestResult {
    admin
        .execute(AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
        )))
        .await?;
    Ok(())
}

// ------------------------------------------------------------------------ P3 ----

#[tokio::test]
async fn p03_a_test_database_is_removed_from_the_server_when_the_test_drops_it() -> TestResult {
    // Given a test's database, still connected to as the application's
    // connections are when a test ends.
    let database = TestDatabase::create().await?;
    let name = database.name().to_owned();
    let admin = admin(database.server_url()).await?;
    let _application = database.connect().await?;
    assert!(exists(&admin, &name).await?, "database precondition");

    // When the test is done with it.
    drop(database);

    // Then the server removes it. Dropping waits for the removal only for a
    // bounded time, after which the server finishes it on its own, so its
    // absence is awaited rather than read at once.
    eventually(
        &format!("{name} being removed"),
        REACTION_DEADLINE,
        async || Ok(!exists(&admin, &name).await?),
    )
    .await
}

// ------------------------------------------------------------------------ P4 ----

#[tokio::test]
async fn p04_removing_stale_databases_keeps_those_made_within_the_hour() -> TestResult {
    // Given, on the test server, a database a test has just made, one made 59
    // minutes ago and one made 61 minutes ago.
    let current = TestDatabase::create().await?;
    let admin = admin(current.server_url()).await?;
    let now = SystemTime::now();
    let young = create_made_at(&admin, now - 59 * MINUTE).await?;
    let stale = create_made_at(&admin, now - 61 * MINUTE).await?;

    // When the stale databases are removed as of now.
    let removed = drop_stale_databases(current.server_url(), now).await;

    // Then only the one over an hour old is gone.
    let current_kept = exists(&admin, current.name()).await?;
    let young_kept = exists(&admin, &young).await?;
    let stale_kept = exists(&admin, &stale).await?;
    drop_database(&admin, &young).await?;
    drop_database(&admin, &stale).await?;
    removed?;
    assert!(current_kept, "the running test's database was removed");
    assert!(young_kept, "a database made 59 minutes ago was removed");
    assert!(!stale_kept, "a database made 61 minutes ago was kept");
    Ok(())
}
