//! What survives in PostgreSQL once the Accept delivery has stopped on the
//! system's idle timeout and been brought back: the position it saved, so that
//! a restart sends no Accept again.
//!
//! How the aggregates and the Accept delivery stop on their idle timeout and
//! come back as they were is checked on nitinol's in-memory store, on paused
//! time, by the application's tests. What is left here needs PostgreSQL, so it
//! runs on real time: the application is assembled in-process the way `main`
//! assembles it, over PostgreSQL, but on a system whose idle timeout is
//! `support::postgres::TEST_IDLE_TIMEOUT` rather than `main`'s. The test goes
//! on by watching state rather than by waiting a set time: the Accept delivery
//! has stopped once its handle reports no projector running.

mod support;

use std::{error::Error, sync::LazyLock};

use application::eventsource::DependOnEventSourceSystem;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use nitinol::eventsource::Shutdown;
use server::{
    app::{AppModule, Handler},
    database::PoolTransactions,
    delivery::{self, AcceptDeliveryHandle},
};
use support::{
    activity::{LOCAL_ACTOR, follow},
    clock::{FixedClock, test_now},
    peer::{Peer, valid_peer},
    postgres::{TEST_IDLE_TIMEOUT, TestDatabase},
    signing::{InboxRequest, signed},
    wait::{REACTION_DEADLINE, eventually},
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
/// every one of `peers`, with the test idle timeout and a clock fixed at
/// [`test_now`], and starts the Accept delivery.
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
    let app = AppModule::new(
        Handler::with_clock(config, key, system, FixedClock(test_now()))
            .map_err(|error| format!("{error:?}"))?,
    );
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

async fn send(
    running: &Running,
    peer: &Peer,
    activity: &serde_json::Value,
) -> Result<StatusCode, Box<dyn Error>> {
    post_inbox(&running.router, signed(peer, activity).await?).await
}

/// Waits until no projector runs for the Accept delivery. Asking the handle
/// does not reach the projector, so polling it keeps nothing alive.
async fn wait_until_delivery_stopped(running: &Running) -> TestResult {
    eventually(
        "the Accept delivery stopping on its idle timeout",
        REACTION_DEADLINE,
        async || Ok(!running.delivery.is_active().await),
    )
    .await
}

/// Has `peer`'s Follow accepted and its Accept delivered and recorded, so
/// that nothing is left for the reaction to do for it.
async fn federate(
    running: &Running,
    database: &TestDatabase,
    peer: &Peer,
    producers: i64,
) -> TestResult {
    assert_eq!(
        send(running, peer, &follow(peer, 1)).await?,
        StatusCode::ACCEPTED,
        "Follow precondition"
    );
    peer.wait_for_deliveries(1).await?;
    database.wait_for_recorded(PRODUCER, producers).await
}

#[tokio::test]
async fn restart_after_the_revived_delivery_sends_no_accept_again() -> TestResult {
    // Given an Accept delivery that stopped on its idle timeout after
    // answering a first service, was brought back by a second service's
    // Follow, whose Accept it delivered, and carried its position past every
    // federation event; and the application stopped.
    let database = TestDatabase::create().await?;
    let first = valid_peer().await?;
    let second = valid_peer().await?;
    let third = valid_peer().await?;
    let running = start(&database, &[&first, &second, &third]).await?;
    federate(&running, &database, &first, 2).await?;
    wait_until_delivery_stopped(&running).await?;
    federate(&running, &database, &second, 4).await?;
    database.wait_for_offset_past(PRODUCER).await?;
    let Running {
        app: stopped_app,
        delivery: stopped_delivery,
        ..
    } = running;
    stopped_delivery.stop().await;

    // When the application starts again on the same database and a third
    // service's Follow is answered.
    let restarted = start(&database, &[&first, &second, &third]).await?;
    assert_eq!(
        send(&restarted, &third, &follow(&third, 1)).await?,
        StatusCode::ACCEPTED
    );
    third.wait_for_deliveries(1).await?;
    database.wait_for_recorded(PRODUCER, 6).await?;

    // Then the services answered before the restart still hold one Accept each.
    assert_eq!(first.deliveries()?.len(), 1);
    assert_eq!(second.deliveries()?.len(), 1);
    stopped_app.event_source_system().shutdown().await;
    restarted.stop().await;
    database.remove().await
}
