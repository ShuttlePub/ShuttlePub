//! The PostgreSQL a test points the application at.
//!
//! `SHUTTLEPUB_TEST_DATABASE_URL` names a database to use. Without it, every
//! test process uses the `postgres` database of the one container named
//! `shuttlepub-test-postgres`, starting it if no process has: test runners
//! such as `cargo nextest` run each test in a process of its own, and one
//! container per process would be one per test. The container is left running
//! for the next run; nothing removes it when the tests are over. When neither
//! is available the test fails: a test that needs a database never passes
//! without one.
//!
//! Each test gets a schema of its own in that database, so tests that run in
//! parallel never read each other's events. The URL a test hands the
//! application sets the connection's search path to that schema, so the
//! application, in-process or as the binary, works in it without knowing of
//! it. A test that has stopped its application removes the schema with
//! [`TestDatabase::remove`]; one dropped without that is removed by its
//! `Drop`, which does not hold the test up for long. A test that was
//! interrupted leaves its schema behind; the first test of a later process
//! removes the ones made more than an hour ago, which no test still running
//! can own.

mod container;

use std::{
    error::Error,
    sync::{Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nitinol::{
    eventsource::system::EventSourceSystem,
    sqlx::{
        PostgresStore,
        sqlx::{self, AssertSqlSafe, Executor as _, PgPool, postgres::PgPoolOptions},
    },
};

use super::wait::{REACTION_DEADLINE, eventually};
use container::{CONTAINER_NAME, shared_container};

pub const TEST_DATABASE_URL: &str = "SHUTTLEPUB_TEST_DATABASE_URL";

/// The idle timeout of the systems the tests build: short, so a test can see
/// aggregates and projectors stop, and long enough that the dispatches one
/// request makes all reach the same activation.
pub const TEST_IDLE_TIMEOUT: Duration = Duration::from_millis(500);

const SCHEMA_PREFIX: &str = "shuttlepub_test_";

/// How long dropping a [`TestDatabase`] that was not removed waits for the
/// server to remove its schema. Removing a schema waits for the transactions
/// that use its tables; one the application runs on the test's runtime
/// cannot finish while that runtime waits here. Past the bound, the test goes
/// on with the statement sent, and the server finishes it once the test's
/// runtime has carried on or closed its connections.
const DROP_WAIT: Duration = Duration::from_secs(1);

/// Age past which a test schema is one a run left behind.
const STALE_AFTER: Duration = Duration::from_secs(60 * 60);

/// The database this process's tests make their schemas in, decided by the
/// first test that needs one.
static DATABASE_URL: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();

/// A schema of its own for one test, in the database this run reaches;
/// removed by [`remove`](Self::remove), or else when dropped.
pub struct TestDatabase {
    database_url: String,
    name: String,
    url: String,
    pool: PgPool,
    /// The pools [`connect`](Self::connect) handed out, closed by
    /// [`remove`](Self::remove) before the schema goes.
    handed_out: Mutex<Vec<PgPool>>,
    removed: bool,
}

impl TestDatabase {
    /// A new, empty schema: nothing has been migrated into it.
    pub async fn create() -> Result<Self, Box<dyn Error>> {
        let database_url = DATABASE_URL.get_or_try_init(database_url).await?.clone();
        let name = schema_name(SystemTime::now());
        let admin = admin(&database_url).await?;
        // A schema name cannot be a bind parameter; this one is made of a
        // fixed prefix, digits and hex, so nothing in it was shaped by input.
        admin
            .execute(AssertSqlSafe(format!("CREATE SCHEMA {name}")))
            .await?;
        admin.close().await;
        let mut url = reqwest::Url::parse(&database_url)?;
        url.query_pairs_mut()
            .append_pair("options", &format!("-c search_path={name}"));
        let url = url.to_string();
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        Ok(Self {
            database_url,
            name,
            url,
            pool,
            handed_out: Mutex::new(Vec::new()),
            removed: false,
        })
    }

    /// The URL to hand the application as `SHUTTLEPUB_DATABASE_URL`: the
    /// database every test shares, with this test's schema as the search
    /// path.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The name of this test's schema.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The database every test shares, with no test's schema as the search
    /// path.
    pub fn server_url(&self) -> &str {
        &self.database_url
    }

    /// Connects the application to this test's schema the way `main` does,
    /// which also migrates it.
    pub async fn connect(&self) -> Result<PgPool, Box<dyn Error>> {
        let pool = server::database::connect(&self.url)
            .await
            .map_err(|error| format!("{error:?}"))?;
        // A push cannot leave the list half changed, so a panic elsewhere
        // while it was locked leaves nothing to distrust in it.
        self.handed_out
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(pool.clone());
        Ok(pool)
    }

    /// The event-sourcing system over this test's schema, built the way
    /// `main` builds it but with [`TEST_IDLE_TIMEOUT`], for a test that
    /// starts no Accept delivery.
    pub async fn event_source_system(
        &self,
    ) -> Result<EventSourceSystem<PostgresStore>, Box<dyn Error>> {
        let pool = self.connect().await?;
        Ok(
            server::database::event_source_system(pool, TEST_IDLE_TIMEOUT)
                .await
                .map_err(|error| format!("{error:?}"))?,
        )
    }

    /// How many events of `family` the journal holds. The journal table is
    /// the one nitinol-sqlx's migrations create.
    pub async fn recorded(&self, family: &str) -> Result<i64, Box<dyn Error>> {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM nitinol_journal WHERE event_type LIKE $1")
                .bind(format!("{family}.%"))
                .fetch_one(&self.pool)
                .await?;
        Ok(count)
    }

    pub async fn wait_for_recorded(&self, family: &str, count: i64) -> Result<(), Box<dyn Error>> {
        eventually(
            &format!("{count} {family} events in PostgreSQL"),
            REACTION_DEADLINE,
            async || Ok(self.recorded(family).await? == count),
        )
        .await
    }

    /// Waits until a consumer's offset has been carried past the last event
    /// of `family`: from then on, a restart resumes after every one of them.
    pub async fn wait_for_offset_past(&self, family: &str) -> Result<(), Box<dyn Error>> {
        eventually(
            &format!("an offset past the last {family} event"),
            REACTION_DEADLINE,
            async || {
                let caught_up: Option<bool> = sqlx::query_scalar(
                    "SELECT (SELECT max(sequence) FROM nitinol_offset) >= \
                     (SELECT max(global_sequence) FROM nitinol_journal WHERE event_type LIKE $1)",
                )
                .bind(format!("{family}.%"))
                .fetch_one(&self.pool)
                .await?;
                Ok(caught_up == Some(true))
            },
        )
        .await
    }

    /// Removes the schema, and everything the application made in it, after
    /// closing every pool [`connect`](Self::connect) handed out and the one
    /// this keeps.
    ///
    /// Call it once the application on this schema has stopped: closing a
    /// pool waits for the connections in use to be given back, and an
    /// application still running may take them again. When the removal
    /// fails, dropping what is left tries again.
    pub async fn remove(mut self) -> Result<(), Box<dyn Error>> {
        let handed_out = std::mem::take(
            self.handed_out
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for pool in handed_out {
            pool.close().await;
        }
        self.pool.close().await;
        drop_schema(&self.database_url, &self.name).await?;
        self.removed = true;
        Ok(())
    }
}

impl Drop for TestDatabase {
    /// Removes the schema when [`remove`](TestDatabase::remove) has not, even
    /// while the application still holds connections to it, and waits up to
    /// [`DROP_WAIT`] for the server to finish. The test's own runtime may be
    /// the one this runs on and cannot be blocked on, so the removal runs on a
    /// runtime of its own on another thread.
    fn drop(&mut self) {
        if self.removed {
            return;
        }
        let database_url = self.database_url.clone();
        let name = self.name.clone();
        let (sender, removed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcome = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
                .and_then(|runtime| {
                    runtime
                        .block_on(drop_schema(&database_url, &name))
                        .map_err(|error| error.to_string())
                });
            // The test may have stopped waiting; its outcome is then reported
            // by no one, as the statement is already with the server.
            let _ = sender.send(outcome);
        });
        match removed.recv_timeout(DROP_WAIT) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("removing the test schema {} failed: {error}", self.name),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => eprintln!(
                "removing the test schema {} is still waiting for the server after {DROP_WAIT:?}",
                self.name
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                eprintln!("removing the test schema {} panicked", self.name);
            }
        }
    }
}

/// The name of a test schema made at `created_at`. It carries the time, so
/// any later run can tell how old a schema left behind is.
#[allow(
    clippy::expect_used,
    reason = "a test machine's clock reads after 1970"
)]
pub fn schema_name(created_at: SystemTime) -> String {
    let seconds = created_at
        .duration_since(UNIX_EPOCH)
        .expect("the clock reads after 1970")
        .as_secs();
    format!("{SCHEMA_PREFIX}{seconds}_{}", uuid::Uuid::new_v4().simple())
}

