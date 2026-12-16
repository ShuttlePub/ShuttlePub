use nitinol::contract::Event;
use serde::{Deserialize, Serialize};

use crate::{
    codec::JsonCodec,
    id::{ActivityId, ActorId},
};

/// What happened to a producer. Stored as `shuttlepub.producer.v1.ProducerEvent`,
/// in the JSON its serde implementation writes: changing the variant or field
/// names, their order or the serde attributes makes stored events unreadable.
#[derive(Clone, Debug, PartialEq, Eq, Event, Serialize, Deserialize)]
#[event(family = "shuttlepub.producer.v1", codec = JsonCodec)]
#[serde(tag = "type")]
pub enum ProducerEvent {
    /// The federation `actor` asked for with the Follow `follow` was accepted;
    /// its Accept is to be delivered to `inbox`.
    FederationAccepted {
        actor: ActorId,
        inbox: String,
        follow: ActivityId,
    },
    /// The Accept of the Follow `follow` reached the producer's inbox.
    AcceptDelivered { follow: ActivityId },
    /// The Accept of the Follow `follow` did not reach the producer's inbox.
    AcceptFailed { follow: ActivityId, reason: String },
}
