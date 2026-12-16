//! What the application does once its aggregates and the Accept delivery have
//! stopped on the system's idle timeout: the next command or event brings
//! them back as they were.
//!
//! The application is assembled in-process the way `main` assembles it, over
//! PostgreSQL, but on a system whose idle timeout is
//! `support::postgres::TEST_IDLE_TIMEOUT` rather than `main`'s. Every test
//! sees the stop happen before going on: an aggregate has stopped once a
//! dispatch to it reaches no activation, the Accept delivery once its handle
//! reports no projector running.
//!
//! Test names carry the issue's check numbers `i01_`..`i05_`.

mod support;

use std::{error::Error, sync::LazyLock, time::SystemTime};

use application::eventsource::DependOnEventSourceSystem;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use kernel::{
    id::{ActivityId, ActorId},
    note::{Note, ReceiveNote},
    producer::{IsAccepted, Producer},
};
use nitinol::eventsource::{AskError, ExecError, Shutdown};
use server::{
    app::{AppModule, Handler},
    database::PoolTransactions,
    delivery::{self, AcceptDeliveryHandle},
};
use support::{
    activity::{LOCAL_ACTOR, create, follow, note},
    peer::{Peer, valid_peer},
    postgres::{TEST_IDLE_TIMEOUT, TestDatabase},
    signing::{InboxRequest, signed},
    wait::{REACTION_DEADLINE, eventually},
};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn Error>>;

const ACTOR_ENV: &str = "SHUTTLEPUB_ACTOR";
const ORIGINS_ENV: &str = "SHUTTLEPUB_REMOTE_ORIGINS";

/// Event families of the two aggregates, as the event type a journal row
/// carries starts with them.
const PRODUCER: &str = "shuttlepub.producer.v1";
const NOTE: &str = "shuttlepub.note.v1";

static LOCAL_KEY: LazyLock<Result<driver::keys::DevelopmentKey, String>> = LazyLock::new(|| {
    driver::keys::DevelopmentKey::generate().map_err(|error| format!("{error:?}"))
});

// ------------------------------------------------------- local application ----

/// One run of the application on a database: what `main` builds between
/// connecting and serving.
struct Running {
    router: Router,
    app: AppModule,
    delivery: AcceptDeliveryHandle,
}

/// Assembles the application on `database` the way `main` does, allowing
/// every one of `peers`, with the test idle timeout, and starts the Accept
/// delivery.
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

async fn send(
    running: &Running,
    peer: &Peer,
    activity: &serde_json::Value,
) -> Result<StatusCode, Box<dyn Error>> {
    post_inbox(&running.router, signed(peer, activity).await?).await
}

// ------------------------------------------------------- seeing the stops ----

/// Waits until the aggregate `reached` dispatches to has stopped on its idle
/// timeout. `reached` sends it something that changes nothing and answers
/// whether that reached a running activation.
///
/// Every dispatch that reaches the aggregate restarts its idle timer, so
/// probing faster than the timeout would keep it alive; the probes are spaced
/// twice the timeout apart. The probe that sees the stop drops the stopped
/// activation from the system, as any dispatch that fails to reach one does.
async fn wait_until_stopped(
    what: &str,
    mut reached: impl AsyncFnMut() -> Result<bool, Box<dyn Error>>,
) -> TestResult {
    let deadline = tokio::time::Instant::now() + REACTION_DEADLINE;
    loop {
        tokio::time::sleep(TEST_IDLE_TIMEOUT * 2).await;
        if !reached().await? {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{what} did not stop within {REACTION_DEADLINE:?}").into());
        }
    }
}

