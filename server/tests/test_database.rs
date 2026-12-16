//! The schemas `support::postgres` makes for the tests, all in one database
//! on the test server: a test's application works in its own schema, named
//! by nothing but the URL it is given; tests do not see each other's events;
//! a test's schema is gone once the test is over; and one a run left behind
//! (a test that was interrupted) is removed by a later run once it is over an
//! hour old, while the schemas of tests still running are left alone.

mod support;

use std::{
    error::Error,
    time::{Duration, SystemTime},
};

use kernel::{
    id::{ActivityId, ActorId},
    note::{Note, NoteEvent, ReceiveNote},
};
use nitinol::{
    contract::{Codec, Event},
    eventsource::Shutdown,
    sqlx::sqlx::{self, AssertSqlSafe, Executor as _, PgPool, postgres::PgPoolOptions},
};
use support::{
    postgres::{TestDatabase, drop_stale_schemas, schema_name},
    wait::{REACTION_DEADLINE, eventually},
};

type TestResult = Result<(), Box<dyn Error>>;

const MINUTE: Duration = Duration::from_secs(60);

/// Event family of the note aggregate, as the event type a journal row
/// carries starts with it.
const NOTE: &str = "shuttlepub.note.v1";

/// A connection to the database the test schemas are made in, whose search
/// path points at no test's schema.
async fn admin(database: &TestDatabase) -> Result<PgPool, Box<dyn Error>> {
    Ok(PgPoolOptions::new()
        .max_connections(1)
        .connect(database.server_url())
        .await?)
}

async fn schema_exists(admin: &PgPool, name: &str) -> Result<bool, Box<dyn Error>> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
            .bind(name)
            .fetch_one(admin)
            .await?,
    )
}

/// A schema named as `support::postgres` names one made at `created_at`.
async fn create_made_at(admin: &PgPool, created_at: SystemTime) -> Result<String, Box<dyn Error>> {
    let name = schema_name(created_at);
    // A schema name cannot be a bind parameter; this one is made of a fixed
    // prefix, digits and hex, so nothing in it was shaped by input.
    admin
        .execute(AssertSqlSafe(format!("CREATE SCHEMA {name}")))
        .await?;
    Ok(name)
}

async fn drop_schema(admin: &PgPool, name: &str) -> TestResult {
    admin
        .execute(AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {name} CASCADE"
        )))
        .await?;
    Ok(())
}

/// Has the application's event-sourcing system on `database` record that the
/// Note `note` arrived, and stops the system.
async fn record_note(database: &TestDatabase, note: &str) -> TestResult {
    let system = database.event_source_system().await?;
    let note = ActivityId::parse(note).map_err(|report| format!("{report:?}"))?;
    let command = ReceiveNote {
        activity: ActivityId::parse(format!("{}/create", note.as_str()))
            .map_err(|report| format!("{report:?}"))?,
        note: note.clone(),
        author: ActorId::parse("https://remote.example/actor")
            .map_err(|report| format!("{report:?}"))?,
        producer: "remote.example".to_owned(),
        received_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_000),
        raw: "{}".to_owned(),
    };
    let outcome = system
        .spawn_aggregate::<Note>(Note::aggregate_id(&note))
        .await
        .ask(command)
        .await
        .map_err(|error| format!("{error:?}"));
    system.shutdown().await;
    Ok(outcome?)
}

/// The Notes the journal the application on `database` reads holds.
async fn notes_seen_by(database: &TestDatabase) -> Result<Vec<String>, Box<dyn Error>> {
    let pool = database.connect().await?;
    let payloads: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT payload FROM nitinol_journal WHERE event_type LIKE $1")
            .bind(format!("{NOTE}.%"))
            .fetch_all(&pool)
            .await?;
    payloads
        .iter()
        .map(|payload| {
            let NoteEvent::Received { note, .. } =
                <<NoteEvent as Event>::Codec as Codec<NoteEvent>>::decode(payload)?;
            Ok(note.as_str().to_owned())
        })
        .collect()
}

