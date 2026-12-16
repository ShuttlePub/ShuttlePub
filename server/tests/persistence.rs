//! `POST /inbox` through the `shuttlepub-server` binary down to the events in
//! PostgreSQL, and what survives a restart on the same database.
//!
//! The binary is started exactly as an operator starts it, so these tests
//! cover the PostgreSQL store, its migration and the Accept delivery's saved
//! position together. Events are counted in the journal table nitinol-sqlx's
//! migrations create. The binary is given nothing but its test's database URL,
//! so where it writes is decided by that URL alone.

mod support;

use std::{error::Error, time::SystemTime};

use nitinol::sqlx::sqlx::{self, AssertSqlSafe, PgPool, postgres::PgPoolOptions};
use reqwest::StatusCode;
use serde_json::Value;
use support::{
    activity::{LOCAL_ACTOR, create, follow, note},
    binary::{ACTOR, BIND, DATABASE_URL, REMOTE_ORIGINS, ServerProcess},
    peer::{Peer, valid_peer},
    postgres::TestDatabase,
    signing::{Signing, sign},
};

type TestResult = Result<(), Box<dyn Error>>;

const PRODUCER: &str = "shuttlepub.producer.v1";
const NOTE: &str = "shuttlepub.note.v1";

/// Sends `activity`, signed by `peer`, to the binary's inbox. The request
/// keeps the `Host` it was signed for rather than the loopback address, and
/// is dated with the system's time, which the binary's clock reads.
async fn post_inbox(
    server: &ServerProcess,
    peer: &Peer,
    activity: &Value,
) -> Result<StatusCode, Box<dyn Error>> {
    let signing = Signing::for_peer(peer).dated(SystemTime::now());
    let request = sign(serde_json::to_vec(activity)?, &signing).await?;
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .post(format!("http://{}/inbox", server.address()))
        .headers(request.headers)
        .body(request.body)
        .send()
        .await?;
    Ok(response.status())
}

/// A connection to the database the test schemas are made in, whose search
/// path points at no test's schema.
async fn admin(database: &TestDatabase) -> Result<PgPool, Box<dyn Error>> {
    Ok(PgPoolOptions::new()
        .max_connections(1)
        .connect(database.server_url())
        .await?)
}

/// How many of this service's events the journal in `schema` holds, read by
/// naming the schema; `None` when the schema has no journal.
async fn events_in_schema(admin: &PgPool, schema: &str) -> Result<Option<i64>, Box<dyn Error>> {
    let journal = format!("{schema}.nitinol_journal");
    let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(&journal)
        .fetch_one(admin)
        .await?;
    if !exists {
        return Ok(None);
    }
    // A schema name cannot be a bind parameter; a test schema's name is made
    // of a fixed prefix, digits and hex, so nothing in it was shaped by input.
    let count: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM {journal} WHERE event_type LIKE 'shuttlepub.%'"
    )))
    .fetch_one(admin)
    .await?;
    Ok(Some(count))
}

/// How many tables `schema` holds.
async fn tables_in_schema(admin: &PgPool, schema: &str) -> Result<i64, Box<dyn Error>> {
    Ok(
        sqlx::query_scalar(
            "SELECT count(*) FROM information_schema.tables WHERE table_schema = $1",
        )
        .bind(schema)
        .fetch_one(admin)
        .await?,
    )
}

async fn start(database: &TestDatabase, peers: &[&Peer]) -> Result<ServerProcess, Box<dyn Error>> {
    let origins = peers
        .iter()
        .map(|peer| peer.origin.as_str())
        .collect::<Vec<_>>()
        .join(",");
    ServerProcess::start(&[
        (BIND, "127.0.0.1:0"),
        (ACTOR, LOCAL_ACTOR),
        (REMOTE_ORIGINS, origins.as_str()),
        (DATABASE_URL, database.url()),
    ])
    .await
}

