//! The PostgreSQL a test points the application at.
//!
//! `SHUTTLEPUB_TEST_DATABASE_URL` names a server to use. Without it, every
//! test process uses the one container named `shuttlepub-test-postgres`,
//! starting it if no process has: test runners such as `cargo nextest` run
//! each test in a process of its own, and one container per process would be
//! one per test. The container is left running for the next run; nothing
//! removes it when the tests are over. When neither is available the test
//! fails: a test that needs a database never passes without one.
//!
//! Each test gets a database of its own on that server, so tests that run in
//! parallel never read each other's events. It is removed when the test drops
//! its [`TestDatabase`]. A test that was interrupted leaves its database
//! behind; the first test of a later process removes the ones made more than
//! an hour ago, which no test still running can own.

use std::{
    error::Error,
    process::{Command, Output},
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

pub const TEST_DATABASE_URL: &str = "SHUTTLEPUB_TEST_DATABASE_URL";

/// The idle timeout of the systems the tests build: short, so a test can see
/// aggregates and projectors stop, and long enough that the dispatches one
/// request makes all reach the same activation.
pub const TEST_IDLE_TIMEOUT: Duration = Duration::from_millis(500);

/// Pinned by digest, so a moving tag cannot change what a green run means.
/// A container of this name running another image is replaced.
const POSTGRES_IMAGE: &str =
    "postgres:17-alpine@sha256:18cfe3ef5e6815560c98237d6216d1e5119702fb0f3894c8785dd58b8bbe5d73";

const CONTAINER_NAME: &str = "shuttlepub-test-postgres";

/// How long a process may take to find the container ready, starting it if
/// need be, before its test fails.
const CONTAINER_DEADLINE: Duration = Duration::from_secs(90);

const CONTAINER_POLL: Duration = Duration::from_millis(250);

const DATABASE_PREFIX: &str = "shuttlepub_test_";

/// How long dropping a [`TestDatabase`] waits for the server to remove it.
const DROP_WAIT: Duration = Duration::from_secs(10);

/// Age past which a test database is one a run left behind.
const STALE_AFTER: Duration = Duration::from_secs(60 * 60);

/// The server this process's tests make their databases on, decided by the
/// first test that needs one.
static SERVER_URL: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();

/// A database of its own for one test, on the server this run reaches;
/// removed from the server when dropped.
pub struct TestDatabase {
    server_url: String,
    name: String,
    url: String,
    pool: PgPool,
}

impl TestDatabase {
    /// A new, empty database: nothing has been migrated into it.
    pub async fn create() -> Result<Self, Box<dyn Error>> {
        let server_url = SERVER_URL.get_or_try_init(server_url).await?.clone();
        let name = database_name(SystemTime::now());
        let admin = admin(&server_url).await?;
        // A database name cannot be a bind parameter; this one is made of a
        // fixed prefix, digits and hex, so nothing in it was shaped by input.
        admin
            .execute(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .await?;
        admin.close().await;
        let mut url = reqwest::Url::parse(&server_url)?;
        url.set_path(&format!("/{name}"));
        let url = url.to_string();
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        Ok(Self {
            server_url,
            name,
            url,
            pool,
        })
    }

    /// The URL to hand the application as `SHUTTLEPUB_DATABASE_URL`.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The server this database is on, connected to its `postgres` database.
    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    /// Connects the application to this database the way `main` does, which
    /// also migrates it.
    pub async fn connect(&self) -> Result<PgPool, Box<dyn Error>> {
        Ok(server::database::connect(&self.url)
            .await
            .map_err(|error| format!("{error:?}"))?)
    }

    /// The event-sourcing system over this database, built the way `main`
    /// builds it but with [`TEST_IDLE_TIMEOUT`], for a test that starts no
    /// Accept delivery.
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
}

impl Drop for TestDatabase {
    /// Removes the database, even while the application still holds
    /// connections to it, and waits up to [`DROP_WAIT`] for the server to
    /// finish. The test's own runtime may be the one this runs on and cannot
    /// be blocked on, so the removal runs on a runtime of its own on another
    /// thread.
    ///
    /// The wait is bounded because the server does not finish a
    /// `DROP DATABASE` while any connection is part way through its
    /// handshake, and one the application opens on the test's runtime
    /// cannot go on while that runtime waits here. Past the bound, the test
    /// goes on with the statement sent; the server finishes it once the
    /// test's runtime has carried on or closed its connections.
    fn drop(&mut self) {
        let server_url = self.server_url.clone();
        let name = self.name.clone();
        let (sender, removed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcome = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
                .and_then(|runtime| {
                    runtime
                        .block_on(drop_database(&server_url, &name))
                        .map_err(|error| error.to_string())
                });
            // The test may have stopped waiting; its outcome is then reported
            // by no one, as the statement is already with the server.
            let _ = sender.send(outcome);
        });
        match removed.recv_timeout(DROP_WAIT) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("removing the test database {} failed: {error}", self.name),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => eprintln!(
                "removing the test database {} is still waiting for the server after {DROP_WAIT:?}",
                self.name
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                eprintln!("removing the test database {} panicked", self.name);
            }
        }
    }
}