#[tokio::test]
async fn application_works_in_the_test_schema_of_the_shared_database() -> TestResult {
    // Given a test's database.
    let database = TestDatabase::create().await?;
    let name = database.name().to_owned();
    let admin = admin(&database).await?;

    // When the application connects to it the way `main` does.
    let pool = database.connect().await?;

    // Then its connections are in the test's schema of the database every
    // test shares, where its migrations made the journal.
    let database_of_the_application: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await?;
    let shared_database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&admin)
        .await?;
    let schema_of_the_application: Option<String> = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&pool)
        .await?;
    let journal_in_the_schema: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(format!("{name}.nitinol_journal"))
        .fetch_one(&admin)
        .await?;
    admin.close().await;
    database.remove().await?;
    assert_eq!(database_of_the_application, shared_database);
    assert_eq!(schema_of_the_application.as_deref(), Some(name.as_str()));
    assert!(
        journal_in_the_schema,
        "the migrations did not run in the schema"
    );
    Ok(())
}

#[tokio::test]
async fn tests_on_the_same_database_see_only_their_own_events() -> TestResult {
    // Given two tests' databases on the same server.
    let first = TestDatabase::create().await?;
    let second = TestDatabase::create().await?;

    // When each records a Note of its own.
    record_note(&first, "https://remote.example/notes/1").await?;
    record_note(&second, "https://remote.example/notes/2").await?;

    // Then each sees its own Note and not the other's.
    let seen_by_first = notes_seen_by(&first).await?;
    let seen_by_second = notes_seen_by(&second).await?;
    let counted_by_first = first.recorded(NOTE).await?;
    let counted_by_second = second.recorded(NOTE).await?;
    first.remove().await?;
    second.remove().await?;
    assert_eq!(seen_by_first, ["https://remote.example/notes/1"]);
    assert_eq!(seen_by_second, ["https://remote.example/notes/2"]);
    assert_eq!((counted_by_first, counted_by_second), (1, 1));
    Ok(())
}

#[tokio::test]
async fn a_test_schema_is_gone_once_the_test_removes_it() -> TestResult {
    // Given a test's database, migrated by the application, which has stopped.
    let database = TestDatabase::create().await?;
    let name = database.name().to_owned();
    let admin = admin(&database).await?;
    database.connect().await?;
    assert!(schema_exists(&admin, &name).await?, "schema precondition");

    // When the test removes it.
    database.remove().await?;

    // Then its schema, and everything the application made in it, is gone.
    let kept = schema_exists(&admin, &name).await?;
    admin.close().await;
    assert!(!kept, "the schema {name} was kept");
    Ok(())
}

#[tokio::test]
async fn a_test_schema_is_gone_once_the_test_drops_it() -> TestResult {
    // Given a test's database, still connected to as the application's
    // connections are when a test ends.
    let database = TestDatabase::create().await?;
    let name = database.name().to_owned();
    let admin = admin(&database).await?;
    let _application = database.connect().await?;
    assert!(schema_exists(&admin, &name).await?, "schema precondition");

    // When the test is done with it without removing it.
    drop(database);

    // Then its schema is removed. Dropping does not hold the test up for the
    // removal, so the schema's absence is awaited rather than read at once.
    eventually(
        &format!("{name} being removed"),
        REACTION_DEADLINE,
        async || Ok(!schema_exists(&admin, &name).await?),
    )
    .await
}

#[tokio::test]
async fn removing_stale_schemas_keeps_those_made_within_the_hour() -> TestResult {
    // Given, in the test database, a schema a test has just made, one made
    // 59 minutes ago and one made 61 minutes ago.
    let current = TestDatabase::create().await?;
    let admin = admin(&current).await?;
    let now = SystemTime::now();
    let young = create_made_at(&admin, now - 59 * MINUTE).await?;
    let stale = create_made_at(&admin, now - 61 * MINUTE).await?;

    // When the stale schemas are removed as of now.
    let removed = drop_stale_schemas(current.server_url(), now).await;

    // Then only the one over an hour old is gone.
    let current_kept = schema_exists(&admin, current.name()).await?;
    let young_kept = schema_exists(&admin, &young).await?;
    let stale_kept = schema_exists(&admin, &stale).await?;
    drop_schema(&admin, &young).await?;
    drop_schema(&admin, &stale).await?;
    admin.close().await;
    removed?;
    assert!(current_kept, "the running test's schema was removed");
    assert!(young_kept, "a schema made 59 minutes ago was removed");
    assert!(!stale_kept, "a schema made 61 minutes ago was kept");
    current.remove().await
}