/// When the test schema `name` was made, if it is named as [`schema_name`]
/// names one. A name of any other shape is not one this module made, so it is
/// never taken for stale.
fn created_at(name: &str) -> Option<SystemTime> {
    let (seconds, id) = name.strip_prefix(SCHEMA_PREFIX)?.split_once('_')?;
    let well_formed = !seconds.is_empty()
        && seconds.bytes().all(|byte| byte.is_ascii_digit())
        && id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !well_formed {
        return None;
    }
    Some(UNIX_EPOCH + Duration::from_secs(seconds.parse().ok()?))
}

fn is_stale(name: &str, now: SystemTime) -> bool {
    created_at(name)
        .and_then(|created| now.duration_since(created).ok())
        .is_some_and(|age| age > STALE_AFTER)
}

/// Removes the test schemas in the database `database_url` names that were
/// made more than an hour before `now`. A schema whose removal fails, as one
/// another process removes at the same time may, is reported and passed over.
pub async fn drop_stale_schemas(database_url: &str, now: SystemTime) -> Result<(), Box<dyn Error>> {
    let admin = admin(database_url).await?;
    let names: Vec<String> = sqlx::query_scalar("SELECT nspname::text FROM pg_namespace")
        .fetch_all(&admin)
        .await?;
    for name in names.into_iter().filter(|name| is_stale(name, now)) {
        // `is_stale` holds only for names of digits and hex after a fixed
        // prefix, so nothing in this one was shaped by input.
        if let Err(error) = admin
            .execute(AssertSqlSafe(format!(
                "DROP SCHEMA IF EXISTS {name} CASCADE"
            )))
            .await
        {
            eprintln!("removing the stale test schema {name} failed: {error}");
        }
    }
    admin.close().await;
    Ok(())
}

async fn drop_schema(database_url: &str, name: &str) -> Result<(), sqlx::Error> {
    let admin = admin(database_url).await?;
    // Made by `schema_name`: a fixed prefix, digits and hex.
    admin
        .execute(AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {name} CASCADE"
        )))
        .await?;
    admin.close().await;
    Ok(())
}

async fn admin(database_url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(1)
        .connect(database_url)
        .await
}

/// The database named by `SHUTTLEPUB_TEST_DATABASE_URL`, or else the shared
/// container's, with the schemas runs left behind in it removed.
async fn database_url() -> Result<String, Box<dyn Error>> {
    let url = match std::env::var(TEST_DATABASE_URL) {
        Ok(url) => url,
        Err(_) => shared_container().await.map_err(|error| {
            format!(
                "{TEST_DATABASE_URL} is not set and the PostgreSQL container {CONTAINER_NAME} \
                 could not be used: {error}"
            )
        })?,
    };
    if let Err(error) = drop_stale_schemas(&url, SystemTime::now()).await {
        eprintln!("removing the stale test schemas failed: {error}");
    }
    Ok(url)
}