#[tokio::test]
async fn follow_reaches_postgres_as_federation_and_delivered_accept() -> TestResult {
    // Given the binary on an empty database and a remote service it allows.
    let database = TestDatabase::create().await?;
    let peer = valid_peer().await?;
    let server = start(&database, &[&peer]).await?;

    // When the service posts a correctly signed Follow.
    let status = post_inbox(&server, &peer, &follow(&peer, 1)).await?;

    // Then the Accept reaches it and PostgreSQL holds the federation and the
    // delivered Accept.
    assert_eq!(status, StatusCode::ACCEPTED);
    peer.wait_for_deliveries(1).await?;
    database.wait_for_recorded(PRODUCER, 2).await?;
    assert_eq!(peer.deliveries()?.len(), 1);
    drop(server);
    database.remove().await
}

#[tokio::test]
async fn public_note_reaches_postgres_once() -> TestResult {
    // Given the binary and a service whose federation it accepted.
    let database = TestDatabase::create().await?;
    let peer = valid_peer().await?;
    let server = start(&database, &[&peer]).await?;
    assert_eq!(
        post_inbox(&server, &peer, &follow(&peer, 1)).await?,
        StatusCode::ACCEPTED
    );

    // When the service posts a public Create.
    let status = post_inbox(&server, &peer, &create(&peer, 1, &note(&peer, 1))).await?;

    // Then PostgreSQL holds one "note received" event.
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(database.recorded(NOTE).await?, 1);
    drop(server);
    database.remove().await
}

#[tokio::test]
async fn restart_on_the_same_database_keeps_federation_notes_and_sent_accepts() -> TestResult {
    // Given a service whose federation was accepted and answered, and one of
    // whose Notes was recorded, before the binary stopped; and, alongside,
    // another test's schema in the same database.
    let database = TestDatabase::create().await?;
    let bystander = TestDatabase::create().await?;
    let peer = valid_peer().await?;
    let other = valid_peer().await?;
    let before = start(&database, &[&peer, &other]).await?;
    assert_eq!(
        post_inbox(&before, &peer, &follow(&peer, 1)).await?,
        StatusCode::ACCEPTED
    );
    peer.wait_for_deliveries(1).await?;
    database.wait_for_recorded(PRODUCER, 2).await?;
    let first_note = create(&peer, 1, &note(&peer, 1));
    assert_eq!(
        post_inbox(&before, &peer, &first_note).await?,
        StatusCode::ACCEPTED
    );
    assert_eq!(database.recorded(NOTE).await?, 1);
    database.wait_for_offset_past(PRODUCER).await?;
    before.stop().await?;

    // When the binary starts again on the same database.
    let after = start(&database, &[&peer, &other]).await?;

    // Then the service is still accepted: a new public Note is recorded.
    assert_eq!(
        post_inbox(&after, &peer, &create(&peer, 2, &note(&peer, 2))).await?,
        StatusCode::ACCEPTED
    );
    assert_eq!(database.recorded(NOTE).await?, 2);

    // And the Note recorded before the restart is still known.
    assert_eq!(
        post_inbox(&after, &peer, &first_note).await?,
        StatusCode::ACCEPTED
    );
    assert_eq!(database.recorded(NOTE).await?, 2);

    // And restarting sent no Accept again: once the delivery has answered a
    // Follow recorded after the restart, the first service still holds one.
    assert_eq!(
        post_inbox(&after, &other, &follow(&other, 1)).await?,
        StatusCode::ACCEPTED
    );
    other.wait_for_deliveries(1).await?;
    database.wait_for_recorded(PRODUCER, 4).await?;
    assert_eq!(peer.deliveries()?.len(), 1);
    drop(after);

    // And every event both runs of the binary recorded is in this test's
    // schema, while the other test's schema holds nothing.
    let admin = admin(&database).await?;
    assert_eq!(
        events_in_schema(&admin, database.name()).await?,
        Some(6),
        "the binary's events are not all in its test's schema"
    );
    assert_eq!(
        tables_in_schema(&admin, bystander.name()).await?,
        0,
        "the binary wrote into another test's schema"
    );
    admin.close().await;
    bystander.remove().await?;
    database.remove().await
}
