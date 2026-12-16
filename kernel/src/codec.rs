use bytes::Bytes;
use nitinol::contract::{Codec, Format, MediaType};
use serde::{Serialize, de::DeserializeOwned};

/// Writes a value as JSON through its serde implementation. What is stored is
/// therefore decided by that implementation: changing it makes stored values
/// unreadable.
pub struct JsonCodec;

/// The stored bytes are JSON; nitinol records this with every row and checks
/// it before decoding.
impl Format for JsonCodec {
    const CONTENT_TYPE: MediaType = MediaType::new("application/json");
}

impl<T: Serialize + DeserializeOwned> Codec<T> for JsonCodec {
    type Error = serde_json::Error;

    fn encode(value: &T) -> Result<Bytes, serde_json::Error> {
        serde_json::to_vec(value).map(Bytes::from)
    }

    fn decode(payload: &[u8]) -> Result<T, serde_json::Error> {
        serde_json::from_slice(payload)
    }
}
