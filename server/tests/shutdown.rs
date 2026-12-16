//! How the server ends on its shutdown signal: it stops taking HTTP requests,
//! lets those in flight finish, and then shuts the event-sourcing system down,
//! returning once every process has stopped.
//!
//! The application is assembled in-process the way `main` assembles it, over
//! PostgreSQL, and handed to `server::serve` with a signal the test sends.
//! The system is watched through a clone of the one the application holds,
//! which reads the same state.

mod support;

use std::{error::Error, net::SocketAddr, sync::LazyLock};

use application::eventsource::DependOnEventSourceSystem;
use error_stack::Report;
use nitinol::{eventsource::system::EventSourceSystem, runtime::SystemState, sqlx::PostgresStore};
use server::{
    app::{AppModule, Handler},
    database::PoolTransactions,
    delivery,
    error::ServerError,
};
use support::{
    activity::{LOCAL_ACTOR, follow},
    clock::{FixedClock, test_now},
    peer::{Peer, held_peer, valid_peer},
    postgres::{TEST_IDLE_TIMEOUT, TestDatabase},
    signing::{InboxRequest, signed},
    wait::{REACTION_DEADLINE, eventually},
};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};

type TestResult = Result<(), Box<dyn Error>>;

const ACTOR_ENV: &str = "SHUTTLEPUB_ACTOR";
const ORIGINS_ENV: &str = "SHUTTLEPUB_REMOTE_ORIGINS";

/// Event family of the producer aggregate, as the event type a journal row
/// carries starts with it.
const PRODUCER: &str = "shuttlepub.producer.v1";

static LOCAL_KEY: LazyLock<Result<driver::keys::DevelopmentKey, String>> = LazyLock::new(|| {
    driver::keys::DevelopmentKey::generate().map_err(|error| format!("{error:?}"))
});

/// The server serving on a loopback port until `signal` is sent.
struct Serving {
    address: SocketAddr,
    system: EventSourceSystem<PostgresStore>,
    signal: oneshot::Sender<()>,
    served: JoinHandle<Result<(), Report<ServerError>>>,
}

/// Assembles the application on `database` the way `main` does, allowing
/// `peer`, with a clock fixed at [`test_now`], starts the Accept delivery and
/// serves it on a loopback port until the returned signal is sent.
async fn serve(database: &TestDatabase, peer: &Peer) -> Result<Serving, Box<dyn Error>> {
    let vars = [
        (ACTOR_ENV, LOCAL_ACTOR),
        (ORIGINS_ENV, peer.origin.as_str()),
    ];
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
    let accept_delivery = delivery::spawn_accept_delivery(&app, PoolTransactions::new(pool)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let system = app.event_source_system().clone();
    let (signal, received) = oneshot::channel::<()>();
    let served = tokio::spawn(server::serve(listener, app, accept_delivery, async move {
        // A sender dropped by a test that failed early ends serving too,
        // so nothing is left serving after it.
        let _ = received.await;
    }));
    Ok(Serving {
        address,
        system,
        signal,
        served,
    })
}

fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder().no_proxy().build()
}

async fn actor_status(address: SocketAddr) -> Result<reqwest::StatusCode, Box<dyn Error>> {
    Ok(client()?
        .get(format!("http://{address}/actor"))
        .send()
        .await?
        .status())
}

/// Posts `request` to the inbox at `address` over HTTP, as a remote service
/// does, with the headers it was signed with.
async fn post_inbox(
    address: SocketAddr,
    request: InboxRequest,
) -> Result<reqwest::StatusCode, String> {
    client()
        .map_err(|error| error.to_string())?
        .post(format!("http://{address}/inbox"))
        .headers(request.headers)
        .body(request.body)
        .send()
        .await
        .map(|response| response.status())
        .map_err(|error| error.to_string())
}

/// Sends the signal and waits for serving to end.
async fn stop(serving: Serving) -> Result<Result<(), Report<ServerError>>, Box<dyn Error>> {
    serving
        .signal
        .send(())
        .map_err(|()| "serving ended before the signal was sent")?;
    Ok(tokio::time::timeout(REACTION_DEADLINE, serving.served).await??)
}

#[tokio::test]
async fn serving_ends_on_the_signal_with_every_process_of_the_system_stopped() -> TestResult {
    // Given the server serving, with its system running.
    let database = TestDatabase::create().await?;
    let peer = valid_peer().await?;
    let serving = serve(&database, &peer).await?;
    let address = serving.address;
    let system = serving.system.clone();
    assert_eq!(actor_status(address).await?, reqwest::StatusCode::OK);
    assert_eq!(system.process_system().state(), SystemState::Running);

    // When the shutdown signal is sent.
    let served = stop(serving).await?;

    // Then serving ends without an error, no longer taking connections, and
    // only once every process of the system has stopped.
    served.map_err(|error| format!("{error:?}"))?;
    assert_eq!(system.process_system().state(), SystemState::Stopped);
    assert!(
        tokio::net::TcpStream::connect(address).await.is_err(),
        "{address} still takes connections"
    );
    database.remove().await
}

#[tokio::test]
async fn a_request_in_flight_at_the_signal_is_answered_before_the_system_shuts_down() -> TestResult
{
    // Given the server serving a Follow whose sender it is still resolving
    // when the shutdown signal is sent.
    let database = TestDatabase::create().await?;
    let (peer, gate) = held_peer().await?;
    let serving = serve(&database, &peer).await?;
    let address = serving.address;
    let system = serving.system.clone();
    let request = signed(&peer, &follow(&peer, 1)).await?;
    let in_flight = tokio::spawn(post_inbox(address, request));
    eventually(
        "the Follow's sender being resolved",
        REACTION_DEADLINE,
        async || Ok(peer.actor_fetches() >= 1),
    )
    .await?;
    serving
        .signal
        .send(())
        .map_err(|()| "serving ended before the signal was sent")?;

    // When the request goes on once the shutdown has begun.
    gate.open();
    let status = tokio::time::timeout(REACTION_DEADLINE, in_flight).await???;

    // Then it is answered as it would have been without the signal, its
    // federation recorded by a system still running, and the system stops
    // only after it. The Accept's delivery appends its own result to the
    // same family meanwhile, so the federation is what is looked for, not a
    // total: it is the first event of the producer, and any event implies it.
    assert_eq!(status, reqwest::StatusCode::ACCEPTED);
    assert!(
        database.recorded(PRODUCER).await? >= 1,
        "the Follow's federation was not recorded"
    );
    tokio::time::timeout(REACTION_DEADLINE, serving.served)
        .await??
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(system.process_system().state(), SystemState::Stopped);
    database.remove().await
}
