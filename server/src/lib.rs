//! HTTP layer: the composition root, the ActivityPub endpoints (`POST /inbox`
//! in `intake`, `GET /actor` in `community`), starting the Accept delivery
//! (`delivery`), the PostgreSQL wiring (`database`), the `/api/v1` contract
//! stubs, and serving until the shutdown signal (`serve`).
pub mod api_v1;
pub mod app;
mod community;
pub mod database;
pub mod delivery;
pub mod error;
mod intake;
pub mod openapi;

use api_v1::{ApiV1Error, ErrorCode};
use app::AppModule;
use application::eventsource::DependOnEventSourceSystem;
use axum::{
    Router,
    http::header,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use delivery::AcceptDeliveryHandle;
use error::ServerError;
use error_stack::{Report, ResultExt};
use nitinol::eventsource::Shutdown;
use tokio::net::TcpListener;

pub fn router(app: AppModule) -> Router {
    Router::new()
        .route(
            "/inbox",
            post(intake::receive).route_layer(middleware::from_fn_with_state(
                app.clone(),
                intake::verify_signature,
            )),
        )
        .route("/actor", get(community::show))
        .route("/openapi.json", get(openapi_json))
        .with_state(app)
        .merge(openapi::contract().0)
}

/// Serves `app` on `listener` until `shutdown_signal` completes, then stops in
/// this order: the listener, once the requests in flight are answered; the
/// Accept delivery; and the event-sourcing system, returning once every
/// aggregate and projector has stopped.
///
/// The system is shut down even when serving failed, so that no process is
/// left running; the serving error is returned afterwards.
pub async fn serve<S>(
    listener: TcpListener,
    app: AppModule,
    accept_delivery: AcceptDeliveryHandle,
    shutdown_signal: S,
) -> Result<(), Report<ServerError>>
where
    S: Future<Output = ()> + Send + 'static,
{
    let served = axum::serve(listener, router(app.clone()))
        .with_graceful_shutdown(shutdown_signal)
        .await
        .change_context(ServerError::Serve);
    // Stopped before the system so that a batch it is delivering can still
    // record its outcome on the producer aggregates.
    accept_delivery.stop().await;
    app.event_source_system().shutdown().await;
    served
}

/// Serves the generated `/api/v1` contract; identical to `openapi/shuttlepub.json`.
async fn openapi_json() -> Response {
    match openapi::render() {
        Ok(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(error) => {
            tracing::error!(%error, "openapi rendering failed");
            ApiV1Error::new(ErrorCode::Internal, "openapi rendering failed").into_response()
        }
    }
}