/// The name of a test database made at `created_at`. It carries the time, so
/// any later run can tell how old a database left behind is.
#[allow(
    clippy::expect_used,
    reason = "a test machine's clock reads after 1970"
)]
pub fn database_name(created_at: SystemTime) -> String {
    let seconds = created_at
        .duration_since(UNIX_EPOCH)
        .expect("the clock reads after 1970")
        .as_secs();
    format!(
        "{DATABASE_PREFIX}{seconds}_{}",
        uuid::Uuid::new_v4().simple()
    )
}

/// When the test database `name` was made, if it is named as
/// [`database_name`] names one. A name of any other shape is not one this
/// module made, so it is never taken for stale.
fn created_at(name: &str) -> Option<SystemTime> {
    let (seconds, id) = name.strip_prefix(DATABASE_PREFIX)?.split_once('_')?;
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

/// Removes the test databases on the server `server_url` names that were
/// made more than an hour before `now`. A database another process removes
/// first is reported and passed over.
pub async fn drop_stale_databases(server_url: &str, now: SystemTime) -> Result<(), Box<dyn Error>> {
    let admin = admin(server_url).await?;
    let names: Vec<String> = sqlx::query_scalar("SELECT datname FROM pg_database")
        .fetch_all(&admin)
        .await?;
    for name in names.into_iter().filter(|name| is_stale(name, now)) {
        // `is_stale` holds only for names of digits and hex after a fixed
        // prefix, so nothing in this one was shaped by input.
        if let Err(error) = admin
            .execute(AssertSqlSafe(format!(
                "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
            )))
            .await
        {
            eprintln!("removing the stale test database {name} failed: {error}");
        }
    }
    admin.close().await;
    Ok(())
}

async fn drop_database(server_url: &str, name: &str) -> Result<(), sqlx::Error> {
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(server_url)
        .await?;
    // Made by `database_name`: a fixed prefix, digits and hex.
    admin
        .execute(AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
        )))
        .await?;
    admin.close().await;
    Ok(())
}

async fn admin(server_url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(1)
        .connect(server_url)
        .await
}

/// The server named by `SHUTTLEPUB_TEST_DATABASE_URL`, or else the shared
/// container's, with the databases runs left behind on it removed.
async fn server_url() -> Result<String, Box<dyn Error>> {
    let url = match std::env::var(TEST_DATABASE_URL) {
        Ok(url) => url,
        Err(_) => shared_container().await.map_err(|error| {
            format!(
                "{TEST_DATABASE_URL} is not set and the PostgreSQL container {CONTAINER_NAME} \
                 could not be used: {error}"
            )
        })?,
    };
    if let Err(error) = drop_stale_databases(&url, SystemTime::now()).await {
        eprintln!("removing the stale test databases failed: {error}");
    }
    Ok(url)
}

// ------------------------------------------------------ shared container ----

/// The container `CONTAINER_NAME` as Docker reports it.
struct Container {
    id: String,
    status: String,
    image: String,
    /// `None` for a container run without a health check.
    health: Option<String>,
}

/// The URL of the server in the container `CONTAINER_NAME`, once it is ready.
///
/// A container that runs the pinned image is used as it is, and one of it
/// that was created but not started is started. Any other one — stopped, of
/// another image, unhealthy, without a health check, or failing to start — is
/// removed by its id and the container started anew. Processes that race to
/// start it all try; Docker lets one have the name, and the others wait for
/// that one to be ready. A container is only ever removed by the id it was
/// seen with, so a process never removes the one another process has just
/// started under the same name.
async fn shared_container() -> Result<String, Box<dyn Error>> {
    let deadline = tokio::time::Instant::now() + CONTAINER_DEADLINE;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("it was not ready within {CONTAINER_DEADLINE:?}").into());
        }
        let Some(container) = inspect().await? else {
            run().await?;
            continue;
        };
        // Another process is removing it; the name is free once that is done.
        if container.status == "removing" {
            tokio::time::sleep(CONTAINER_POLL).await;
            continue;
        }
        if container.image != POSTGRES_IMAGE {
            remove(&container.id).await?;
            continue;
        }
        match (container.status.as_str(), container.health.as_deref()) {
            ("running", Some("healthy")) => return url_of(&container.id).await,
            ("running", Some("starting")) => {}
            // `docker run` creates the container and then starts it, so this
            // may be one another process is starting, which `docker start`
            // waits for. Docker reports no health before the start.
            ("created", _) => {
                if !start(&container.id).await? {
                    remove(&container.id).await?;
                }
                continue;
            }
            _ => {
                remove(&container.id).await?;
                continue;
            }
        }
        tokio::time::sleep(CONTAINER_POLL).await;
    }
}

