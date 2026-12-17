//! Starting and stopping the Accept delivery, the reaction that answers each
//! recorded federation (`application::delivery::AcceptDelivery`).

use std::sync::Arc;

use application::{
    delivery::{AcceptDelivery, accept_delivery_projection},
    eventsource::DependOnEventSourceSystem,
};
use kernel::producer::ProducerEvent;
use nitinol::eventsource::ProjectorHandle;

use crate::{app::AppModule, database::PoolTransactions};

/// The Accept delivery. Its projector stops on the system's idle timeout and
/// is started again when a federation event is appended.
pub struct AcceptDeliveryHandle(ProjectorHandle);

impl AcceptDeliveryHandle {
    /// Whether the delivery's projector is running now: `false` while it is
    /// stopped on its idle timeout, and after [`stop`](Self::stop).
    pub async fn is_active(&self) -> bool {
        self.0.is_active().await
    }

    /// Stops the delivery, whether or not its projector is running, so that
    /// nothing appended afterwards starts it again. Returns once the projector
    /// has ended.
    pub async fn stop(self) {
        self.0.stop().await;
    }
}

/// Starts the Accept delivery, which saves its position in a transaction
/// `transactions` opens. It resumes after the last position saved and follows
/// the whole journal.
pub async fn spawn_accept_delivery(
    app: &AppModule,
    transactions: PoolTransactions,
) -> AcceptDeliveryHandle {
    let handler = Arc::clone(&app.0);
    // `with_tx_provider` drops the event handlers registered before it, so it
    // has to come before `with_event`.
    let projector = app
        .event_source_system()
        .projector_props(accept_delivery_projection(), move || {
            AcceptDelivery::new(Arc::clone(&handler))
        })
        .with_tx_provider(transactions)
        .with_event::<ProducerEvent>()
        .catchup_from_global()
        .spawn()
        .await;
    AcceptDeliveryHandle(projector)
}
