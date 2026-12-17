use std::collections::BTreeMap;

use base64::Engine;
use bytes::Bytes;
use error_stack::{Report, ResultExt};
use http::{HeaderMap, HeaderName, Request, header};
use http_body_util::Full;
use http_msgsign_draft::{
    digest::Digest,
    errors::VerificationError,
    sign::{VerifierKey, headers::SignatureInput},
};
use kernel::{
    KernelError,
    community::PublicKey,
    intake::HttpSignatureVerifier,
    jiff::{Error as TimeError, SignedDuration, Timestamp, fmt::strtime, tz::TimeZone},
};
use rsa::{
    RsaPublicKey,
    pkcs1v15::{Signature, VerifyingKey},
    pkcs8::DecodePublicKey,
    signature::Verifier,
};
use sha2::Sha256;

use crate::signature::{ALGORITHM, REQUEST_TARGET, REQUIRED_COMPONENTS, Sha256Hasher};

const MAX_CLOCK_SKEW: SignedDuration = SignedDuration::from_secs(300);

/// The three formats an HTTP date can take, all in GMT: IMF-fixdate, the
/// obsolete RFC 850 form and asctime. A recipient has to read all of them.
const IMF_FIXDATE: &str = "%a, %d %b %Y %H:%M:%S GMT";
const RFC_850_DATE: &str = "%A, %d-%b-%y %H:%M:%S GMT";
const ASCTIME_DATE: &str = "%a %b %e %H:%M:%S %Y";

/// Verifies signatures of requests other servers send to the local inbox. A
/// request's `Date` must be within five minutes of the time it is verified.
pub struct SignatureVerifier;

impl HttpSignatureVerifier for SignatureVerifier {
    fn inspect(&self, request: &Request<Bytes>) -> Result<String, Report<KernelError>> {
        Ok(signature_input(request.headers())?.key_id().to_owned())
    }

    async fn verify(
        &self,
        request: &Request<Bytes>,
        key: &PublicKey,
    ) -> Result<(), Report<KernelError>> {
        let input = signature_input(request.headers())?;
        if input.algorithm() != ALGORITHM {
            return Err(Report::new(KernelError::InvalidSignature)
                .attach(format!("unsupported algorithm {}", input.algorithm())));
        }
        check_freshness(request.headers(), Timestamp::now())?;
        let key = RemoteKey::new(key)?;
        let request = copy_request(request)
            .verify_digest::<Sha256Hasher>()
            .await
            .change_context(KernelError::InvalidSignature)?;
        input
            .verify_request(&request, &key)
            .change_context(KernelError::InvalidSignature)
    }
}

/// Validates the `Signature` header before handing it to http-msgsign-draft,
/// whose parser tolerates duplicated items and unquoted values and panics on
/// invalid Base64 or header names.
fn signature_input(headers: &HeaderMap) -> Result<SignatureInput, Report<KernelError>> {
    let invalid = || Report::new(KernelError::InvalidSignature);
    let raw = headers
        .get("signature")
        .ok_or_else(|| invalid().attach("no Signature header"))?
        .to_str()
        .change_context(KernelError::InvalidSignature)?;
    let mut items = BTreeMap::new();
    for item in raw.split(',') {
        let (name, value) = item
            .trim()
            .split_once('=')
            .ok_or_else(|| invalid().attach("Signature item without `=`"))?;
        let value = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .ok_or_else(|| invalid().attach("unquoted Signature value"))?;
        if items.insert(name, value).is_some() {
            return Err(invalid().attach(format!("duplicated Signature item {name}")));
        }
    }
    let covered = items
        .get("headers")
        .ok_or_else(|| invalid().attach("Signature without headers"))?;
    for required in REQUIRED_COMPONENTS {
        if !covered.split(' ').any(|component| component == required) {
            return Err(invalid().attach(format!("{required} is not signed")));
        }
    }
    for component in covered.split(' ') {
        if component != REQUEST_TARGET && HeaderName::from_bytes(component.as_bytes()).is_err() {
            return Err(invalid().attach("invalid header name in Signature headers"));
        }
    }
    base64::engine::general_purpose::STANDARD
        .decode(
            items
                .get("signature")
                .ok_or_else(|| invalid().attach("Signature without signature"))?,
        )
        .change_context(KernelError::InvalidSignature)?;
    let normalized = items
        .iter()
        .map(|(name, value)| format!("{name}=\"{value}\""))
        .collect::<Vec<_>>()
        .join(",");
    let mut checked = HeaderMap::new();
    checked.insert(
        "signature",
        normalized
            .parse()
            .change_context(KernelError::InvalidSignature)?,
    );
    SignatureInput::from_header(&checked).change_context(KernelError::InvalidSignature)
}

/// Rejects a request whose `Date`, read as an HTTP date (see [`parse_http_date`]), is more than
/// [`MAX_CLOCK_SKEW`] away from `now` in either direction.
fn check_freshness(headers: &HeaderMap, now: Timestamp) -> Result<(), Report<KernelError>> {
    let date = headers
        .get(header::DATE)
        .ok_or_else(|| Report::new(KernelError::InvalidSignature).attach("no Date header"))?
        .to_str()
        .change_context(KernelError::InvalidSignature)?;
    let date = parse_http_date(date).change_context(KernelError::InvalidSignature)?;
    let skew = now.duration_since(date).abs();
    if skew > MAX_CLOCK_SKEW {
        return Err(Report::new(KernelError::InvalidSignature)
            .attach(format!("Date is {}s away from now", skew.as_secs())));
    }
    Ok(())
}