/// Waits until the producer `peer`'s service is has stopped.
async fn wait_until_producer_stopped(running: &Running, peer: &Peer) -> TestResult {
    let id = Producer::aggregate_id(&ActorId::parse(peer.actor_id()).map_err(debug)?);
    wait_until_stopped(
        &format!("the producer of {}", peer.origin),
        async || match running
            .app
            .event_source_system()
            .aggregate_proxy::<Producer>(id.clone())
            .exec(IsAccepted)
            .await
        {
            Ok(_) => Ok(true),
            Err(ExecError::Send(_)) => Ok(false),
            Err(error) => Err(format!("probing the producer: {error:?}").into()),
        },
    )
    .await
}

/// Waits until the aggregate of the already recorded Note `note` has
/// stopped. The probe receives the Note again, which a Note that has arrived
/// answers without an event.
async fn wait_until_note_stopped(
    running: &Running,
    peer: &Peer,
    note: &serde_json::Value,
) -> TestResult {
    let note_id =
        ActivityId::parse(note["id"].as_str().ok_or("Note without an id")?).map_err(debug)?;
    let probe = ReceiveNote {
        activity: ActivityId::parse(format!("{}/probes/1", peer.origin)).map_err(debug)?,
        note: note_id.clone(),
        author: ActorId::parse(peer.actor_id()).map_err(debug)?,
        producer: peer.authority().to_owned(),
        received_at: SystemTime::now(),
        raw: "{}".to_owned(),
    };
    wait_until_stopped(
        &format!("the Note {}", note_id.as_str()),
        async || match running
            .app
            .event_source_system()
            .aggregate_proxy::<Note>(Note::aggregate_id(&note_id))
            .ask(probe.clone())
            .await
        {
            Ok(()) => Ok(true),
            Err(AskError::Send(_)) => Ok(false),
            Err(error) => Err(format!("probing the Note: {error:?}").into()),
        },
    )
    .await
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

fn debug(error: impl std::fmt::Debug) -> Box<dyn Error> {
    format!("{error:?}").into()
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

// ------------------------------------------------------------------------ I1 ----

#[tokio::test]
async fn i01_note_received_again_after_its_aggregate_stopped_adds_no_event() -> TestResult {
    // Given two recorded Notes of an accepted service, the later one seen to
    // have stopped: the earlier one, idle for longer, has stopped too, and
    // nothing has dispatched to it since.
    let database = TestDatabase::create().await?;
    let peer = valid_peer().await?;
    let running = start(&database, &[&peer]).await?;
    federate(&running, &database, &peer, 2).await?;
    let first = create(&peer, 1, &note(&peer, 1));
    let second_note = note(&peer, 2);
    let second = create(&peer, 2, &second_note);
    assert_eq!(send(&running, &peer, &first).await?, StatusCode::ACCEPTED);
    assert_eq!(send(&running, &peer, &second).await?, StatusCode::ACCEPTED);
    assert_eq!(database.recorded(NOTE).await?, 2, "Notes precondition");
    wait_until_note_stopped(&running, &peer, &second_note).await?;

    // When both Creates arrive again.
    let first_again = send(&running, &peer, &first).await?;
    let second_again = send(&running, &peer, &second).await?;

    // Then each is answered 202, and each Note is still recorded once.
    assert_eq!(first_again, StatusCode::ACCEPTED, "the Note left stopped");
    assert_eq!(second_again, StatusCode::ACCEPTED, "the Note seen stopped");
    assert_eq!(database.recorded(NOTE).await?, 2);
    running.stop().await;
    database.remove().await
}

// ------------------------------------------------------------------------ I2 ----

#[tokio::test]
async fn i02_create_from_a_service_whose_producer_stopped_is_accepted() -> TestResult {
    // Given two services whose federations were accepted and answered, the
    // second one's producer seen to have stopped: the first one's, idle for
    // longer, has stopped too, and nothing has dispatched to it since.
    let database = TestDatabase::create().await?;
    let first = valid_peer().await?;
    let second = valid_peer().await?;
    let running = start(&database, &[&first, &second]).await?;
    federate(&running, &database, &first, 2).await?;
    federate(&running, &database, &second, 4).await?;
    wait_until_producer_stopped(&running, &second).await?;

    // When each service sends a public Create.
    let from_first = send(&running, &first, &create(&first, 1, &note(&first, 1))).await?;
    let recorded_after_first = database.recorded(NOTE).await?;
    let from_second = send(&running, &second, &create(&second, 1, &note(&second, 1))).await?;

    // Then both are accepted and recorded, as from services still accepted.
    assert_eq!(
        from_first,
        StatusCode::ACCEPTED,
        "the producer left stopped"
    );
    assert_eq!(recorded_after_first, 1);
    assert_eq!(
        from_second,
        StatusCode::ACCEPTED,
        "the producer seen stopped"
    );
    assert_eq!(database.recorded(NOTE).await?, 2);
    running.stop().await;
    database.remove().await
}

// ------------------------------------------------------------------- I3, I4 ----

/// A run whose Accept delivery stopped on its idle timeout after answering
/// `first`, and was brought back by `second`'s Follow, whose Accept it
/// delivered.
struct Revived {
    database: TestDatabase,
    first: Peer,
    second: Peer,
    third: Peer,
    running: Running,
}

async fn revived_delivery() -> Result<Revived, Box<dyn Error>> {
    let database = TestDatabase::create().await?;
    let first = valid_peer().await?;
    let second = valid_peer().await?;
    let third = valid_peer().await?;
    let running = start(&database, &[&first, &second, &third]).await?;
    federate(&running, &database, &first, 2).await?;
    wait_until_delivery_stopped(&running).await?;
    assert_eq!(
        send(&running, &second, &follow(&second, 1)).await?,
        StatusCode::ACCEPTED
    );
    second.wait_for_deliveries(1).await?;
    database.wait_for_recorded(PRODUCER, 4).await?;
    Ok(Revived {
        database,
        first,
        second,
        third,
        running,
    })
}

#[tokio::test]
async fn i03_follow_after_the_accept_delivery_stopped_gets_its_accept() -> TestResult {
    // Given the Accept delivery seen to have stopped on its idle timeout.
    // When a new service's Follow is recorded.
    let revived = revived_delivery().await?;

    // Then that service gets the Accept of its Follow, and the service
    // answered before the stop gets no second one.
    let accepts = revived.second.accepts()?;
    assert_eq!(accepts.len(), 1);
    assert_eq!(accepts[0]["object"], follow(&revived.second, 1));
    assert_eq!(revived.first.deliveries()?.len(), 1);
    let Revived {
        database, running, ..
    } = revived;
    running.stop().await;
    database.remove().await
}

#[tokio::test]
async fn i04_restart_after_the_revived_delivery_sends_no_accept_again() -> TestResult {
    // Given the revived Accept delivery's position carried past every
    // federation event, and the application stopped.
    let revived = revived_delivery().await?;
    revived.database.wait_for_offset_past(PRODUCER).await?;
    let Revived {
        database,
        first,
        second,
        third,
        running,
    } = revived;
    running.delivery.stop().await;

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
    running.app.event_source_system().shutdown().await;
    restarted.stop().await;
    database.remove().await
}

// ------------------------------------------------------------------------ I5 ----

#[tokio::test]
async fn i05_stopping_the_accept_delivery_while_it_is_stopped_succeeds() -> TestResult {
    // Given the Accept delivery seen to have stopped on its idle timeout.
    let database = TestDatabase::create().await?;
    let peer = valid_peer().await?;
    let running = start(&database, &[&peer]).await?;
    wait_until_delivery_stopped(&running).await?;

    // When it is asked to stop.
    let stopped = tokio::time::timeout(REACTION_DEADLINE, running.delivery.stop()).await;

    // Then the stop returns.
    assert!(
        stopped.is_ok(),
        "stopping did not return within {REACTION_DEADLINE:?}"
    );
    running.app.event_source_system().shutdown().await;
    database.remove().await
}
