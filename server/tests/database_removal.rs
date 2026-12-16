//! How long a test that ran the application and its Accept delivery takes to
//! remove its database once it is over.
//!
//! The server waits for a checkpoint of the whole cluster for every
//! `DROP DATABASE`, so the time this test sees depends on what the other
//! tests of a run write at the same moment. The shared container runs with
//! settings that keep that checkpoint short (`SERVER_ARGS` in
//! `support/postgres.rs`), so the bound holds beside the other binaries too.

mod support;

use std::{
    error::Error,
    sync::LazyLock,
    time::{Duration, Instant},
};

use application::eventsource::DependOnEventSourceSystem;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use nitinol::{
    eventsource::Shutdown,
    sqlx::sqlx::{self, postgres::PgPoolOptions},
};
use server::{
    app::{AppModule, Handler},
    database::PoolTransactions,
    delivery::{self, AcceptDeliveryHandle},
};
use support::{
    activity::{LOCAL_ACTOR, follow},
    peer::{Peer, valid_peer},
    postgres::{TEST_IDLE_TIMEOUT, TestDatabase},
    signing::{InboxRequest, signed},
};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn Error>>;

const ACTOR_ENV: &str = "SHUTTLEPUB_ACTOR";
const ORIGINS_ENV: &str = "SHUTTLEPUB_REMOTE_ORIGINS";

/// Event family of the producer aggregate, as the event type a journal row
/// carries starts with it.
const PRODUCER: &str = "shuttlepub.producer.v1";

static LOCAL_KEY: LazyLock<Result<driver::keys::DevelopmentKey, String>> = LazyLock::new(|| {
    driver::keys::DevelopmentKey::generate().map_err(|error| format!("{error:?}"))
});

/// One run of the application on a database: what `main` builds between
/// connecting and serving.
struct Running {
    router: Router,
    app: AppModule,
    delivery: AcceptDeliveryHandle,
}

/// Assembles the application on `database` the way `main` does, allowing
/// every one of `peers`, and starts the Accept delivery.
async fn start(database: &TestDatabase, peers: &[&Peer]) -> Result<Running, Box<dyn Error>> {
    let origins = peers
        .iter()
        .map(|peer| peer.origin.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let vars = [(ACTOR_ENV, LOCAL_ACTOR), (ORIGINS_ENV, origins.as_str())];
    let config = driver::config::Config::from_lookup(|name: &str| {
        vars.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_owned())
    })
    .map_err(|error| format!("{error:?}"))?;
    let key = LOCAL_KEY.as_ref().map_err(Clone::clone)?.clone();
    let pool = database.connect().await?;
    let system = server::database::event_source_system(pool.clone(), TEST_IDLE_TIMEOUT)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let app =
        AppModule::new(Handler::new(config, key, system).map_err(|error| format!("{error:?}"))?);
    let delivery = delivery::spawn_accept_delivery(&app, PoolTransactions::new(pool)).await;
    Ok(Running {
        router: server::router(app.clone()),
        app,
        delivery,
    })
}

impl Running {
    /// Stops the run in the order `server::serve` does: the Accept delivery,
    /// then the system.
    async fn stop(self) {
        self.delivery.stop().await;
        self.app.event_source_system().shutdown().await;
    }
}

async fn post_inbox(app: &Router, request: InboxRequest) -> Result<StatusCode, Box<dyn Error>> {
    let mut http = Request::post("/inbox").body(Body::from(request.body))?;
    *http.headers_mut() = request.headers;
    Ok(app.clone().oneshot(http).await?.status())
}

/// Whether the server `server_url` names has a database named `name`.
async fn database_exists(server_url: &str, name: &str) -> Result<bool, Box<dyn Error>> {
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(server_url)
        .await?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(name)
            .fetch_one(&admin)
            .await?;
    admin.close().await;
    Ok(exists)
}

#[tokio::test]
async fn closing_an_application_whose_accept_delivery_ran_removes_its_database_within_a_second()
-> TestResult {
    // Given an application whose Accept delivery has delivered an Accept and
    // recorded its outcome, so the delivery and the system have both used
    // connections to the test's database.
    let database = TestDatabase::create().await?;
    let peer = valid_peer().await?;
    let running = start(&database, &[&peer]).await?;
    let status = post_inbox(&running.router, signed(&peer, &follow(&peer, 1)).await?).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "Follow precondition");
    peer.wait_for_deliveries(1).await?;
    database.wait_for_recorded(PRODUCER, 2).await?;
    let server_url = database.server_url().to_owned();
    let name = database.name().to_owned();

    // When the test stops the application and removes its database.
    let started = Instant::now();
    running.stop().await;
    database.remove().await?;
    let took = started.elapsed();

    // Then the database is already gone, and closing took under a second.
    assert!(
        !database_exists(&server_url, &name).await?,
        "the database {name} outlived closing the application"
    );
    assert!(
        took < Duration::from_secs(1),
        "closing the application took {took:?}"
    );
    Ok(())
}