/// Runs `docker` with `args` off the async runtime.
async fn docker(args: Vec<String>) -> Result<Output, Box<dyn Error>> {
    let output = tokio::task::spawn_blocking(move || Command::new("docker").args(&args).output())
        .await?
        .map_err(|error| format!("docker could not be run: {error}"))?;
    Ok(output)
}

fn failure(what: &str, output: &Output) -> Box<dyn Error> {
    format!(
        "{what} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
    .into()
}

async fn inspect() -> Result<Option<Container>, Box<dyn Error>> {
    let output = docker(vec![
        "inspect".into(),
        "--type".into(),
        "container".into(),
        CONTAINER_NAME.into(),
    ])
    .await?;
    if !output.status.success() {
        if String::from_utf8_lossy(&output.stderr).contains("No such container") {
            return Ok(None);
        }
        return Err(failure("docker inspect", &output));
    }
    let inspected: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let container = &inspected[0];
    let field = |pointer: &str| {
        container
            .pointer(pointer)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    Ok(Some(Container {
        id: field("/Id").ok_or("docker inspect reported no container id")?,
        status: field("/State/Status").ok_or("docker inspect reported no container status")?,
        image: field("/Config/Image").ok_or("docker inspect reported no container image")?,
        health: field("/State/Health/Status"),
    }))
}

/// Starts the container. Losing the name to another process that started it
/// first is not a failure: that process's container is the one to use.
async fn run() -> Result<(), Box<dyn Error>> {
    let args = [
        "run",
        "--detach",
        "--name",
        CONTAINER_NAME,
        "--env",
        "POSTGRES_USER=postgres",
        "--env",
        "POSTGRES_PASSWORD=postgres",
        "--env",
        "POSTGRES_DB=postgres",
        "--publish",
        "127.0.0.1::5432",
        // The official image first runs a temporary server on a unix socket
        // only; TCP readiness is what tells the real server apart.
        "--health-cmd",
        "pg_isready -h localhost -p 5432 -U postgres",
        "--health-interval",
        "250ms",
        "--health-timeout",
        "5s",
        "--health-retries",
        "240",
        POSTGRES_IMAGE,
    ];
    let output = docker(args.map(str::to_owned).to_vec()).await?;
    if output.status.success() || String::from_utf8_lossy(&output.stderr).contains("Conflict") {
        return Ok(());
    }
    Err(failure("docker run", &output))
}

/// Starts the container `id` if it is not running; whether it runs now.
async fn start(id: &str) -> Result<bool, Box<dyn Error>> {
    let output = docker(vec!["start".into(), id.into()]).await?;
    if !output.status.success() {
        eprintln!("{}", failure("docker start", &output));
    }
    Ok(output.status.success())
}

/// Removes the container `id`; one already gone, or that another process is
/// removing, counts as removed: either way the name is about to be free, and
/// the caller looks at the container again.
async fn remove(id: &str) -> Result<(), Box<dyn Error>> {
    let output = docker(vec![
        "rm".into(),
        "--force".into(),
        "--volumes".into(),
        id.into(),
    ])
    .await?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success()
        || stderr.contains("No such container")
        || stderr.contains("is already in progress")
    {
        return Ok(());
    }
    Err(failure("docker rm", &output))
}

async fn url_of(id: &str) -> Result<String, Box<dyn Error>> {
    let output = docker(vec!["port".into(), id.into(), "5432/tcp".into()]).await?;
    if !output.status.success() {
        return Err(failure("docker port", &output));
    }
    let published = String::from_utf8(output.stdout)?;
    let address = published
        .lines()
        .next()
        .ok_or("the container publishes no port for 5432")?;
    Ok(format!("postgres://postgres:postgres@{address}/postgres"))
}