/// Reads an HTTP date in any of its three formats. They carry no offset and
/// are in GMT, so the date is read as UTC.
fn parse_http_date(date: &str) -> Result<Timestamp, TimeError> {
    let broken_down = strtime::parse(IMF_FIXDATE, date)
        .or_else(|_| strtime::parse(RFC_850_DATE, date))
        .or_else(|_| strtime::parse(ASCTIME_DATE, date))?;
    TimeZone::UTC.to_timestamp(broken_down.to_datetime()?)
}

fn copy_request(request: &Request<Bytes>) -> Request<Full<Bytes>> {
    let mut copy = Request::new(Full::new(request.body().clone()));
    *copy.method_mut() = request.method().clone();
    *copy.uri_mut() = request.uri().clone();
    *copy.version_mut() = request.version();
    *copy.headers_mut() = request.headers().clone();
    copy
}

struct RemoteKey {
    id: String,
    key: VerifyingKey<Sha256>,
}

impl RemoteKey {
    /// An unreadable key is the remote server's fault, not the request's.
    fn new(key: &PublicKey) -> Result<Self, Report<KernelError>> {
        let public = RsaPublicKey::from_public_key_pem(key.pem())
            .change_context(KernelError::RemoteFailure)
            .attach(format!("public key {}", key.id()))?;
        Ok(Self {
            id: key.id().to_owned(),
            key: VerifyingKey::new(public),
        })
    }
}

impl VerifierKey for RemoteKey {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn algorithm(&self) -> String {
        ALGORITHM.to_owned()
    }

    fn verify(&self, target: &[u8], signature: &[u8]) -> Result<(), VerificationError> {
        let signature = Signature::try_from(signature)
            .map_err(|error| VerificationError::Crypto(Box::new(error)))?;
        self.key
            .verify(target, &signature)
            .map_err(|error| VerificationError::Crypto(Box::new(error)))
    }
}

#[cfg(test)]
mod tests {
    use error_stack::Report;
    use http::{HeaderMap, HeaderValue, header};
    use kernel::{
        KernelError,
        jiff::{SignedDuration, Timestamp, fmt::rfc2822::DateTimePrinter},
    };

    use super::check_freshness;

    /// The "now" every case passes. Whole seconds, as an HTTP date has
    /// one-second resolution: 2026-09-21T15:06:41Z.
    const NOW: Timestamp = Timestamp::constant(1_790_003_201, 0);

    fn dated(date: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::DATE,
            HeaderValue::from_str(date).expect("a header value"),
        );
        headers
    }

    /// Headers whose `Date` is `seconds` away from [`NOW`], written as an
    /// IMF-fixdate.
    fn dated_from_now(seconds: i64) -> HeaderMap {
        let date = DateTimePrinter::new()
            .timestamp_to_rfc9110_string(&(NOW + SignedDuration::from_secs(seconds)))
            .expect("a date within years 0 to 9999");
        dated(&date)
    }

    fn assert_rejected(result: Result<(), Report<KernelError>>) {
        let report = result.expect_err("the Date is outside the window");
        assert_eq!(report.current_context(), &KernelError::InvalidSignature);
    }

    #[test]
    fn date_equal_to_now_is_accepted() {
        check_freshness(&dated("Mon, 21 Sep 2026 15:06:41 GMT"), NOW).expect("accepted");
    }

    #[test]
    fn date_300_seconds_ahead_of_now_is_accepted() {
        check_freshness(&dated_from_now(300), NOW).expect("accepted");
    }

    #[test]
    fn date_300_seconds_behind_now_is_accepted() {
        check_freshness(&dated_from_now(-300), NOW).expect("accepted");
    }

    #[test]
    fn date_301_seconds_ahead_of_now_is_rejected() {
        assert_rejected(check_freshness(&dated_from_now(301), NOW));
    }

    #[test]
    fn date_301_seconds_behind_now_is_rejected() {
        assert_rejected(check_freshness(&dated_from_now(-301), NOW));
    }

    #[test]
    fn date_is_judged_against_the_now_passed_in() {
        // The same Date, an hour away from the now passed in, is rejected
        // even though it is inside the window of another now.
        let headers = dated("Mon, 21 Sep 2026 15:06:41 GMT");

        assert_rejected(check_freshness(
            &headers,
            NOW + SignedDuration::from_hours(1),
        ));
        check_freshness(&headers, NOW).expect("accepted");
    }

    #[test]
    fn date_in_any_http_date_format_is_accepted() {
        for date in [
            "Mon, 21 Sep 2026 15:06:41 GMT",
            "Monday, 21-Sep-26 15:06:41 GMT",
            "Mon Sep 21 15:06:41 2026",
        ] {
            check_freshness(&dated(date), NOW).expect(date);
        }
    }

    #[test]
    fn date_in_an_obsolete_format_is_judged_by_the_same_window() {
        assert_rejected(check_freshness(
            &dated("Monday, 21-Sep-26 15:06:41 GMT"),
            NOW + SignedDuration::from_secs(301),
        ));
        assert_rejected(check_freshness(
            &dated("Mon Sep 21 15:06:41 2026"),
            NOW - SignedDuration::from_secs(301),
        ));
    }

    #[test]
    fn date_that_is_not_an_http_date_is_rejected() {
        assert_rejected(check_freshness(&dated("2026-09-21T15:06:41Z"), NOW));
    }
}
