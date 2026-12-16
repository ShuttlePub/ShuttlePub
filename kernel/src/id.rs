use error_stack::{Report, ResultExt};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use url::{Position, Url};

use crate::KernelError;

/// Identifier of an actor. Keeps the exact string it was given, because
/// identities are compared as received rather than after URL normalisation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActorId {
    raw: String,
    url: Url,
}

impl ActorId {
    pub fn parse(raw: impl Into<String>) -> Result<Self, Report<KernelError>> {
        let raw = raw.into();
        let url = Url::parse(&raw).change_context(KernelError::Malformed)?;
        Ok(Self { raw, url })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn as_url(&self) -> &Url {
        &self.url
    }

    /// `host[:port]` of the actor URL: the service the actor belongs to, and
    /// what a request addressed to it carries in its `Host` header.
    pub fn authority(&self) -> &str {
        &self.url[Position::BeforeHost..Position::AfterPort]
    }
}

/// Written as the string it was given; read back through [`ActorId::parse`],
/// so a string that is not a URL fails to deserialize.
impl Serialize for ActorId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for ActorId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(String::deserialize(deserializer)?)
            .map_err(|report| D::Error::custom(format!("actor id: {report}")))
    }
}

impl From<Url> for ActorId {
    fn from(url: Url) -> Self {
        Self {
            raw: url.as_str().to_owned(),
            url,
        }
    }
}

/// Identifier of a received ActivityStreams object (an activity, or the Note
/// a Create carries); guaranteed to be a URL, kept verbatim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityId {
    raw: String,
    url: Url,
}

impl ActivityId {
    pub fn parse(raw: impl Into<String>) -> Result<Self, Report<KernelError>> {
        let raw = raw.into();
        let url = Url::parse(&raw).change_context(KernelError::Malformed)?;
        Ok(Self { raw, url })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn as_url(&self) -> &Url {
        &self.url
    }
}

/// Written as the string it was given; read back through
/// [`ActivityId::parse`], so a string that is not a URL fails to deserialize.
impl Serialize for ActivityId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for ActivityId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(String::deserialize(deserializer)?)
            .map_err(|report| D::Error::custom(format!("activity id: {report}")))
    }
}
