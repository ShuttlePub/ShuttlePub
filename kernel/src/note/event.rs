use jiff::Timestamp;
use nitinol::contract::Event;
use serde::{Deserialize, Serialize};

use crate::{
    codec::JsonCodec,
    id::{ActivityId, ActorId},
};

/// What happened to a Note. Stored as `shuttlepub.note.v1.NoteEvent`, in the
/// JSON its serde implementation writes: changing the variant or field names,
/// their order or the serde attributes makes stored events unreadable.
#[derive(Clone, Debug, PartialEq, Eq, Event, Serialize, Deserialize)]
#[event(family = "shuttlepub.note.v1", codec = JsonCodec)]
#[serde(tag = "type")]
pub enum NoteEvent {
    /// The Note `note`, written by `author` on the producer `producer`, arrived
    /// in the activity `activity` at `received_at`; `raw` is that activity's
    /// JSON as it arrived. `received_at` is stored as the RFC 3339 string
    /// jiff's serde writes, such as `"2026-09-21T15:06:41Z"`.
    Received {
        activity: ActivityId,
        note: ActivityId,
        author: ActorId,
        producer: String,
        received_at: Timestamp,
        raw: String,
    },
}
