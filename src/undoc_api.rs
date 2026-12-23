#![allow(unused)]
use crate::cache::{
    cache_get, cache_get_inner, CacheComputeResult, CacheGetOptions, NoCacheError, CACHE,
};
use crate::lan_api::{boolean_int, truthy};
use crate::opt_env_var;
use crate::platform_api::{
    from_json, from_json_with_policy, http_response_body, DeviceCapability, DeviceCapabilityKind,
    DeviceParameters, EnumOption,
};
use crate::sensitive::{
    describe_json_error_with_policy, describe_request_url, describe_sensitive_body_with_policy,
    should_log_sensitive_data,
};
use anyhow::Context;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

// <https://github.com/constructorfleet/homebridge-ultimate-govee/blob/main/src/data/clients/RestClient.ts>

const APP_VERSION: &str = "7.4.10";
const HALF_DAY: Duration = Duration::from_secs(3600 * 12);
const ONE_DAY: Duration = Duration::from_secs(86400);
const ONE_WEEK: Duration = Duration::from_secs(86400 * 7);
const FIFTEEN_MINS: Duration = Duration::from_secs(60 * 15);
/// Gap before a failing Tap-to-Run refresh, including its account login, runs
/// again; Purge Caches clears it. docs/FAQ.md states this value ("five minutes").
const ONE_CLICK_RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);
const MAX_LOGIN_BODY_BYTES: usize = 64 * 1024;

/// Cap on the 2FA verification response we will buffer or quote back in an
/// error. Govee's real response is a few dozen bytes; anything larger is a
/// proxy error page or a captive portal, and there is no reason to hold it in
/// memory or copy it into the addon log. Enforced against the declared
/// Content-Length when there is one, and again as the bytes arrive, so a
/// chunked response cannot bypass it.
const MAX_VERIFICATION_BODY_BYTES: usize = 64 * 1024;

/// Split out so the cap is testable without standing up an HTTP server.
fn exceeds_verification_body_cap(so_far: usize, chunk_len: usize) -> bool {
    so_far.saturating_add(chunk_len) > MAX_VERIFICATION_BODY_BYTES
}

/// Some data is not meant for human eyes except in very unusual circumstances.
#[derive(Deserialize, Serialize, Clone)]
#[serde(transparent)]
pub struct Redacted<T: std::fmt::Debug>(T);

impl<T: std::fmt::Debug> std::fmt::Debug for Redacted<T> {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        if should_log_sensitive_data() {
            self.0.fmt(fmt)
        } else {
            fmt.write_str("REDACTED")
        }
    }
}

impl<T: std::fmt::Debug> std::ops::Deref for Redacted<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

#[derive(Deserialize)]
struct LoginResponse {
    client: LoginAccountResponse,
    #[serde(rename = "message")]
    _message: String,
    #[serde(rename = "status")]
    _status: u64,
}

/// Inspect a Govee login response body for the `status` field. Govee uses
/// HTTP 200 with `{"status": 454}` to signal "2FA required" and `{"status":
/// 455}` for "code invalid/expired", so we have to look inside the JSON
/// payload rather than relying on the HTTP status code. Returns `None` when
/// the body is not JSON or the field is missing/non-numeric — the caller
/// then falls through to normal response parsing.
fn classify_login_status(body_bytes: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(body_bytes)
        .ok()
        .and_then(|v| v.get("status").and_then(|s| s.as_u64()))
}

/// Trim whitespace from a pasted 2FA code and treat an empty value as unset.
fn normalize_2fa_code(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// Decide how to surface an HTTP-layer login failure. 5xx is transient by
/// definition (gateway flake, Govee maintenance) and must NOT be negative-
/// cached, otherwise a 10-second-cached failure slows recovery from a Govee
/// outage that resolved in 2 seconds. 4xx is deterministic (auth wrong, bad
/// request) and benefits from short negative caching to avoid hammering the
/// API. The 454/455 cases are handled separately via `build_2fa_error` so
/// they never hit this branch.
fn classify_login_http_error(status_code: u16, message: String) -> anyhow::Error {
    // Reads as the message alone; the status rides along so the reason for
    // a failed sign-in can be reported without quoting that message.
    let failure: anyhow::Error = match reqwest::StatusCode::from_u16(status_code) {
        Ok(status) => crate::platform_api::HttpStatusFailure::new(status, message).into(),
        Err(_) => anyhow::anyhow!("{message}"),
    };
    if (500..600).contains(&status_code) {
        NoCacheError(failure).into()
    } else {
        failure
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct TwoFactorLoginError {
    status: u64,
    code_was_set: bool,
    message: &'static str,
}

/// Govee answered the sign-in with HTTP 200 and a status of its own in the
/// body that is neither success nor a 2FA condition: a wrong email or
/// password arrives this way. Reads exactly as the message it carries; the
/// status lets the reason be reported without quoting that message.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct LoginRejected {
    status: u64,
    message: String,
}

/// A sign-in Govee refused for good: a wrong email or password, a 2FA code
/// that is required, or one Govee did not accept. Only a corrected
/// configuration and a restart can clear these, so the client that got the
/// answer remembers it and does not send the sign-in again.
struct RememberedRefusal {
    /// Why, in the words of `govee_failure_reason`: safe to log.
    reason: String,
    /// Whether the one log message that tells the user has been claimed.
    reported: bool,
}

/// Returned in place of a sign-in once Govee has refused one for good.
/// Nothing was sent to Govee.
#[derive(Debug, thiserror::Error)]
#[error(
    "Govee refused this account sign-in earlier, so it is not sent again \
     until the bridge is restarted. {reason}"
)]
struct SignInNotRetried {
    reason: String,
}

/// Whether a failed sign-in is one that waiting cannot clear. Govee's own
/// answer decides: status 454 or 455 (a 2FA code is required, or was not
/// accepted), or another 4xx status in the body of an HTTP 200, which is how
/// a wrong email or password arrives. Everything else stays retryable,
/// because it can clear on its own: no connection, an HTTP error status,
/// throttling (429), a 5xx status, or an answer this version cannot read.
fn is_lasting_refusal(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let cause = match cause.downcast_ref::<NoCacheError>() {
            Some(no_cache) => no_cache.0.root_cause(),
            None => cause,
        };
        cause.downcast_ref::<TwoFactorLoginError>().is_some()
            || cause
                .downcast_ref::<LoginRejected>()
                .is_some_and(|rejected| {
                    (400..=499).contains(&rejected.status) && rejected.status != 429
                })
    })
}

/// A verification request that failed *without* proving the email was not sent:
/// the request timed out, or the response could not be read after Govee had
/// already accepted it. Govee may well have delivered the code anyway, so the
/// caller applies the 15-minute suppression window regardless. Sending a second
/// email on every retry is a worse failure than making the user wait.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct VerificationDeliveryUnknown(String);

/// Decide whether a transport failure leaves the delivery outcome unknown.
///
/// `sending` a request that never completed means Govee never saw it, *unless*
/// it timed out — a timeout only tells us we stopped waiting. Once a status
/// line has arrived Govee has processed the request, so any later failure
/// (truncated body, decode error) is also unknown rather than a proven no-send.
fn classify_verification_transport_error(
    err: reqwest::Error,
    delivery_unknown: bool,
    context: &str,
) -> anyhow::Error {
    let message = format!("{context}: {err}");
    if delivery_unknown || err.is_timeout() {
        return VerificationDeliveryUnknown(message).into();
    }
    anyhow::anyhow!(message)
}

/// Truncate a response body before it reaches a log line or an error message.
fn truncate_body_for_diagnostics(body_bytes: &[u8]) -> String {
    const MAX_QUOTED: usize = 512;
    let text = String::from_utf8_lossy(body_bytes);
    match text.char_indices().nth(MAX_QUOTED) {
        Some((cut, _)) => format!("{}… ({} bytes total)", &text[..cut], body_bytes.len()),
        None => text.into_owned(),
    }
}

/// Extract only the non-secret 2FA state from a login error: the status and
/// whether a code was configured, never the message or any credential. The
/// user-facing error stays wrapped in `NoCacheError`, preserving the login
/// cache-bypass contract.
///
/// Also compiled under `live-2fa-test`, where the `undoc live2fa-login` probe
/// uses it to emit a redacted outcome. See `docs/LIVE_2FA_TEST.md`.
#[cfg(any(test, feature = "live-2fa-test"))]
pub(crate) fn classify_2fa_login_error(err: &anyhow::Error) -> Option<(u64, bool)> {
    let no_cache = err.downcast_ref::<NoCacheError>()?;
    let two_factor = no_cache.0.downcast_ref::<TwoFactorLoginError>()?;
    Some((two_factor.status, two_factor.code_was_set))
}

fn exceeds_login_body_cap(so_far: usize, chunk_len: usize) -> bool {
    so_far.saturating_add(chunk_len) > MAX_LOGIN_BODY_BYTES
}

fn declared_login_body_exceeds_cap(length: u64) -> bool {
    length > MAX_LOGIN_BODY_BYTES as u64
}

fn login_http_failure_message(
    url: &reqwest::Url,
    status: reqwest::StatusCode,
    body: &[u8],
) -> String {
    login_http_failure_message_with_policy(url, status, body, should_log_sensitive_data())
}

fn login_http_failure_message_with_policy(
    url: &reqwest::Url,
    status: reqwest::StatusCode,
    body: &[u8],
    allow_sensitive: bool,
) -> String {
    let url = describe_request_url(url);
    format!(
        "request {url} status {}: {}. {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or(""),
        describe_sensitive_body_with_policy(body, allow_sensitive)
    )
}

fn parse_login_response(url: &reqwest::Url, body: &[u8]) -> anyhow::Result<LoginResponse> {
    parse_login_response_with_policy(url, body, should_log_sensitive_data())
}

fn parse_login_response_with_policy(
    url: &reqwest::Url,
    body: &[u8],
    allow_sensitive: bool,
) -> anyhow::Result<LoginResponse> {
    let url = describe_request_url(url);
    serde_json_path_to_error::from_slice(body).map_err(|error| {
        anyhow::anyhow!(
            "parsing {url} login response: {}",
            describe_json_error_with_policy::<LoginResponse>(&error, body, allow_sensitive)
        )
    })
}

async fn read_login_response_body(
    mut response: reqwest::Response,
) -> anyhow::Result<(reqwest::Url, reqwest::StatusCode, Vec<u8>)> {
    let url = response.url().clone();
    let diagnostic_url = describe_request_url(&url);
    let status = response.status();
    let declared_length = response.content_length();

    if let Some(length) = declared_length {
        if declared_login_body_exceeds_cap(length) {
            let message = format!(
                "request {diagnostic_url} status {}: {} response body exceeds the \
                 {MAX_LOGIN_BODY_BYTES}-byte limit (declared length: {length} bytes)",
                status.as_u16(),
                status.canonical_reason().unwrap_or("")
            );
            return Err(classify_login_http_error(status.as_u16(), message));
        }
    }

    let mut body = Vec::with_capacity(declared_length.unwrap_or(0) as usize);
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        classify_login_http_error(
            status.as_u16(),
            format!(
                "reading request {diagnostic_url} status {} response body: {error}",
                status.as_u16()
            ),
        )
    })? {
        if exceeds_login_body_cap(body.len(), chunk.len()) {
            let message = format!(
                "request {diagnostic_url} status {}: {} response body exceeded the \
                 {MAX_LOGIN_BODY_BYTES}-byte limit while reading",
                status.as_u16(),
                status.canonical_reason().unwrap_or("")
            );
            return Err(classify_login_http_error(status.as_u16(), message));
        }
        body.extend_from_slice(&chunk);
    }

    Ok((url, status, body))
}

/// Build the right NoCacheError for a Govee login response status, or None if
/// the status is not a 2FA condition. Pulled out of `login_account_impl` so
/// the user-facing messaging can be unit-tested without an HTTP mock.
fn build_2fa_error(status: u64, code_was_set: bool) -> Option<NoCacheError> {
    match status {
        454 => {
            let msg = if code_was_set {
                "Govee rejected the configured 2FA code with status 454. The \
                 code may be incorrect, expired, or from another login. Clear \
                 govee_2fa_code (or GOVEE_2FA_CODE), then restart without a \
                 code to request another email."
            } else {
                "Govee requires 2FA verification. Govee2MQTT requested a code \
                 by email. Set govee_2fa_code in the add-on configuration (or \
                 GOVEE_2FA_CODE) and restart within about 15 minutes."
            };
            Some(NoCacheError(
                TwoFactorLoginError {
                    status,
                    code_was_set,
                    message: msg,
                }
                .into(),
            ))
        }
        455 => {
            let msg = if code_was_set {
                "Govee rejected the configured 2FA code as invalid or expired \
                 (status 455). It may be from another login. Clear \
                 govee_2fa_code (or GOVEE_2FA_CODE), then restart without a \
                 code to request another email."
            } else {
                "Govee returned status 455 with no configured 2FA code. \
                 Restart without a code to retry login. If this continues, \
                 check the Govee account credentials."
            };
            Some(NoCacheError(
                TwoFactorLoginError {
                    status,
                    code_was_set,
                    message: msg,
                }
                .into(),
            ))
        }
        _ => None,
    }
}

/// Preserve the actionable 454 guidance without claiming that a failed email
/// request succeeded.
fn build_2fa_request_failed_error() -> NoCacheError {
    NoCacheError(
        TwoFactorLoginError {
            status: 454,
            code_was_set: false,
            message: "Govee requires 2FA verification, but Govee2MQTT could not \
                      request a code by email. Restart without a code after a short \
                      wait to retry. After the email arrives, set govee_2fa_code in \
                      the add-on configuration (or GOVEE_2FA_CODE) and restart \
                      within about 15 minutes.",
        }
        .into(),
    )
}

/// The 454 guidance for a sign-in that must not ask for an email: the
/// periodic retry and lookups made while the bridge is serving.
fn build_2fa_no_request_error() -> NoCacheError {
    NoCacheError(
        TwoFactorLoginError {
            status: 454,
            code_was_set: false,
            message: "Govee requires 2FA verification for this sign-in. No \
                      email was requested, because this was a background \
                      retry. Restart without a code to have one emailed, \
                      then set govee_2fa_code in the add-on configuration \
                      (or GOVEE_2FA_CODE) and restart within about 15 minutes.",
        }
        .into(),
    )
}

/// Marks a failed request for the account's device list. Govee had accepted
/// the sign-in by then, so a refusal here says nothing about the email or
/// password.
#[derive(Debug, thiserror::Error)]
#[error("requesting the account's device list")]
struct AccountListRequest;

/// Why the Govee account could not be used, in words that are safe to log:
/// fixed text and an HTTP status, never a response body, address or token.
pub fn govee_failure_reason(err: &anyhow::Error) -> String {
    if crate::cache::is_cached_failure(err) {
        return "The sign-in failed moments ago and was not sent again.".to_string();
    }
    for cause in err.chain() {
        let cause = match cause.downcast_ref::<NoCacheError>() {
            Some(no_cache) => no_cache.0.root_cause(),
            None => cause,
        };
        if let Some(two_factor) = cause.downcast_ref::<TwoFactorLoginError>() {
            return two_factor.message.to_string();
        }
        if let Some(refused) = cause.downcast_ref::<SignInNotRetried>() {
            return refused.reason.clone();
        }
        if let Some(rejected) = cause.downcast_ref::<LoginRejected>() {
            return sign_in_status_reason("status", rejected.status);
        }
        if let Some(failure) = cause.downcast_ref::<crate::platform_api::HttpStatusFailure>() {
            let status = failure.status().as_u16();
            if status < 500 && err.downcast_ref::<AccountListRequest>().is_some() {
                return request_refused_reason(status);
            }
            return sign_in_status_reason("HTTP", status.into());
        }
        if let Some(failure) = cause.downcast_ref::<crate::platform_api::HttpRequestFailed>() {
            return request_refused_reason(failure.status().as_u16());
        }
        if cause.downcast_ref::<reqwest::Error>().is_some() {
            return "Govee's account service could not be reached.".to_string();
        }
    }
    "Govee's account service gave an answer this version could not use.".to_string()
}

fn request_refused_reason(status: u16) -> String {
    format!("Govee's account service refused the request (status {status}).")
}

fn sign_in_status_reason(kind: &str, status: u64) -> String {
    match status {
        429 => format!("Govee is limiting sign-ins for this account ({kind} {status})."),
        400..=499 => format!(
            "Govee rejected the account sign-in ({kind} {status}). Check \
             the configured email and password."
        ),
        _ => format!("Govee's account service is failing ({kind} {status})."),
    }
}

/// Validate the body because Govee may return HTTP 200 for a failed request.
///
/// Both failure paths are `VerificationDeliveryUnknown`, not plain errors:
/// Govee answered, so it received the request, and this undocumented API
/// publishes no contract for which statuses mean "no email left the building".
/// Treating a reported failure as proof of non-delivery would send a second
/// code and invalidate the one the user is currently typing -- a worse outcome
/// than making them wait out the suppression window.
fn validate_2fa_verification_response(body_bytes: &[u8]) -> anyhow::Result<()> {
    match classify_login_status(body_bytes) {
        Some(200) => Ok(()),
        Some(status) => Err(VerificationDeliveryUnknown(format!(
            "Govee 2FA verification request failed with status {status}"
        ))
        .into()),
        None => Err(VerificationDeliveryUnknown(
            "Govee 2FA verification response has no numeric status".to_string(),
        )
        .into()),
    }
}

/// Describe a verification response body for an error that will be logged.
///
/// The body itself is withheld by default. This string reaches `log::warn!`
/// verbatim via `request_2fa_code_cached`, the request that produced it carried
/// the account email (`build_2fa_request`), and an undocumented API may echo
/// submitted fields back in an error. Truncation bounds the length, not the
/// content. `GOVEE_LOG_SENSITIVE_DATA` opts in, the same escape hatch
/// `Redacted<T>` uses.
fn describe_verification_body(body_bytes: &[u8]) -> String {
    if should_log_sensitive_data() {
        format!(
            "Response body: {}",
            truncate_body_for_diagnostics(body_bytes)
        )
    } else {
        format!(
            "Response body withheld ({} bytes); set GOVEE_LOG_SENSITIVE_DATA=1 to log it",
            body_bytes.len()
        )
    }
}

/// Compose the non-success message as one unit so a test can assert on exactly
/// what `request_2fa_code_impl` hands to the logger.
fn verification_http_failure_message(
    url: &reqwest::Url,
    status: reqwest::StatusCode,
    body_bytes: &[u8],
) -> String {
    format!(
        "request {url} status {}: {}. {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or(""),
        describe_verification_body(body_bytes)
    )
}

fn user_agent() -> String {
    format!(
        "GoveeHome/{APP_VERSION} (com.ihoment.GoVeeSensor; build:8; iOS 26.5.0) Alamofire/5.11.0"
    )
}

pub fn ms_timestamp() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("unix epoch in the past")
        .as_millis()
        .to_string()
}

#[derive(Clone, clap::Parser, Debug)]
pub struct UndocApiArguments {
    /// The email address you registered with Govee.
    /// If not passed here, it will be read from
    /// the GOVEE_EMAIL environment variable.
    #[arg(long, global = true)]
    pub govee_email: Option<String>,

    /// The password for your Govee account.
    /// If not passed here, it will be read from
    /// the GOVEE_PASSWORD environment variable.
    #[arg(long, global = true)]
    pub govee_password: Option<String>,

    /// Verification code emailed by Govee. Leave unset on first start.
    /// On status 454, Govee2MQTT requests a code. Set it and restart within
    /// about 15 minutes. If Govee rejects it, clear it and restart without a
    /// code to request another. Defaults to GOVEE_2FA_CODE.
    #[arg(long, global = true)]
    pub govee_2fa_code: Option<String>,

    /// Where to store the AWS IoT key file.
    #[arg(long, global = true, default_value = "/dev/shm/govee.iot.key")]
    pub govee_iot_key: PathBuf,

    /// Where to store the AWS IoT certificate file.
    #[arg(long, global = true, default_value = "/dev/shm/govee.iot.cert")]
    pub govee_iot_cert: PathBuf,

    /// Where to find the AWS root CA certificate
    #[arg(long, global = true, default_value = "AmazonRootCA1.pem")]
    pub amazon_root_ca: PathBuf,
}

/// Resolve a config value from a CLI/HA-config field first, falling back to
/// an environment variable. Three accessors on `UndocApiArguments` share this
/// shape; collapsing them into one helper keeps future credential additions
/// (IoT cert, further credentials) honest.
fn opt_arg_or_env(field: &Option<String>, env_var: &str) -> anyhow::Result<Option<String>> {
    match field {
        Some(v) => Ok(Some(v.clone())),
        None => opt_env_var(env_var),
    }
}

impl UndocApiArguments {
    pub fn opt_email(&self) -> anyhow::Result<Option<String>> {
        opt_arg_or_env(&self.govee_email, "GOVEE_EMAIL")
    }

    pub fn email(&self) -> anyhow::Result<String> {
        self.opt_email()?.ok_or_else(|| {
            anyhow::anyhow!(
                "Please specify the govee account email either via the \
                --govee-email parameter or by setting $GOVEE_EMAIL"
            )
        })
    }

    pub fn opt_password(&self) -> anyhow::Result<Option<String>> {
        opt_arg_or_env(&self.govee_password, "GOVEE_PASSWORD")
    }

    pub fn password(&self) -> anyhow::Result<String> {
        self.opt_password()?.ok_or_else(|| {
            anyhow::anyhow!(
                "Please specify the govee account password either via the \
                --govee-password parameter or by setting $GOVEE_PASSWORD"
            )
        })
    }

    pub fn opt_2fa_code(&self) -> anyhow::Result<Option<String>> {
        opt_arg_or_env(&self.govee_2fa_code, "GOVEE_2FA_CODE")
    }

    pub fn api_client(&self) -> anyhow::Result<GoveeUndocumentedApi> {
        let email = self.email()?;
        let password = self.password()?;
        let code = self.opt_2fa_code()?;
        Ok(GoveeUndocumentedApi::new(email, password).with_code(code))
    }
}

pub struct GoveeUndocumentedApi {
    email: String,
    password: String,
    /// Optional 2FA verification code. Govee accepts this as the `code` field on
    /// the login request body when the account has two-factor enabled. The code
    /// is config-driven: the addon reads it from `govee_2fa_code` / GOVEE_2FA_CODE
    /// at startup. After a successful login it is cleared so it is not replayed on
    /// subsequent token refreshes. A later 2FA challenge requires another code.
    code: std::sync::Mutex<Option<String>>,
    client_id: String,
    /// Whether a login that Govee answers with "2FA required" may ask Govee
    /// to email a verification code. Only the sign-in at startup may: a
    /// code mailed by a background retry would arrive unasked, and replace
    /// the one the user is about to type in.
    request_verification_email: bool,
    /// Set when Govee refuses a sign-in for good, and shared by every clone:
    /// the periodic retry, the Tap-to-Run lookups and the web UI then stop
    /// signing in together. Nothing clears it; a restart builds a new client.
    refusal: std::sync::Arc<std::sync::Mutex<Option<RememberedRefusal>>>,
    /// Per-client and test-only, so a loopback fixture cannot redirect
    /// other clients running in parallel.
    #[cfg(test)]
    api_base: Option<String>,
}

impl Clone for GoveeUndocumentedApi {
    fn clone(&self) -> Self {
        Self {
            email: self.email.clone(),
            password: self.password.clone(),
            code: std::sync::Mutex::new(
                self.code.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            ),
            client_id: self.client_id.clone(),
            request_verification_email: self.request_verification_email,
            refusal: self.refusal.clone(),
            #[cfg(test)]
            api_base: self.api_base.clone(),
        }
    }
}

const SERVER: &str = "https://app2.govee.com";

/// A test that names no server of its own gets an address where nothing
/// answers, so no test signs in to Govee or asks it for anything.
fn server_url(path: &str) -> String {
    #[cfg(test)]
    const SERVER: &str = test::NO_SERVER;
    format!("{SERVER}{path}")
}

impl GoveeUndocumentedApi {
    pub fn new<E: Into<String>, P: Into<String>>(email: E, password: P) -> Self {
        let email = email.into();
        let password = password.into();
        let client_id = Uuid::new_v5(&Uuid::NAMESPACE_DNS, email.as_bytes());
        let client_id = format!("{}", client_id.simple());
        Self {
            email,
            password,
            code: std::sync::Mutex::new(None),
            client_id,
            request_verification_email: true,
            refusal: Default::default(),
            #[cfg(test)]
            api_base: None,
        }
    }

    /// Why this client no longer signs in, if Govee has refused it for good.
    pub fn sign_in_refusal(&self) -> Option<String> {
        let refusal = self.refusal.lock().unwrap_or_else(|e| e.into_inner());
        refusal.as_ref().map(|refusal| refusal.reason.clone())
    }

    /// The reason for a remembered refusal, handed out once: whoever gets it
    /// logs what the user must do, and nobody logs it a second time.
    pub fn take_refusal_notice(&self) -> Option<String> {
        let mut refusal = self.refusal.lock().unwrap_or_else(|e| e.into_inner());
        let refusal = refusal.as_mut().filter(|refusal| !refusal.reported)?;
        refusal.reported = true;
        Some(refusal.reason.clone())
    }

    /// A client for sign-ins nobody is waiting on: the periodic retry and
    /// lookups made while serving. It never asks Govee to email a code.
    pub fn without_verification_requests(mut self) -> Self {
        self.request_verification_email = false;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_api_base_for_test<B: Into<String>>(mut self, api_base: B) -> Self {
        self.api_base = Some(api_base.into());
        self
    }

    fn endpoint(&self, path: &str) -> String {
        #[cfg(test)]
        if let Some(base) = &self.api_base {
            return format!("{base}{path}");
        }
        server_url(path)
    }

    /// Builder-style setter for the 2FA verification code. Pass `None` if 2FA is
    /// not enabled on the account; pass `Some(code)` after status 454 triggers an
    /// email request.
    ///
    /// The code is normalized: surrounding whitespace is stripped and an empty
    /// result is treated as `None`. This means `with_code(Some(""))` and
    /// `with_code(Some("  \n"))` both leave the client in the no-code state,
    /// rather than sending an empty `code` field that Govee would reject as
    /// invalid with a misleading message.
    pub fn with_code(mut self, code: Option<String>) -> Self {
        *self.code.lock().unwrap_or_else(|e| e.into_inner()) = normalize_2fa_code(code);
        self
    }

    #[allow(unused)]
    pub async fn get_iot_key(&self, token: &str) -> anyhow::Result<IotKey> {
        cache_get(
            CacheGetOptions {
                topic: "undoc-api",
                key: "iot-key",
                soft_ttl: HALF_DAY,
                hard_ttl: HALF_DAY,
                negative_ttl: Duration::from_secs(10),
                allow_stale: false,
            },
            async {
                let response = reqwest::Client::builder()
                    .timeout(Duration::from_secs(30))
                    .build()?
                    .request(Method::GET, self.endpoint("/app/v1/account/iot/key"))
                    .header("Authorization", format!("Bearer {token}"))
                    .header("appVersion", APP_VERSION)
                    .header("clientId", &self.client_id)
                    .header("clientType", "1")
                    .header("iotVersion", "0")
                    .header("timestamp", ms_timestamp())
                    .header("User-Agent", user_agent())
                    .send()
                    .await?;

                #[derive(Deserialize, Debug)]
                #[allow(non_snake_case, dead_code)]
                struct Response {
                    data: IotKey,
                    message: String,
                    status: u64,
                }

                let resp: Response = http_response_body(response).await?;

                Ok(CacheComputeResult::Value(resp.data))
            },
        )
        .await
    }

    pub fn invalidate_account_login(&self) {
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
    }

    /// Build the JSON body sent on every login request. The `code` field is
    /// added only when a 2FA verification code has been configured; sending an
    /// empty `code` to Govee for an account without 2FA causes a different
    /// rejection. Pulled out as a helper so the shape can be unit-tested.
    fn build_login_body(&self) -> serde_json::Value {
        let mut body = serde_json::json!({
            "email": self.email,
            "password": self.password,
            "client": &self.client_id,
        });
        if let Some(code) = self
            .code
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
        {
            body["code"] = serde_json::Value::String(code.to_string());
        }
        body
    }

    /// Build the request separately so tests can inspect it without sending it.
    fn build_2fa_request(&self, client: &reqwest::Client) -> reqwest::RequestBuilder {
        client
            .request(
                Method::POST,
                self.endpoint("/account/rest/account/v1/verification"),
            )
            .header("appVersion", APP_VERSION)
            .header("clientId", &self.client_id)
            .header("clientType", "1")
            .header("iotVersion", "0")
            .header("timestamp", ms_timestamp())
            .header("User-Agent", user_agent())
            .json(&json!({
                "type": 8,
                "email": self.email,
            }))
    }

    async fn request_2fa_code_impl(&self) -> anyhow::Result<()> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("building the Govee 2FA verification HTTP client")?;
        let mut response = self
            .build_2fa_request(&client)
            .send()
            .await
            .map_err(|err| {
                classify_verification_transport_error(
                    err,
                    false,
                    "requesting a Govee 2FA verification code",
                )
            })?;

        let url = response.url().clone();
        let status = response.status();

        if let Some(length) = response.content_length() {
            if length > MAX_VERIFICATION_BODY_BYTES as u64 {
                // Govee accepted the request, so we cannot claim nothing was
                // sent -- but we will not buffer the body to find out.
                return Err(VerificationDeliveryUnknown(format!(
                    "request {url} status {} returned {length} bytes, over the \
                     {MAX_VERIFICATION_BODY_BYTES} byte limit",
                    status.as_u16()
                ))
                .into());
            }
        }

        // Past this point Govee has already processed the request, so every
        // remaining failure leaves delivery unknown rather than disproven.
        let mut body_bytes: Vec<u8> = Vec::new();
        // Read incrementally: a chunked response declares no Content-Length, so
        // the check above never sees it and `bytes()` would buffer the lot.
        while let Some(chunk) = response.chunk().await.map_err(|err| {
            classify_verification_transport_error(
                err,
                true,
                &format!(
                    "reading the response body of request {url} status {}",
                    status.as_u16()
                ),
            )
        })? {
            if exceeds_verification_body_cap(body_bytes.len(), chunk.len()) {
                return Err(VerificationDeliveryUnknown(format!(
                    "request {url} status {} exceeded the \
                     {MAX_VERIFICATION_BODY_BYTES} byte limit while reading the \
                     response body",
                    status.as_u16()
                ))
                .into());
            }
            body_bytes.extend_from_slice(&chunk);
        }

        if !status.is_success() {
            // Govee answered, so this is a reported failure, not a proven
            // non-delivery. Same reasoning as validate_2fa_verification_response.
            return Err(
                VerificationDeliveryUnknown(verification_http_failure_message(
                    &url,
                    status,
                    &body_bytes,
                ))
                .into(),
            );
        }

        validate_2fa_verification_response(&body_bytes)
    }

    /// Derived from the *lowercased* email, unlike `client_id`, which hashes the
    /// address exactly as typed -- so `User@x.com` and `user@x.com` produce two
    /// different ids and would each get their own suppression window.
    ///
    /// Lowercasing `client_id` itself is not an option: Govee treats it as the
    /// device identity, so changing how it is derived would hand every existing
    /// installation a new device on upgrade and could re-trigger 2FA for people
    /// who have no problem today.
    ///
    /// Hashed rather than holding the address in plain text, because this key is
    /// stored in the on-disk cache and appears in error messages.
    fn verification_request_cache_key(&self) -> String {
        let id = Uuid::new_v5(&Uuid::NAMESPACE_DNS, self.email.to_lowercase().as_bytes());
        format!("2fa-verification-request-{}", id.simple())
    }

    fn invalidate_2fa_request_cache(&self, cache: &sqlite_cache::Cache) -> anyhow::Result<()> {
        let cache_key = self.verification_request_cache_key();
        cache
            .topic("undoc-api")
            .context("opening the undocumented API cache for 2FA request invalidation")?
            .delete(&cache_key)
            .with_context(|| {
                // Key, not the raw account address: this string reaches the log.
                format!("invalidating the cached Govee 2FA verification request {cache_key}")
            })?;
        Ok(())
    }

    /// Suppress duplicate emails for one account for 15 minutes.
    ///
    /// Best-effort, not a lock: `cache_get_inner` builds a fresh `Topic` (and so
    /// a fresh per-key listener map) on every call, so two concurrent logins
    /// could both miss the marker. In `serve` only the sign-in at startup may
    /// request an email, and it runs alone: the client kept for the periodic
    /// retry and the Tap-to-Run fetch is built `without_verification_requests`.
    /// Two processes signing in at the same moment can still both send one.
    async fn request_2fa_code_cached<Fut>(
        &self,
        cache: &sqlite_cache::Cache,
        request: Fut,
    ) -> anyhow::Result<()>
    where
        Fut: Future<Output = anyhow::Result<()>>,
    {
        let cache_key = self.verification_request_cache_key();
        let _: String = cache_get_inner(
            cache,
            CacheGetOptions {
                topic: "undoc-api",
                key: &cache_key,
                soft_ttl: FIFTEEN_MINS,
                hard_ttl: FIFTEEN_MINS,
                negative_ttl: Duration::from_secs(10),
                allow_stale: false,
            },
            async {
                log::info!("Requesting a Govee 2FA verification code");
                match request.await {
                    Ok(()) => Ok(CacheComputeResult::Value(ms_timestamp())),
                    // Outcome unknown: Govee may have sent the mail even though
                    // we never saw a clean response. Claim the window anyway.
                    // Retrying would put a second code in the user's inbox on
                    // every restart, and only the newest one works.
                    Err(err) if err.downcast_ref::<VerificationDeliveryUnknown>().is_some() => {
                        log::warn!(
                            "Govee 2FA verification request outcome unknown, \
                             assuming the code was sent: {err:#}"
                        );
                        Ok(CacheComputeResult::Value(ms_timestamp()))
                    }
                    // Proven failure: nothing was sent. Let this land in the
                    // negative cache so an outage is retried on a bounded
                    // schedule rather than on every single login.
                    Err(err) => Err(err),
                }
            },
        )
        .await?;
        Ok(())
    }

    /// Request email on status 454 with no code. A rejected configured code
    /// clears the marker so the next no-code attempt can send another email.
    async fn handle_2fa_status<Fut>(
        &self,
        cache: &sqlite_cache::Cache,
        status: u64,
        request_code: Fut,
    ) -> anyhow::Result<Option<NoCacheError>>
    where
        Fut: Future<Output = anyhow::Result<()>>,
    {
        let code_was_set = self
            .code
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if matches!(status, 454 | 455) && code_was_set {
            if let Err(err) = self.invalidate_2fa_request_cache(cache) {
                log::warn!(
                    "Could not invalidate the Govee 2FA request cache: {err:#}. \
                     Reporting the 2FA requirement anyway so the configuration \
                     steps stay visible."
                );
            }
        }
        if status == 454 && !code_was_set && !self.request_verification_email {
            return Ok(Some(build_2fa_no_request_error()));
        }
        if status == 454 && !code_was_set {
            // A failed request must never replace the 454 guidance: the user
            // only needs to paste a code. Log the transport failure, then
            // return guidance that names the setting without claiming that an
            // email was requested.
            if let Err(err) = request_code.await {
                log::warn!(
                    "Could not request a Govee 2FA verification code: {err:#}. \
                     Reporting the 2FA requirement anyway so the configuration \
                     steps stay visible."
                );
                return Ok(Some(build_2fa_request_failed_error()));
            }
        }
        Ok(build_2fa_error(status, code_was_set))
    }

    async fn login_account_impl(&self) -> anyhow::Result<CacheComputeResult<LoginAccountResponse>> {
        let body = self.build_login_body();

        let response = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?
            .request(
                Method::POST,
                self.endpoint("/account/rest/account/v2/login"),
            )
            .header("appVersion", APP_VERSION)
            .header("clientId", &self.client_id)
            .header("clientType", "1")
            .header("iotVersion", "0")
            .header("timestamp", ms_timestamp())
            .header("User-Agent", user_agent())
            .json(&body)
            .send()
            .await?;

        // Read the response body manually so we can check for 454 (2FA required)
        // and 455 (invalid/expired code) before attempting deserialization. Both
        // statuses are wrapped in NoCacheError so cache_get skips the negative
        // cache write — the user must be able to retry with a fresh code within
        // the ~15 minute validity window.
        let (url, status, body_bytes) = read_login_response_body(response).await?;

        if let Some(api_status) = classify_login_status(&body_bytes) {
            let cache = CACHE.load();
            let request_code = self.request_2fa_code_cached(&cache, self.request_2fa_code_impl());
            if let Some(err) = self
                .handle_2fa_status(&cache, api_status, request_code)
                .await?
            {
                // Defense-in-depth: clear any pre-existing entry under this key
                // before bailing. The caller's `cache_get` already skips the
                // negative-cache write because the error wraps NoCacheError, but
                // a stale entry written by an older fork version (with a longer
                // negative_ttl) could still trap retries. Invalidating here
                // guarantees the very next call re-executes login_account_impl
                // with whatever fresh code the user has set.
                self.invalidate_account_login();
                return Err(anyhow::Error::from(err));
            }
        }

        if !status.is_success() {
            let msg = login_http_failure_message(&url, status, &body_bytes);
            return Err(classify_login_http_error(status.as_u16(), msg));
        }

        let resp = parse_login_response(&url, &body_bytes).map_err(|err| {
            match classify_login_status(&body_bytes) {
                Some(status) if status != 200 => LoginRejected {
                    status,
                    message: format!("{err:#}"),
                }
                .into(),
                _ => err,
            }
        })?;

        let ttl =
            Duration::from_secs(resp.client.token_expire_cycle as u64).max(Duration::from_secs(60));
        *self.code.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(CacheComputeResult::WithTtl(resp.client, ttl))
    }

    /// The account sign-in every part of the bridge shares. Once Govee has
    /// refused it for good, this returns the remembered reason and sends
    /// nothing, until the process restarts.
    pub async fn login_account_cached(&self) -> anyhow::Result<LoginAccountResponse> {
        if let Some(reason) = self.sign_in_refusal() {
            return Err(SignInNotRetried { reason }.into());
        }
        let result = cache_get(
            CacheGetOptions {
                topic: "undoc-api",
                key: "account-info",
                soft_ttl: HALF_DAY,
                hard_ttl: HALF_DAY,
                // Short negative TTL is a fallback only — 2FA failures (454/455)
                // and 5xx HTTP errors bypass the negative cache entirely via the
                // NoCacheError marker, so any retry happens on the very next call
                // rather than waiting this out. This 10-second floor only catches
                // hard 4xx/parse failures we genuinely expect to remain wrong.
                negative_ttl: Duration::from_secs(10),
                allow_stale: false,
            },
            async { self.login_account_impl().await },
        )
        .await;
        if let Err(err) = &result {
            if is_lasting_refusal(err) {
                let mut refusal = self.refusal.lock().unwrap_or_else(|e| e.into_inner());
                refusal.get_or_insert_with(|| RememberedRefusal {
                    reason: govee_failure_reason(err),
                    reported: false,
                });
            }
        }
        result
    }

    #[allow(dead_code)]
    pub async fn login_account(&self) -> anyhow::Result<LoginAccountResponse> {
        let value = self.login_account_impl().await?;
        Ok(value.into_inner())
    }

    fn device_list_request(&self, token: &str) -> anyhow::Result<reqwest::RequestBuilder> {
        Ok(reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?
            .request(Method::POST, self.endpoint("/device/rest/devices/v1/list"))
            .header("Authorization", format!("Bearer {token}"))
            .header("appVersion", APP_VERSION)
            .header("clientId", &self.client_id)
            .header("clientType", "1")
            .header("iotVersion", "0")
            .header("timestamp", ms_timestamp())
            .header("User-Agent", user_agent()))
    }

    pub async fn get_device_list(&self, token: &str) -> anyhow::Result<DevicesResponse> {
        let response = self.device_list_request(token)?.send().await?;

        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.invalidate_account_login();
        }

        // Govee can also put the 401 in the body of an HTTP 200. Either way
        // the token is dead, and the next attempt has to sign in again.
        http_response_body(response).await.map_err(|err| {
            if crate::platform_api::HttpRequestFailed::from_err(&err)
                .is_some_and(|failed| failed.status() == reqwest::StatusCode::UNAUTHORIZED)
            {
                self.invalidate_account_login();
            }
            err.context(AccountListRequest)
        })
    }

    /// Fetches the account device list as raw JSON instead of the typed
    /// `DevicesResponse`. The typed structs silently drop fields they do
    /// not model (in release builds), which is exactly the data needed
    /// when capturing metadata for an unsupported device, eg:
    /// <https://github.com/wez/govee2mqtt/issues/173>.
    ///
    /// A response without a `devices` array is an error, as it is for the
    /// typed `get_device_list`.
    ///
    /// Callers must pass the result through `build_device_list_dump`
    /// before logging or printing it.
    pub async fn get_device_list_raw(&self, token: &str) -> anyhow::Result<JsonValue> {
        let response = self.device_list_request(token)?.send().await?;

        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.invalidate_account_login();
        }

        let resp: JsonValue = http_response_body(response).await?;

        require_devices_array(resp)
    }

    pub async fn get_scenes_for_device(sku: &str) -> anyhow::Result<Vec<LightEffectCategory>> {
        let key = format!("scenes-{sku}");

        cache_get(
            CacheGetOptions {
                topic: "undoc-api",
                key: &key,
                soft_ttl: ONE_DAY,
                hard_ttl: ONE_WEEK,
                negative_ttl: Duration::from_secs(1),
                allow_stale: true,
            },
            async {
                let response = reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()?
                    .request(
                        Method::GET,
                        server_url(&format!("/appsku/v1/light-effect-libraries?sku={sku}")),
                    )
                    .header("AppVersion", APP_VERSION)
                    .header("User-Agent", user_agent())
                    .send()
                    .await?;

                let resp: LightEffectLibraryResponse = http_response_body(response).await?;

                Ok(CacheComputeResult::Value(resp.data.categories))
            },
        )
        .await
    }

    /// This is present primarily to workaround a bug where Govee aren't returning
    /// the full list of scenes via their supported platform API
    pub async fn synthesize_platform_api_scene_list(
        sku: &str,
    ) -> anyhow::Result<Vec<DeviceCapability>> {
        let catalog = Self::get_scenes_for_device(sku).await?;
        let mut options = vec![];

        for c in catalog {
            for s in c.scenes {
                if let Some(param_id) = s.light_effects.first().map(|e| e.scence_param_id) {
                    options.push(EnumOption {
                        name: s.scene_name,
                        value: json!({
                            "paramId": param_id,
                            "id": s.scene_id,
                        }),
                        extras: Default::default(),
                    });
                }
            }
        }

        Ok(vec![DeviceCapability {
            kind: DeviceCapabilityKind::DynamicScene,
            parameters: Some(DeviceParameters::Enum { options }),
            alarm_type: None,
            event_state: None,
            instance: "lightScene".to_string(),
        }])
    }

    /// Fetch the saved Tap-to-Run (One-Click) shortcuts.
    ///
    /// Uses the Govee account token from `login_account_cached`. Govee retired
    /// the separate community login this endpoint used to take: by November
    /// 2026 it answered that token with an embedded 401, and later the
    /// `community-api.govee.com` host stopped resolving. Using the account
    /// token follows the approach of UPEngineer's fix for upstream
    /// wez/govee2mqtt#737 and of homebridge-govee.
    pub async fn get_saved_one_click_shortcuts(&self) -> anyhow::Result<Vec<OneClickComponent>> {
        // A refused sign-in is not sent again before a restart, so there is
        // nothing to refresh. Leave the cache as it is: a failure recorded
        // now would still hide the shortcuts after a restart that signs in.
        if let Some(reason) = self.sign_in_refusal() {
            let cache = CACHE.load();
            let options = one_click_cache_options();
            return crate::cache::read_cached_value(&cache, options.topic, options.key)
                .ok_or_else(|| SignInNotRetried { reason }.into());
        }
        cache_get(
            one_click_cache_options(),
            fetch_one_clicks_with(
                async { Ok(self.login_account_cached().await?.token) },
                |token| async move {
                    one_click_fetch_from(self.send_one_click_request(&token).await).await
                },
                || self.invalidate_account_login(),
            ),
        )
        .await
    }

    async fn send_one_click_request(&self, token: &str) -> anyhow::Result<reqwest::Response> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        let request = self.build_one_click_request(&client, token)?;
        Ok(client.execute(request).await?)
    }

    /// Build the Tap-to-Run list request, authorized with the account token.
    /// Split from the send so a test can check the request without a network.
    fn build_one_click_request(
        &self,
        client: &reqwest::Client,
        token: &str,
    ) -> anyhow::Result<reqwest::Request> {
        Ok(client
            .request(Method::GET, self.endpoint("/bff-app/v1/exec-plat/home"))
            .header("Authorization", format!("Bearer {token}"))
            .header("appVersion", APP_VERSION)
            .header("clientId", &self.client_id)
            .header("clientType", "1")
            .header("iotVersion", "0")
            .header("timestamp", ms_timestamp())
            .header("User-Agent", user_agent())
            .build()?)
    }

    pub async fn parse_one_clicks(&self) -> anyhow::Result<Vec<ParsedOneClick>> {
        let res = self.get_saved_one_click_shortcuts().await?;
        let mut result = vec![];

        for group in res {
            for oc in group.one_clicks {
                if oc.iot_rules.is_empty() {
                    continue;
                }

                let name = format!("One-Click: {}: {}", group.name, oc.name);

                let mut entries = vec![];
                for rule in oc.iot_rules {
                    if let Some(topic) = rule.device_obj.topic {
                        let msgs = rule.rule.into_iter().map(|r| r.iot_msg).collect();
                        entries.push(ParsedOneClickEntry { topic, msgs });
                    }
                }

                result.push(ParsedOneClick { name, entries });
            }
        }
        Ok(result)
    }
}

/// Cache settings for the saved Tap-to-Run list.
///
/// `allow_stale` keeps the last good list when Govee's login or the request
/// fails, so a login outage does not remove every Tap-to-Run scene.
/// `negative_ttl` sets how often a failing refresh, including its account
/// login, runs again: at most once per 5 minutes instead of on every scene
/// command or web UI load. The stale path re-arms the entry at
/// `now + negative_ttl`, so this is also the retry interval while a stale list
/// is being served.
fn one_click_cache_options() -> CacheGetOptions<'static> {
    CacheGetOptions {
        topic: "undoc-api",
        key: "one-click-shortcuts",
        soft_ttl: ONE_DAY,
        hard_ttl: ONE_WEEK,
        negative_ttl: ONE_CLICK_RETRY_INTERVAL,
        allow_stale: true,
    }
}

/// One Tap-to-Run list request. `unauthorized` is read from the HTTP status
/// before the body is parsed: `http_response_body` turns a non-2xx status into
/// a plain error, so a 401 cannot be recognized afterwards.
struct OneClickFetch {
    unauthorized: bool,
    result: anyhow::Result<Vec<OneClickComponent>>,
}

/// Classify one Tap-to-Run list response into a `OneClickFetch`.
async fn one_click_fetch_from(sent: anyhow::Result<reqwest::Response>) -> OneClickFetch {
    let response = match sent {
        Ok(response) => response,
        Err(err) => {
            return OneClickFetch {
                unauthorized: false,
                result: Err(err),
            }
        }
    };
    let unauthorized = response.status() == reqwest::StatusCode::UNAUTHORIZED;
    let result = http_response_body::<OneClickResponse>(response)
        .await
        .map(|resp| resp.data.components);
    OneClickFetch {
        unauthorized,
        result,
    }
}

/// Compute step for the Tap-to-Run cache entry.
///
/// The login error is flattened into a plain error on purpose. Account login
/// failures for 2FA (454/455) and 5xx carry a `NoCacheError` marker so the
/// `account-info` entry is retried right away; inside this compute step the
/// same marker would make `cache_get` skip the stale fallback and drop every
/// Tap-to-Run scene. The flattened text is the login error's own Display
/// output, which is already redacted.
///
/// An HTTP 401 drops the cached account login so the next attempt signs in
/// fresh, as `get_device_list` already does. A 401 that Govee embeds in a 200
/// body is not acted on here; the stale list is served until `account-info`
/// expires.
async fn fetch_one_clicks_with<L, F, FF, I>(
    login: L,
    fetch: F,
    invalidate_login: I,
) -> anyhow::Result<CacheComputeResult<Vec<OneClickComponent>>>
where
    L: Future<Output = anyhow::Result<Redacted<String>>>,
    F: FnOnce(Redacted<String>) -> FF,
    FF: Future<Output = OneClickFetch>,
    I: FnOnce(),
{
    let token = login
        .await
        .map_err(|err| anyhow::anyhow!("Govee account login for Tap-to-Run failed: {err:#}"))?;
    let fetched = fetch(token).await;
    if fetched.unauthorized {
        invalidate_login();
    }
    Ok(CacheComputeResult::Value(fetched.result?))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedOneClick {
    pub name: String,
    pub entries: Vec<ParsedOneClickEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedOneClickEntry {
    pub topic: Redacted<String>,
    pub msgs: Vec<JsonValue>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
#[serde(rename_all = "camelCase")]
pub struct IotKey {
    pub endpoint: String,
    pub log: String,
    pub p12: Redacted<String>,
    pub p12_pass: Redacted<String>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct LightEffectLibraryResponse {
    pub data: LightEffectLibraryCategoryList,
    pub message: String,
    pub status: u32,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct LightEffectLibraryCategoryList {
    pub categories: Vec<LightEffectCategory>,
    pub support_speed: u8,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct LightEffectCategory {
    pub category_id: u32,
    pub category_name: String,
    pub scenes: Vec<LightEffectScene>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct LightEffectScene {
    pub scene_id: u32,
    pub icon_urls: Vec<String>,
    pub scene_name: String,
    pub analytic_name: String,
    pub scene_type: u32,
    pub scene_code: u32,
    pub scence_category_id: u32,
    pub pop_up_prompt: u32,
    pub scenes_hint: String,
    /// Eg: min/max applicable device version constraints
    pub rule: JsonValue,
    pub light_effects: Vec<LightEffectEntry>,
    pub voice_url: String,
    pub create_time: u64,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct LightEffectEntry {
    pub scence_param_id: u32,
    pub scence_name: String,
    /// base64 encoded
    pub scence_param: String,
    pub scene_code: u16,
    pub special_effect: Vec<JsonValue>,
    pub cmd_version: Option<u32>,
    pub scene_type: u32,
    pub diy_effect_code: Vec<JsonValue>,
    pub diy_effect_str: String,
    pub rules: Vec<JsonValue>,
    pub speed_info: JsonValue,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct OneClickResponse {
    pub data: OneClickComponentList,
    pub message: String,
    pub status: u32,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct OneClickComponentList {
    pub components: Vec<OneClickComponent>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct OneClickComponent {
    pub can_disable: Option<u8>,
    #[serde(deserialize_with = "boolean_int")]
    pub can_manage: bool,

    pub feast_type: Option<u64>,
    #[serde(default)]
    pub feasts: Vec<JsonValue>,

    #[serde(default)]
    pub groups: Vec<JsonValue>,

    pub main_device: Option<JsonValue>,

    pub component_id: u64,
    #[serde(default)]
    pub environments: Vec<JsonValue>,
    pub name: String,
    #[serde(rename = "type")]
    pub component_type: u64,

    pub guide_url: Option<String>,
    pub h5_url: Option<String>,
    pub video_url: Option<String>,

    #[serde(default)]
    pub one_clicks: Vec<OneClick>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct OneClick {
    pub name: String,
    pub plan_type: i64,
    pub preset_id: i64,
    pub preset_state: i64,
    pub siri_engine_id: i64,
    #[serde(rename = "type")]
    pub rule_type: i64,
    pub desc: String,
    #[serde(default)]
    pub exec_rules: Vec<JsonValue>,
    pub group_id: i64,
    pub group_name: String,
    #[serde(default)]
    pub iot_rules: Vec<OneClickIotRule>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct OneClickIotRule {
    pub device_obj: OneClickIotRuleDevice,
    pub rule: Vec<OneClickIotRuleEntry>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct OneClickIotRuleEntry {
    #[serde(deserialize_with = "embedded_json", serialize_with = "as_json")]
    pub blue_msg: JsonValue,
    pub cmd_type: u64,
    #[serde(deserialize_with = "embedded_json", serialize_with = "as_json")]
    pub cmd_val: OneClickIotRuleEntryCmd,
    pub device_type: u32,
    #[serde(deserialize_with = "embedded_json", serialize_with = "as_json")]
    pub iot_msg: JsonValue,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct OneClickIotRuleEntryCmd {
    pub open: Option<u32>,
    pub scenes_code: Option<u16>,
    pub scence_id: Option<u16>,
    pub scenes_str: Option<String>,
    pub scence_param_id: Option<u16>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct OneClickIotRuleDevice {
    pub name: Option<String>,
    pub device: Option<String>,
    pub sku: Option<String>,

    pub topic: Option<Redacted<String>>,

    pub ble_address: Option<String>,
    pub ble_name: Option<String>,
    pub device_splicing_status: u32,
    pub feast_id: u64,
    pub feast_name: String,
    pub feast_type: u64,
    pub goods_type: Option<u64>,
    pub ic: Option<u32>,
    #[serde(rename = "ic_sub_1")]
    pub ic_sub_1: Option<u32>,
    #[serde(rename = "ic_sub_2")]
    pub ic_sub_2: Option<u32>,
    #[serde(deserialize_with = "boolean_int")]
    pub is_feast: bool,
    pub pact_type: Option<u32>,
    pub pact_code: Option<u32>,

    pub settings: Option<JsonValue>,
    pub spec: Option<String>,
    pub sub_device: String,
    pub sub_device_num: u64,
    pub sub_devices: Option<JsonValue>,

    pub version_hard: Option<String>,
    pub version_soft: Option<String>,
    pub wifi_soft_version: Option<String>,
    pub wifi_hard_version: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LoginAccountResponse {
    #[serde(rename = "A")]
    pub a: Redacted<String>,
    #[serde(rename = "B")]
    pub b: Redacted<String>,
    pub account_id: Redacted<u64>,
    /// this is the client id that we passed in
    pub client: Redacted<String>,
    pub is_savvy_user: bool,
    pub refresh_token: Option<Redacted<String>>,
    pub client_name: Option<String>,
    pub push_token: Option<Redacted<String>>,
    pub version_code: Option<String>,
    pub version_name: Option<String>,
    pub sys_version: Option<String>,
    pub token: Redacted<String>,
    pub token_expire_cycle: u32,
    pub topic: Redacted<String>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DevicesResponse {
    pub devices: Vec<DeviceEntry>,
    pub groups: Vec<GroupEntry>,
    pub message: String,
    pub status: u16,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct GroupEntry {
    pub group_id: u64,
    pub group_name: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DeviceEntry {
    pub attributes_id: u32,
    pub device_id: Option<u32>,
    pub device: String,
    pub device_ext: DeviceEntryExt,
    pub device_name: String,
    pub goods_type: u32,
    pub group_id: u64,
    pub pact_code: Option<u32>,
    pub pact_type: Option<u32>,
    pub share: Option<u32>,
    pub sku: String,
    pub spec: String,
    #[serde(deserialize_with = "boolean_int")]
    pub support_scene: bool,
    pub version_hard: String,
    pub version_soft: String,
    pub gid_confirmed: Option<bool>,
}

impl DeviceEntry {
    pub fn device_topic(&self) -> anyhow::Result<&str> {
        self.device_ext
            .device_settings
            .topic
            .as_ref()
            .map(|t| t.as_str())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "device {id} has no topic, is it a BLE-only device?",
                    id = self.device
                )
            })
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DeviceEntryExt {
    #[serde(deserialize_with = "embedded_json", serialize_with = "as_json")]
    pub device_settings: DeviceSettings,
    #[serde(deserialize_with = "embedded_json", serialize_with = "as_json")]
    pub ext_resources: ExtResources,
    #[serde(deserialize_with = "embedded_json", serialize_with = "as_json")]
    pub last_device_data: LastDeviceData,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSettings {
    /// Maybe be absent for BLE devices
    pub wifi_name: Option<String>,
    pub address: Option<String>,
    pub ble_name: Option<String>,
    pub topic: Option<Redacted<String>>,
    pub wifi_mac: Option<String>,
    pub pact_type: Option<u32>,
    pub pact_code: Option<u32>,
    pub dsp_version_soft: Option<JsonValue>,
    pub wifi_soft_version: Option<String>,
    pub wifi_hard_version: Option<String>,
    pub ic: Option<u32>,
    #[serde(rename = "ic_sub_1")]
    pub ic_sub_1: Option<u32>,
    #[serde(rename = "ic_sub_2")]
    pub ic_sub_2: Option<u32>,
    pub secret_code: Option<Redacted<String>>,
    #[serde(deserialize_with = "boolean_int", default)]
    pub boil_water_completed_noti_on_off: bool,
    #[serde(deserialize_with = "boolean_int", default)]
    pub boil_water_exception_noti_on_off: bool,
    #[serde(deserialize_with = "boolean_int", default)]
    pub completion_noti_on_off: bool,
    #[serde(deserialize_with = "boolean_int", default)]
    pub auto_shut_down_on_off: bool,
    #[serde(deserialize_with = "boolean_int", default)]
    pub water_shortage_on_off: bool,
    #[serde(deserialize_with = "boolean_int", default)]
    pub air_quality_on_off: bool,
    pub mcu_soft_version: Option<String>,
    pub mcu_hard_version: Option<String>,
    pub sku: Option<String>,
    pub device: Option<String>,
    pub device_name: Option<String>,
    pub version_hard: Option<String>,
    pub version_soft: Option<String>,
    pub play_state: Option<bool>,
    pub tem_min: Option<i64>,
    pub tem_max: Option<i64>,
    pub tem_warning: Option<bool>,
    pub fah_open: Option<bool>,
    pub tem_cali: Option<i64>,
    pub hum_min: Option<i64>,
    pub hum_max: Option<i64>,
    pub hum_warning: Option<bool>,
    pub hum_cali: Option<i64>,
    pub net_waring: Option<bool>,
    pub upload_rate: Option<i64>,
    pub battery: Option<i64>,
    /// millisecond timestamp
    pub time: Option<u64>,
    pub wifi_level: Option<i64>,

    pub pm25_min: Option<i64>,
    pub pm25_max: Option<i64>,
    pub pm25_warning: Option<bool>,

    /// `{"sub_0": {"name": "Device Name"}}`
    pub sub_devices: Option<JsonValue>,
    pub bd_type: Option<i64>,
    #[serde(deserialize_with = "boolean_int", default)]
    pub filter_expire_on_off: bool,

    /// eg: Glide Hexa. Value is base64 encoded data
    pub shapes: Option<String>,
    pub support_ble_broad_v3: Option<bool>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExtResources {
    pub sku_url: Option<String>,
    pub head_on_img_new: Option<String>,
    pub head_on_img: Option<String>,
    pub head_off_img: Option<String>,
    pub head_off_img_new: Option<String>,
    pub ext: Option<String>,
    pub ic: Option<u32>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LastDeviceData {
    pub online: Option<bool>,
    pub bind: Option<bool>,

    pub tem: Option<i64>,
    pub hum: Option<i64>,
    /// timestamp in milliseconds
    pub last_time: Option<u64>,
    pub avg_day_tem: Option<i64>,
    pub avg_day_hum: Option<i64>,
}

pub fn as_json<S, T>(value: &T, serializer: S) -> Result<S::Ok, S::Error>
where
    T: Serialize,
    S: serde::Serializer,
{
    use serde::ser::Error as _;

    let s = serde_json::to_string(value).map_err(|e| S::Error::custom(format!("{e:#}")))?;

    s.serialize(serializer)
}

pub fn embedded_json<'de, T: DeserializeOwned, D: serde::de::Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    embedded_json_with_policy(deserializer, should_log_sensitive_data())
}

fn embedded_json_with_policy<'de, T: DeserializeOwned, D: serde::de::Deserializer<'de>>(
    deserializer: D,
    allow_sensitive: bool,
) -> Result<T, D::Error> {
    use serde::de::Error as _;
    let s = String::deserialize(deserializer)?;
    from_json_with_policy(if s.is_empty() { "null" } else { &s }, allow_sensitive).map_err(|e| {
        D::Error::custom(format!(
            "{} {e:#} while processing embedded JSON",
            std::any::type_name::<T>()
        ))
    })
}

/// Keys in the account device list whose values grant control of, or
/// identify, the account's AWS IoT channel, or identify the owner's Wi-Fi
/// network and the device hardware: the IoT topic, secret code and tokens
/// (kept in sync with the fields wrapped in `Redacted<..>` on the typed
/// structs above), the Wi-Fi network name, and the Wi-Fi and BLE MAC
/// addresses.
const REDACTED_DEVICE_LIST_KEYS: &[&str] = &[
    "topic",
    "secretCode",
    "token",
    "accountTopic",
    "wifiName",
    "wifiMac",
    "address",
    "bleAddress",
];

/// Printed in place of an embedded-JSON string that does not parse.
const WITHHELD_EMBEDDED_JSON: &str = "<redacted: malformed embedded JSON>";

/// The device id embeds the device's BLE MAC address, and the BLE name ends
/// with the last bytes of the same address. `deviceId` is the account's own
/// numeric id for the device: it carries no address, but it stays the same
/// for the device in every response, so it identifies the device too.
const DEVICE_ID_KEY: &str = "device";
const DEVICE_NUMBER_KEY: &str = "deviceId";
const BLE_NAME_KEY: &str = "bleName";

/// The room a device is in. The id links a device to its entry in `groups`.
const ROOM_ID_KEY: &str = "groupId";

/// A key holds a name given by the account owner (a device, a sub-device, a
/// room, or whatever name-like key Govee adds next) when it is `name` or
/// ends in `Name`. The match is case-sensitive.
const NAME_KEY: &str = "name";
const NAME_KEY_SUFFIX: &str = "Name";

fn is_name_key(key: &str) -> bool {
    key == NAME_KEY || key.ends_with(NAME_KEY_SUFFIX)
}

/// What `build_device_list_dump` returns.
#[derive(Debug)]
pub struct DeviceListDump {
    /// The filtered and redacted document, ready to print.
    pub json: JsonValue,
    /// How many devices are in `json`. With a SKU filter, zero means no
    /// device of that SKU is in the account.
    pub device_count: usize,
}

/// A successful device list response always has a `devices` array, empty
/// for an account with no devices. A body without one, such as an error
/// message that arrived with a 200 status, is rejected here as the typed
/// `get_device_list` rejects it, so that `--sku` never reports it as "no
/// device with this SKU". The body is left out of the error because it has
/// not been redacted.
fn require_devices_array(resp: JsonValue) -> anyhow::Result<JsonValue> {
    if resp.get("devices").is_some_and(JsonValue::is_array) {
        Ok(resp)
    } else {
        anyhow::bail!("the device list response has no devices array")
    }
}

/// Turns a raw account device list into the document `undoc dump-devices`
/// prints. It needs no login, so the command's output can be tested.
///
/// With a SKU, only the devices of that SKU are kept (the comparison
/// ignores letter case) and `groups` is left out, and this happens before
/// anything is redacted: the numbered placeholders then count only the
/// devices that are printed, so their numbers say nothing about the rest of
/// the account. Without a SKU the whole list is kept.
///
/// See `redact_device_list_json` for what is redacted.
pub fn build_device_list_dump(mut raw: JsonValue, sku: Option<&str>) -> DeviceListDump {
    if let Some(sku) = sku {
        if let Some(root) = raw.as_object_mut() {
            root.remove("groups");
        }
        if let Some(devices) = raw.get_mut("devices").and_then(|d| d.as_array_mut()) {
            devices.retain(|device| {
                device
                    .get("sku")
                    .and_then(|s| s.as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case(sku))
            });
        }
    }

    redact_device_list_json(&mut raw);

    let device_count = raw
        .get("devices")
        .and_then(|d| d.as_array())
        .map_or(0, |d| d.len());
    DeviceListDump {
        json: raw,
        device_count,
    }
}

/// Redacts the IoT topic, secret code, tokens, Wi-Fi network name, MAC
/// addresses, device ids (the `device` string and the numeric `deviceId`),
/// BLE names, room ids (`groupId`) and every name (a key that is `name` or
/// ends in `Name`) in a raw device list JSON document, in place, so that
/// `get_device_list_raw` output does not carry the credentials of the
/// account's IoT channel or the identity of the owner's network, hardware,
/// devices and rooms. SKUs, type codes, versions, settings and readings
/// are left in.
///
/// A device id, numeric device id, BLE name, room id or name is replaced by
/// a numbered placeholder (`<redacted: device id 2>`), not a fixed one:
/// within one document the same value gets the same number wherever it
/// appears (the entry itself and the copy inside `deviceSettings`) and
/// different values get different numbers, so entries can still be matched
/// up, and a device still points at its room entry. The numbers follow the
/// order of first appearance and say nothing about the values. Each kind
/// has its own series, and all names share one. Ids are compared without
/// regard to letter case and surrounding spaces; names are compared as
/// written, so `Desk` and `DESK` get different numbers. Null and empty
/// values stay as they are, and so does a room id of `0` (no room).
///
/// The Wi-Fi network name and the BLE name have their own rules above and
/// are not treated as plain names.
///
/// Embedded-JSON string fields (eg: `deviceExt.deviceSettings`) are
/// expanded to objects so the redaction reaches inside them, wherever they
/// sit, including inside arrays. A string that starts like a JSON object or
/// array but does not parse cannot be searched for those keys, so it is
/// withheld whole rather than printed as it is. Other strings are left
/// untouched.
pub fn redact_device_list_json(value: &mut JsonValue) {
    DeviceListRedactor::default().redact(value);
}

#[derive(Default)]
struct DeviceListRedactor {
    device_ids: HashMap<String, usize>,
    device_numbers: HashMap<String, usize>,
    ble_names: HashMap<String, usize>,
    rooms: HashMap<String, usize>,
    names: HashMap<String, usize>,
}

/// Which numbered placeholder `number_identifier` writes.
#[derive(Clone, Copy)]
enum Identifier {
    DeviceId,
    DeviceNumber,
    BleName,
    Room,
    Name,
}

impl DeviceListRedactor {
    fn redact(&mut self, value: &mut JsonValue) {
        match value {
            JsonValue::Object(map) => {
                for (key, child) in map.iter_mut() {
                    if REDACTED_DEVICE_LIST_KEYS.contains(&key.as_str()) {
                        *child = JsonValue::String("<redacted>".to_string());
                    } else if key == DEVICE_ID_KEY {
                        self.number_identifier(child, Identifier::DeviceId);
                    } else if key == DEVICE_NUMBER_KEY {
                        self.number_identifier(child, Identifier::DeviceNumber);
                    } else if key == BLE_NAME_KEY {
                        self.number_identifier(child, Identifier::BleName);
                    } else if key == ROOM_ID_KEY {
                        self.number_identifier(child, Identifier::Room);
                    } else if is_name_key(key) {
                        self.number_identifier(child, Identifier::Name);
                    } else {
                        self.redact(child);
                    }
                }
            }
            JsonValue::Array(items) => {
                for item in items {
                    self.redact(item);
                }
            }
            JsonValue::String(s) => {
                let looks_embedded = matches!(s.trim_start().chars().next(), Some('{' | '['));
                if !looks_embedded {
                    return;
                }
                *value = match serde_json::from_str::<JsonValue>(s) {
                    Ok(mut embedded) => {
                        self.redact(&mut embedded);
                        embedded
                    }
                    Err(_) => JsonValue::String(WITHHELD_EMBEDDED_JSON.to_string()),
                };
            }
            _ => {}
        }
    }

    /// Replaces the value of a device id, numeric device id, BLE name, room
    /// id or name key with its numbered placeholder. Null, boolean and empty
    /// values hold nothing to hide and stay as they are, and so does a room
    /// id of zero (no room); a nested object or array is searched like any
    /// other value.
    fn number_identifier(&mut self, value: &mut JsonValue, kind: Identifier) {
        if matches!(value, JsonValue::Object(_) | JsonValue::Array(_)) {
            self.redact(value);
            return;
        }
        let raw = match &*value {
            JsonValue::Null | JsonValue::Bool(_) => return,
            JsonValue::String(s) if s.trim().is_empty() => return,
            JsonValue::String(s) => s.clone(),
            number => number.to_string(),
        };
        if matches!(kind, Identifier::Room) && is_zero(value) {
            return;
        }
        // The API writes ids in upper case, but a copy in another case is
        // still the same device. A name is compared as written: the owner
        // may have named two things alike but for the letter case.
        let key = match kind {
            Identifier::Name => raw,
            _ => raw.trim().to_ascii_uppercase(),
        };
        let (numbers, what) = match kind {
            Identifier::DeviceId => (&mut self.device_ids, "device id"),
            Identifier::DeviceNumber => (&mut self.device_numbers, "device number"),
            Identifier::BleName => (&mut self.ble_names, "BLE name"),
            Identifier::Room => (&mut self.rooms, "room"),
            Identifier::Name => (&mut self.names, "name"),
        };
        let next = numbers.len() + 1;
        let number = *numbers.entry(key).or_insert(next);
        *value = JsonValue::String(format!("<redacted: {what} {number}>"));
    }
}

/// Whether a value is the number zero or the text `0`.
fn is_zero(value: &JsonValue) -> bool {
    match value {
        JsonValue::Number(n) => n.as_f64() == Some(0.0),
        JsonValue::String(s) => s.trim() == "0",
        _ => false,
    }
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use crate::platform_api::from_json;
    use std::collections::{BTreeMap, BTreeSet};

    /// What the loopback account service answers next.
    #[derive(Clone)]
    pub(crate) struct AccountReplies {
        /// HTTP status and body for the sign-in request.
        pub login: (u16, String),
        /// HTTP status and body for the device list request.
        pub devices: (u16, String),
    }

    pub(crate) const SIGN_IN_NEEDS_2FA: &str = r#"{"status":454,"message":"fixture"}"#;

    pub(crate) fn sign_in_ok() -> String {
        json!({
            "status": 200,
            "message": "fixture",
            "client": {
                "A": "fixture", "B": "fixture", "accountId": 1, "client": "fixture",
                "isSavvyUser": false, "token": "fixture-token", "tokenExpireCycle": 3600,
                "topic": "GA/fixture-account",
            }
        })
        .to_string()
    }

    /// A loopback stand-in for Govee's account service: sign-in, the 2FA
    /// email request and the device list. Returns its address, the replies
    /// (which a test may swap) and the paths requested so far. It runs on
    /// its own thread, so it outlives the runtime of the test that made it.
    pub(crate) fn account_service(
        replies: AccountReplies,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<AccountReplies>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind account fixture");
        let base = format!("http://{}", listener.local_addr().unwrap());
        let replies = std::sync::Arc::new(std::sync::Mutex::new(replies));
        let requested = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let (served, seen) = (replies.clone(), requested.clone());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = vec![];
                let mut buf = [0u8; 4096];
                // Headers, then as much body as Content-Length announces.
                let (head_end, length) = loop {
                    let Ok(read) = stream.read(&mut buf) else {
                        break (0, 0);
                    };
                    if read == 0 {
                        break (0, 0);
                    }
                    request.extend_from_slice(&buf[..read]);
                    if let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..at]).to_ascii_lowercase();
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (at + 4, length);
                    }
                };
                while head_end > 0 && request.len() < head_end + length {
                    match stream.read(&mut buf) {
                        Ok(read) if read > 0 => request.extend_from_slice(&buf[..read]),
                        _ => break,
                    }
                }
                let head = String::from_utf8_lossy(&request);
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                seen.lock().unwrap().push(path.clone());
                let replies = served.lock().unwrap().clone();
                let (status, body) = match path.as_str() {
                    "/account/rest/account/v2/login" => replies.login,
                    "/account/rest/account/v1/verification" => {
                        (200, r#"{"status":200,"message":"fixture"}"#.to_string())
                    }
                    "/device/rest/devices/v1/list" => replies.devices,
                    _ => (404, "{}".to_string()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (base, replies, requested)
    }

    /// Port 1 of this host. Nothing listens there, so a request fails at once.
    pub(crate) const NO_SERVER: &str = "http://127.0.0.1:1";

    /// The shortcut list is missing and nobody is signed in, which is when a
    /// lookup signs in. A test that leaves out its own server must not reach
    /// Govee then.
    #[tokio::test]
    async fn a_test_without_its_own_server_cannot_reach_govee() {
        let _guard = account_cache_guard().await;
        let api = GoveeUndocumentedApi::new("", uuid::Uuid::new_v4().to_string());
        for path in [
            "/account/rest/account/v2/login",
            "/account/rest/account/v1/verification",
            "/device/rest/devices/v1/list",
            "/app/v1/account/iot/key",
        ] {
            assert_eq!(api.endpoint(path), format!("{NO_SERVER}{path}"));
        }
        let shortcuts = api
            .build_one_click_request(&reqwest::Client::new(), "token")
            .unwrap();
        assert_eq!(shortcuts.url().host_str(), Some("127.0.0.1"));

        let err = api.parse_one_clicks().await.unwrap_err();
        assert!(
            format!("{err:#}").contains(&format!("{NO_SERVER}/account/rest/account/v2/login")),
            "the lookup got as far as the sign-in: {err:#}"
        );
        let err = GoveeUndocumentedApi::get_scenes_for_device("TEST-NO-SERVER")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains(NO_SERVER), "{err:#}");
        crate::cache::invalidate_key("undoc-api", "one-click-shortcuts").ok();
        crate::cache::invalidate_key("undoc-api", "scenes-TEST-NO-SERVER").ok();
    }

    /// Tests that use the sign-in or the shortcut list in the process-wide
    /// cache hold this. They start with neither cached.
    pub(crate) async fn account_cache_guard() -> tokio::sync::MutexGuard<'static, ()> {
        static GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let guard = GUARD.lock().await;
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
        crate::cache::invalidate_key("undoc-api", "one-click-shortcuts").ok();
        guard
    }

    fn verification_requests(requested: &std::sync::Mutex<Vec<String>>) -> usize {
        requested
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.ends_with("/verification"))
            .count()
    }

    fn fixture_account() -> GoveeUndocumentedApi {
        // A fresh address each time: the 2FA request window is per account.
        GoveeUndocumentedApi::new(
            format!("{}@example.com", Uuid::new_v4().simple()),
            Uuid::new_v4().to_string(),
        )
    }

    /// Only the sign-in at startup may have Govee email a code. The retry
    /// and the lookups made while serving get the same answer from Govee
    /// and send nothing.
    #[tokio::test]
    async fn only_the_startup_sign_in_requests_a_2fa_email() {
        let _guard = account_cache_guard().await;
        let (base, _replies, requested) = account_service(AccountReplies {
            login: (200, SIGN_IN_NEEDS_2FA.to_string()),
            devices: (500, "{}".to_string()),
        });
        let startup = fixture_account().with_api_base_for_test(base);
        let background = startup.clone().without_verification_requests();

        for _ in 0..3 {
            let err = background
                .login_account()
                .await
                .err()
                .expect("Govee asks for 2FA");
            assert_eq!(classify_2fa_login_error(&err), Some((454, false)));
            let message = format!("{err:#}");
            assert!(message.contains("No email was requested"), "{message}");
            assert!(message.contains("govee_2fa_code"), "{message}");
        }
        assert_eq!(
            verification_requests(&requested),
            0,
            "a background sign-in asks for no email"
        );

        let err = startup
            .login_account()
            .await
            .err()
            .expect("Govee asks for 2FA");
        assert!(format!("{err:#}").contains("requested a code by email"));
        assert_eq!(
            verification_requests(&requested),
            1,
            "the sign-in at startup does"
        );
    }

    #[tokio::test]
    async fn a_background_sign_in_does_not_run_the_email_request() {
        let cache = fresh_cache();
        let api = fixture_account().without_verification_requests();
        let asked = AtomicUsize::new(0);
        let err = api
            .handle_2fa_status(&cache, 454, async {
                asked.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .await
            .unwrap()
            .expect("454 is a 2FA condition");
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert!(err.to_string().contains("No email was requested"));
        // The clone kept for retries keeps the restriction.
        assert!(!api.clone().request_verification_email);
    }

    /// Govee answers a wrong password with HTTP 200 and its own status in
    /// the body. The reason names a rejected sign-in and what to check, not
    /// an answer this version cannot use, and quotes nothing Govee sent.
    #[tokio::test]
    async fn a_sign_in_refused_in_the_body_is_reported_as_rejected() {
        let (base, replies, requested) = account_service(AccountReplies {
            login: (
                200,
                r#"{"status":400,"message":"BODY_SENTINEL for user@example.com"}"#.to_string(),
            ),
            devices: (500, "{}".to_string()),
        });
        let api = fixture_account()
            .with_api_base_for_test(base)
            .without_verification_requests();

        let err = api
            .login_account()
            .await
            .err()
            .expect("Govee refuses the sign-in")
            .context("signing in to the Govee account");
        assert!(
            format!("{err:#}").contains("login response"),
            "the full error still reads as before: {err:#}"
        );
        let reason = govee_failure_reason(&err);
        assert!(
            reason.contains("rejected the account sign-in (status 400)"),
            "{reason}"
        );
        assert!(
            reason.contains("Check the configured email and password"),
            "{reason}"
        );
        assert!(
            !reason.contains("SENTINEL") && !reason.contains("example.com"),
            "{reason}"
        );

        replies.lock().unwrap().login = (200, r#"{"status":429,"message":"fixture"}"#.to_string());
        let err = api.login_account().await.err().expect("Govee throttles");
        let reason = govee_failure_reason(&err);
        assert!(
            reason.contains("limiting sign-ins for this account (status 429)"),
            "{reason}"
        );
        assert!(!reason.contains("password"), "{reason}");
        assert_eq!(verification_requests(&requested), 0);
    }

    pub(crate) fn sign_in_requests(requested: &std::sync::Mutex<Vec<String>>) -> usize {
        requested
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.ends_with("/v2/login"))
            .count()
    }

    /// After one refused sign-in: the client that got the answer, a clone of
    /// it and the client `serve` keeps for retries all send nothing more,
    /// even once Govee would accept the sign-in. A restart, which builds a
    /// new client, signs in again.
    async fn assert_refused_and_not_sent_again(
        api: &GoveeUndocumentedApi,
        base: &str,
        replies: &std::sync::Mutex<AccountReplies>,
        requested: &std::sync::Mutex<Vec<String>>,
        expected_reason: &str,
    ) {
        assert_eq!(sign_in_requests(requested), 1, "the refused sign-in");
        let reason = api.sign_in_refusal().expect("the refusal is remembered");
        assert!(reason.contains(expected_reason), "{reason}");

        replies.lock().unwrap().login = (200, sign_in_ok());
        let kept_for_retries = api.clone().with_code(None).without_verification_requests();
        for client in [api, &api.clone(), &kept_for_retries] {
            let err = client
                .login_account_cached()
                .await
                .err()
                .expect("no sign-in is made");
            assert!(
                format!("{err:#}").contains("not sent again until the bridge is restarted"),
                "{err:#}"
            );
            assert_eq!(govee_failure_reason(&err), reason);
            assert!(err.is::<SignInNotRetried>(), "{err:#}");
        }
        assert_eq!(
            sign_in_requests(requested),
            1,
            "nothing more reached the account service"
        );

        assert_eq!(api.take_refusal_notice().as_deref(), Some(reason.as_str()));
        assert_eq!(
            kept_for_retries.take_refusal_notice(),
            None,
            "the user is told once, whichever client asks"
        );
        assert!(kept_for_retries.sign_in_refusal().is_some());

        // A restart: a new client, and the short record of a failed request
        // has run out.
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
        let restarted = GoveeUndocumentedApi::new(api.email.clone(), api.password.clone())
            .with_api_base_for_test(base);
        restarted
            .login_account_cached()
            .await
            .expect("after a restart the sign-in is sent again");
        assert_eq!(sign_in_requests(requested), 2);
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
    }

    /// A wrong email or password cannot clear by waiting. It is sent once.
    #[tokio::test]
    async fn a_wrong_password_is_not_sent_again() {
        let _guard = account_cache_guard().await;
        let (base, replies, requested) = account_service(AccountReplies {
            login: (200, r#"{"status":400,"message":"fixture"}"#.to_string()),
            devices: (500, "{}".to_string()),
        });
        let api = fixture_account()
            .with_api_base_for_test(base.clone())
            .without_verification_requests();

        let err = api
            .login_account_cached()
            .await
            .err()
            .expect("Govee refuses the sign-in");
        assert!(is_lasting_refusal(&err), "{err:#}");
        assert_refused_and_not_sent_again(
            &api,
            &base,
            &replies,
            &requested,
            "rejected the account sign-in (status 400)",
        )
        .await;
        assert_eq!(verification_requests(&requested), 0);
    }

    /// After a refused sign-in the saved shortcuts are still served, however
    /// old, and the saved copy is not touched.
    #[tokio::test]
    async fn a_refused_sign_in_leaves_the_saved_shortcuts_as_they_are() {
        let _guard = account_cache_guard().await;
        let (base, _replies, requested) = account_service(AccountReplies {
            login: (200, r#"{"status":400,"message":"fixture"}"#.to_string()),
            devices: (500, "{}".to_string()),
        });
        let api = fixture_account().with_api_base_for_test(base);
        assert!(api.login_account_cached().await.is_err());
        assert!(api.sign_in_refusal().is_some());

        let cache = CACHE.load();
        let seeded = seed_stale_one_clicks(&cache).await;
        let saved = || {
            let topic = cache.topic("undoc-api").unwrap();
            topic.get("one-click-shortcuts").unwrap().unwrap().data
        };
        let before = saved();
        let list = api.get_saved_one_click_shortcuts().await.unwrap();
        assert_eq!(list.len(), seeded);
        assert_eq!(saved(), before);
        assert_eq!(sign_in_requests(&requested), 1);
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
        crate::cache::invalidate_key("undoc-api", "one-click-shortcuts").ok();
    }

    /// A 2FA code Govee asks for while the bridge is serving needs a restart
    /// to be emailed. The sign-in is not repeated, and no email is requested.
    #[tokio::test]
    async fn a_required_2fa_code_is_not_asked_for_again() {
        let _guard = account_cache_guard().await;
        let (base, replies, requested) = account_service(AccountReplies {
            login: (200, SIGN_IN_NEEDS_2FA.to_string()),
            devices: (500, "{}".to_string()),
        });
        let api = fixture_account()
            .with_api_base_for_test(base.clone())
            .without_verification_requests();

        let err = api
            .login_account_cached()
            .await
            .err()
            .expect("Govee asks for 2FA");
        assert_eq!(classify_2fa_login_error(&err), Some((454, false)));
        assert!(is_lasting_refusal(&err), "{err:#}");
        assert_refused_and_not_sent_again(
            &api,
            &base,
            &replies,
            &requested,
            "No email was requested",
        )
        .await;
        assert_eq!(verification_requests(&requested), 0);
    }

    /// A configured 2FA code Govee did not accept, at the sign-in at startup
    /// and with either of Govee's two answers. Neither that client nor the
    /// one kept for retries signs in again, with or without the code.
    #[tokio::test]
    async fn a_rejected_2fa_code_is_not_sent_again() {
        for status in [454, 455] {
            let _guard = account_cache_guard().await;
            let (base, replies, requested) = account_service(AccountReplies {
                login: (200, format!(r#"{{"status":{status},"message":"fixture"}}"#)),
                devices: (500, "{}".to_string()),
            });
            let startup = fixture_account()
                .with_api_base_for_test(base.clone())
                .with_code(Some("123456".to_string()));

            let err = startup
                .login_account_cached()
                .await
                .err()
                .expect("Govee refuses the code");
            assert_eq!(classify_2fa_login_error(&err), Some((status, true)));
            assert!(is_lasting_refusal(&err), "{err:#}");
            assert_refused_and_not_sent_again(
                &startup,
                &base,
                &replies,
                &requested,
                "Govee rejected the configured 2FA code",
            )
            .await;
            assert_eq!(
                verification_requests(&requested),
                0,
                "a refused code requests no replacement email"
            );
        }
    }

    /// The account list refuses the token of a sign-in that worked: the next
    /// attempt signs in again, and nobody is told to check the password.
    #[tokio::test]
    async fn a_token_the_account_list_refuses_is_not_used_again() {
        let _guard = account_cache_guard().await;
        for (status, body) in [(401, "{}"), (200, r#"{"status":401,"message":"fixture"}"#)] {
            let (base, _replies, requested) = account_service(AccountReplies {
                login: (200, sign_in_ok()),
                devices: (status, body.to_string()),
            });
            let api = fixture_account().with_api_base_for_test(base);
            for attempt in 1..=2 {
                let account = api.login_account_cached().await.expect("the sign-in works");
                let err = api.get_device_list(&account.token).await.err().unwrap();
                assert_eq!(sign_in_requests(&requested), attempt, "{status} {body}");
                assert_eq!(
                    govee_failure_reason(&err),
                    "Govee's account service refused the request (status 401)."
                );
                assert!(!is_lasting_refusal(&err));
            }
        }
    }

    /// Started again within seconds of a failed sign-in, the bridge does not
    /// repeat it and names no cause it no longer knows.
    #[tokio::test]
    async fn a_sign_in_repeated_at_once_says_that_it_was_not_sent() {
        let _guard = account_cache_guard().await;
        let (base, _replies, requested) = account_service(AccountReplies {
            login: (429, "{}".to_string()),
            devices: (500, "{}".to_string()),
        });
        let api = fixture_account().with_api_base_for_test(base);
        for expected in ["limiting sign-ins", "failed moments ago"] {
            let err = api.login_account_cached().await.err().unwrap();
            let reason = govee_failure_reason(&err);
            assert!(reason.contains(expected), "{reason}");
        }
        assert_eq!(sign_in_requests(&requested), 1);
        assert_eq!(api.sign_in_refusal(), None);
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
    }

    /// The retry is for outages. Whatever may clear on its own is sent again
    /// on the next attempt, is never remembered as a refusal, and the
    /// sign-in works as soon as Govee answers it.
    #[tokio::test]
    async fn an_outage_is_still_retried() {
        let _guard = account_cache_guard().await;
        let (base, replies, requested) = account_service(AccountReplies {
            login: (503, "{}".to_string()),
            devices: (500, "{}".to_string()),
        });
        let api = fixture_account()
            .with_api_base_for_test(base)
            .without_verification_requests();

        let answers = [
            // Govee's service or something in front of it is failing.
            (503, "{}"),
            (502, "<html>Bad Gateway</html>"),
            (200, r#"{"status":500,"message":"fixture"}"#),
            (200, "<html>maintenance</html>"),
            // Throttling ends on its own.
            (429, "{}"),
            (200, r#"{"status":429,"message":"fixture"}"#),
            // An HTTP error status alone does not say who refused what: a
            // proxy or a gateway answers this way too.
            (401, "{}"),
            (403, "<html>Forbidden</html>"),
        ];
        for (attempt, (status, body)) in answers.into_iter().enumerate() {
            replies.lock().unwrap().login = (status, body.to_string());
            // Ten minutes later: the short record of a failed request has
            // run out.
            crate::cache::invalidate_key("undoc-api", "account-info").ok();
            let err = api
                .login_account_cached()
                .await
                .err()
                .expect("the sign-in fails");
            assert!(!is_lasting_refusal(&err), "{status} {body}: {err:#}");
            assert_eq!(api.sign_in_refusal(), None, "{status} {body}");
            assert_eq!(
                sign_in_requests(&requested),
                attempt + 1,
                "{status} {body}: every attempt reaches the account service"
            );
        }

        // Nothing answers at all.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let nowhere = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let offline = fixture_account()
            .with_api_base_for_test(nowhere)
            .without_verification_requests();
        for _ in 0..2 {
            crate::cache::invalidate_key("undoc-api", "account-info").ok();
            let err = offline
                .login_account_cached()
                .await
                .err()
                .expect("nobody is listening");
            assert!(!is_lasting_refusal(&err), "{err:#}");
            assert_eq!(
                govee_failure_reason(&err),
                "Govee's account service could not be reached."
            );
            assert_eq!(offline.sign_in_refusal(), None);
        }

        // Govee is back.
        replies.lock().unwrap().login = (200, sign_in_ok());
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
        api.login_account_cached()
            .await
            .expect("the retry picks the account up");
        assert_eq!(api.take_refusal_notice(), None);
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
    }

    /// Govee adds fields to the account's device list from time to time.
    /// They are ignored in every build.
    #[test]
    fn the_account_device_list_accepts_fields_govee_adds() {
        let mut list: serde_json::Value =
            serde_json::from_str(include_str!("../test-data/undoc-device-list.json")).unwrap();
        list["fixtureAddedField"] = json!(1);
        list["groups"][0]["fixtureAddedField"] = json!(1);
        let entry = &mut list["devices"][0];
        entry["fixtureAddedField"] = json!(1);
        entry["deviceExt"]["fixtureAddedField"] = json!("x");
        for embedded in ["deviceSettings", "extResources", "lastDeviceData"] {
            let mut inner: serde_json::Value =
                serde_json::from_str(entry["deviceExt"][embedded].as_str().unwrap()).unwrap();
            inner["fixtureAddedField"] = json!(true);
            entry["deviceExt"][embedded] = json!(inner.to_string());
        }
        let parsed: DevicesResponse =
            from_json(list.to_string()).expect("added fields do not fail the list");
        assert!(!parsed.devices.is_empty());
    }

    #[test]
    fn the_reason_for_a_failed_sign_in_is_safe_to_log() {
        let two_factor: anyhow::Error = build_2fa_no_request_error().into();
        assert!(govee_failure_reason(&two_factor).contains("No email was requested"));

        let url = reqwest::Url::parse("https://app2.govee.com/login?token=QUERY_SENTINEL").unwrap();
        for (status, expected) in [
            (401, "rejected the account sign-in (HTTP 401)"),
            (503, "account service is failing (HTTP 503)"),
        ] {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            let body = br#"{"message":"no account for user@example.com BODY_SENTINEL"}"#;
            let message = login_http_failure_message_with_policy(&url, status, body, true);
            assert!(
                message.contains("BODY_SENTINEL"),
                "the fixture is not vacuous"
            );
            let err = classify_login_http_error(status.as_u16(), message)
                .context("signing in to the Govee account");
            let reason = govee_failure_reason(&err);
            assert!(reason.contains(expected), "{reason}");
            for secret in ["BODY_SENTINEL", "QUERY_SENTINEL", "example.com"] {
                assert!(!reason.contains(secret), "{reason}");
            }
        }

        let other = anyhow::anyhow!("parsing BODY_SENTINEL for user@example.com");
        let reason = govee_failure_reason(&other);
        assert!(!reason.contains("SENTINEL") && !reason.contains("example.com"));
    }
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::JoinHandle;

    enum TestHttpBody {
        DeclaredLength(usize),
        Chunked(Vec<Vec<u8>>),
    }

    fn spawn_test_http_response(
        status: reqwest::StatusCode,
        body: TestHttpBody,
    ) -> anyhow::Result<(reqwest::Url, JoinHandle<std::io::Result<()>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").context("binding loopback HTTP fixture")?;
        let address = listener
            .local_addr()
            .context("reading loopback fixture address")?;
        let url = reqwest::Url::parse(&format!("http://{address}/login?token=QUERY_SENTINEL"))
            .context("building loopback fixture URL")?;

        let server = std::thread::spawn(move || -> std::io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;

            let mut request = [0_u8; 4096];
            stream.read(&mut request)?;

            let reason = status.canonical_reason().unwrap_or("");
            match body {
                TestHttpBody::DeclaredLength(length) => {
                    write!(
                        stream,
                        "HTTP/1.1 {} {reason}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n",
                        status.as_u16()
                    )?;
                }
                TestHttpBody::Chunked(chunks) => {
                    write!(
                        stream,
                        "HTTP/1.1 {} {reason}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                        status.as_u16()
                    )?;
                    for chunk in chunks {
                        write!(stream, "{:X}\r\n", chunk.len())?;
                        stream.write_all(&chunk)?;
                        stream.write_all(b"\r\n")?;
                    }
                    stream.write_all(b"0\r\n\r\n")?;
                }
            }
            stream.flush()?;
            Ok(())
        });

        Ok((url, server))
    }

    async fn fetch_test_http_response(
        status: reqwest::StatusCode,
        body: TestHttpBody,
    ) -> anyhow::Result<(reqwest::Response, JoinHandle<std::io::Result<()>>)> {
        let (url, server) = spawn_test_http_response(status, body)?;
        let response = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .context("building loopback HTTP client")?
            .get(url)
            .send()
            .await
            .context("fetching loopback HTTP response")?;
        Ok((response, server))
    }

    fn fresh_cache() -> sqlite_cache::Cache {
        let connection = sqlite_cache::rusqlite::Connection::open_in_memory()
            .expect("open in-memory SQLite connection");
        sqlite_cache::Cache::new(
            sqlite_cache::CacheConfig {
                flush_gc_ratio: 1024,
                flush_interval: Duration::from_secs(900),
                max_ttl: None,
            },
            connection,
        )
        .expect("create in-memory cache")
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct EmbeddedNumericValue {
        value: u64,
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct EmbeddedNumericEnvelope {
        #[serde(deserialize_with = "embedded_json_without_sensitive_data")]
        payload: EmbeddedNumericValue,
    }

    fn embedded_json_without_sensitive_data<
        'de,
        T: DeserializeOwned,
        D: serde::de::Deserializer<'de>,
    >(
        deserializer: D,
    ) -> Result<T, D::Error> {
        embedded_json_with_policy(deserializer, false)
    }

    #[test]
    fn embedded_json_error_withholds_rejected_string_value() {
        let embedded = r#"{"value":"EMBEDDED_TOKEN_SENTINEL"}"#;
        let body = format!(r#"{{"payload":{embedded:?}}}"#);
        let error = serde_json::from_str::<EmbeddedNumericEnvelope>(&body)
            .expect_err("embedded string must not deserialize as a numeric value");
        let rendered = format!("{error:#}");

        assert!(!rendered.contains("EMBEDDED_TOKEN_SENTINEL"), "{rendered}");
        assert!(
            rendered.contains("EmbeddedNumericValue JSON Data error"),
            "{rendered}"
        );
        assert!(
            rendered.contains("while processing embedded JSON"),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!(
                "Response body withheld ({} bytes)",
                embedded.len()
            )),
            "{rendered}"
        );
    }

    #[test]
    fn get_device_scenes() {
        let resp: DevicesResponse =
            from_json(include_str!("../test-data/undoc-device-list.json")).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    #[test]
    fn get_one_click() {
        let resp: OneClickResponse =
            from_json(include_str!("../test-data/undoc-one-click.json")).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    fn sample_one_clicks() -> Vec<OneClickComponent> {
        let resp: OneClickResponse =
            from_json(include_str!("../test-data/undoc-one-click.json")).unwrap();
        resp.data.components
    }

    /// Seed a successful list whose soft TTL has already run out, so the next
    /// read recomputes and may fall back to it.
    async fn seed_stale_one_clicks(cache: &sqlite_cache::Cache) -> usize {
        let seeded = sample_one_clicks();
        let count = seeded.len();
        let options = CacheGetOptions {
            soft_ttl: Duration::ZERO,
            ..one_click_cache_options()
        };
        cache_get_inner(cache, options, async {
            Ok::<_, anyhow::Error>(CacheComputeResult::Value(seeded))
        })
        .await
        .expect("seed stale one-click list");
        count
    }

    struct OneClickCalls {
        login: AtomicUsize,
        fetch: AtomicUsize,
        invalidate: AtomicUsize,
    }

    impl OneClickCalls {
        fn new() -> Self {
            Self {
                login: AtomicUsize::new(0),
                fetch: AtomicUsize::new(0),
                invalidate: AtomicUsize::new(0),
            }
        }

        fn counts(&self) -> (usize, usize, usize) {
            (
                self.login.load(Ordering::SeqCst),
                self.fetch.load(Ordering::SeqCst),
                self.invalidate.load(Ordering::SeqCst),
            )
        }
    }

    async fn run_one_click_refresh(
        cache: &sqlite_cache::Cache,
        calls: &OneClickCalls,
        login: anyhow::Result<Redacted<String>>,
        fetched: impl FnOnce() -> OneClickFetch,
    ) -> anyhow::Result<Vec<OneClickComponent>> {
        cache_get_inner(
            cache,
            one_click_cache_options(),
            fetch_one_clicks_with(
                async {
                    calls.login.fetch_add(1, Ordering::SeqCst);
                    login
                },
                |token| {
                    assert_eq!(token.as_str(), "account-token");
                    calls.fetch.fetch_add(1, Ordering::SeqCst);
                    async move { fetched() }
                },
                || {
                    calls.invalidate.fetch_add(1, Ordering::SeqCst);
                },
            ),
        )
        .await
    }

    fn account_token() -> anyhow::Result<Redacted<String>> {
        Ok(Redacted("account-token".to_string()))
    }

    #[tokio::test]
    async fn one_click_2fa_login_failure_keeps_the_stale_list() {
        let cache = fresh_cache();
        let seeded = seed_stale_one_clicks(&cache).await;
        let calls = OneClickCalls::new();
        let login_err = anyhow::Error::from(build_2fa_error(454, false).unwrap());

        let list = run_one_click_refresh(&cache, &calls, Err(login_err), || {
            unreachable!("fetch must not run without a token")
        })
        .await
        .expect("a 2FA login failure must fall back to the stale list");

        assert_eq!(list.len(), seeded);
        assert_eq!(calls.counts(), (1, 0, 0));
    }

    #[tokio::test]
    async fn one_click_no_cache_login_failure_keeps_the_stale_list() {
        let cache = fresh_cache();
        let seeded = seed_stale_one_clicks(&cache).await;
        let calls = OneClickCalls::new();
        let login_err = anyhow::Error::from(NoCacheError(anyhow::anyhow!(
            "Govee login returned HTTP 503"
        )));

        let list = run_one_click_refresh(&cache, &calls, Err(login_err), || {
            unreachable!("fetch must not run without a token")
        })
        .await
        .expect("a NoCacheError login failure must fall back to the stale list");

        assert_eq!(list.len(), seeded);
        assert_eq!(calls.counts(), (1, 0, 0));
    }

    #[tokio::test]
    async fn one_click_http_401_drops_the_account_login_and_keeps_the_stale_list() {
        let cache = fresh_cache();
        let seeded = seed_stale_one_clicks(&cache).await;
        let calls = OneClickCalls::new();

        let list = run_one_click_refresh(&cache, &calls, account_token(), || OneClickFetch {
            unauthorized: true,
            result: Err(anyhow::anyhow!("HTTP 401 Unauthorized")),
        })
        .await
        .expect("an HTTP 401 must fall back to the stale list");

        assert_eq!(list.len(), seeded);
        assert_eq!(calls.counts(), (1, 1, 1));
    }

    #[tokio::test]
    async fn one_click_response_http_401_is_unauthorized() {
        let body = b"{}".to_vec();
        let (response, server) = fetch_test_http_response(
            reqwest::StatusCode::UNAUTHORIZED,
            TestHttpBody::Chunked(vec![body]),
        )
        .await
        .expect("loopback response");
        let fetched = one_click_fetch_from(Ok(response)).await;
        server.join().unwrap().unwrap();

        assert!(fetched.unauthorized);
        assert!(fetched.result.is_err());
    }

    #[tokio::test]
    async fn one_click_response_embedded_401_is_not_unauthorized() {
        let body = br#"{"status":401,"message":"token invalid"}"#.to_vec();
        let (response, server) =
            fetch_test_http_response(reqwest::StatusCode::OK, TestHttpBody::Chunked(vec![body]))
                .await
                .expect("loopback response");
        let fetched = one_click_fetch_from(Ok(response)).await;
        server.join().unwrap().unwrap();

        assert!(!fetched.unauthorized);
        assert!(fetched.result.is_err());
    }

    #[tokio::test]
    async fn one_click_response_send_error_is_not_unauthorized() {
        let fetched = one_click_fetch_from(Err(anyhow::anyhow!("connect timed out"))).await;
        assert!(!fetched.unauthorized);
        assert!(fetched.result.is_err());
    }

    #[tokio::test]
    async fn one_click_embedded_401_does_not_drop_the_account_login() {
        let cache = fresh_cache();
        let seeded = seed_stale_one_clicks(&cache).await;
        let calls = OneClickCalls::new();

        let list = run_one_click_refresh(&cache, &calls, account_token(), || OneClickFetch {
            unauthorized: false,
            result: Err(anyhow::anyhow!("embedded status 401")),
        })
        .await
        .expect("an embedded 401 must fall back to the stale list");

        assert_eq!(list.len(), seeded);
        assert_eq!(calls.counts(), (1, 1, 0));
    }

    #[tokio::test]
    async fn one_click_stale_list_is_not_refreshed_again_within_negative_ttl() {
        let cache = fresh_cache();
        let seeded = seed_stale_one_clicks(&cache).await;
        let calls = OneClickCalls::new();

        let first =
            run_one_click_refresh(&cache, &calls, Err(anyhow::anyhow!("login failed")), || {
                unreachable!("fetch must not run without a token")
            })
            .await
            .expect("stale list");
        let second = cache_get_inner(
            &cache,
            one_click_cache_options(),
            fetch_one_clicks_with(
                async { unreachable!("the re-armed stale entry must be served without a login") },
                |_token| async { unreachable!("no fetch") },
                || unreachable!("no invalidate"),
            ),
        )
        .await
        .expect("re-armed stale list");

        assert_eq!(first.len(), seeded);
        assert_eq!(second.len(), seeded);
        assert_eq!(calls.counts(), (1, 0, 0));
    }

    #[tokio::test]
    async fn one_click_2fa_login_failure_without_prior_list_is_negative_cached() {
        let cache = fresh_cache();
        let calls = OneClickCalls::new();
        let login_err = anyhow::Error::from(build_2fa_error(454, false).unwrap());

        let first = run_one_click_refresh(&cache, &calls, Err(login_err), || {
            unreachable!("fetch must not run without a token")
        })
        .await;
        let second = run_one_click_refresh(&cache, &calls, account_token(), || {
            unreachable!("a negative-cached failure must not refetch")
        })
        .await;

        assert!(first.is_err());
        assert!(second.is_err());
        assert_eq!(calls.counts(), (1, 0, 0));
    }

    #[test]
    fn one_click_request_uses_the_account_token() {
        let api = GoveeUndocumentedApi::new("a@b.com", Uuid::new_v4().to_string())
            .with_api_base_for_test(SERVER);
        let request = api
            .build_one_click_request(&reqwest::Client::new(), "account-token")
            .expect("build request");

        assert_eq!(request.method(), Method::GET);
        assert_eq!(
            request.url().as_str(),
            "https://app2.govee.com/bff-app/v1/exec-plat/home"
        );
        let header = |name: &str| {
            request
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        assert_eq!(
            header("Authorization").as_deref(),
            Some("Bearer account-token")
        );
        assert_eq!(header("clientId").as_deref(), Some(api.client_id.as_str()));
        assert_eq!(header("appVersion").as_deref(), Some(APP_VERSION));
    }

    #[tokio::test]
    async fn invalidate_account_login_removes_the_cached_login() {
        let _guard = account_cache_guard().await;
        let options = || CacheGetOptions {
            topic: "undoc-api",
            key: "account-info",
            soft_ttl: HALF_DAY,
            hard_ttl: HALF_DAY,
            negative_ttl: Duration::from_secs(10),
            allow_stale: false,
        };
        let computed = AtomicUsize::new(0);
        let login = || async {
            computed.fetch_add(1, Ordering::SeqCst);
            Ok::<_, anyhow::Error>(CacheComputeResult::Value("token".to_string()))
        };

        let _: String = cache_get(options(), login()).await.expect("first login");
        let _: String = cache_get(options(), login()).await.expect("cached login");
        assert_eq!(computed.load(Ordering::SeqCst), 1);

        GoveeUndocumentedApi::new("a@b.com", "pw").invalidate_account_login();
        let _: String = cache_get(options(), login()).await.expect("fresh login");
        assert_eq!(computed.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn one_click_retries_once_the_stale_window_has_passed() {
        let cache = fresh_cache();
        let seeded = seed_stale_one_clicks(&cache).await;
        let options = || CacheGetOptions {
            negative_ttl: Duration::ZERO,
            ..one_click_cache_options()
        };
        let logins = AtomicUsize::new(0);
        let failing_refresh = || {
            fetch_one_clicks_with(
                async {
                    logins.fetch_add(1, Ordering::SeqCst);
                    Err(anyhow::anyhow!("login failed"))
                },
                |_token| async { unreachable!("no token") },
                || unreachable!("no invalidate"),
            )
        };

        let first = cache_get_inner(&cache, options(), failing_refresh())
            .await
            .expect("stale list");
        tokio::time::sleep(Duration::from_millis(5)).await;
        let second = cache_get_inner(&cache, options(), failing_refresh())
            .await
            .expect("stale list again");

        assert_eq!(first.len(), seeded);
        assert_eq!(second.len(), seeded);
        assert_eq!(logins.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn one_click_failure_retries_once_the_negative_window_has_passed() {
        let cache = fresh_cache();
        let options = || CacheGetOptions {
            negative_ttl: Duration::ZERO,
            ..one_click_cache_options()
        };
        let logins = AtomicUsize::new(0);
        let failing_refresh = || {
            fetch_one_clicks_with(
                async {
                    logins.fetch_add(1, Ordering::SeqCst);
                    Err(anyhow::anyhow!("login failed"))
                },
                |_token| async { unreachable!("no token") },
                || unreachable!("no invalidate"),
            )
        };

        let first: anyhow::Result<Vec<OneClickComponent>> =
            cache_get_inner(&cache, options(), failing_refresh()).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let second: anyhow::Result<Vec<OneClickComponent>> =
            cache_get_inner(&cache, options(), failing_refresh()).await;

        assert!(first.is_err());
        assert!(second.is_err());
        assert_eq!(logins.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn one_click_success_is_cached() {
        let cache = fresh_cache();
        let calls = OneClickCalls::new();
        let expected = sample_one_clicks().len();

        let first = run_one_click_refresh(&cache, &calls, account_token(), || OneClickFetch {
            unauthorized: false,
            result: Ok(sample_one_clicks()),
        })
        .await
        .expect("successful fetch");
        let second = run_one_click_refresh(&cache, &calls, account_token(), || {
            unreachable!("a fresh entry must be served from the cache")
        })
        .await
        .expect("cached list");

        assert_eq!(first.len(), expected);
        assert_eq!(second.len(), expected);
        assert_eq!(calls.counts(), (1, 1, 0));
    }

    #[tokio::test]
    async fn one_click_failure_without_prior_list_is_negative_cached_for_five_minutes() {
        let cache = fresh_cache();
        let calls = OneClickCalls::new();

        let first = run_one_click_refresh(&cache, &calls, account_token(), || OneClickFetch {
            unauthorized: false,
            result: Err(anyhow::anyhow!("request timed out")),
        })
        .await;
        let second = run_one_click_refresh(&cache, &calls, account_token(), || {
            unreachable!("a negative-cached failure must not refetch")
        })
        .await;

        assert!(first.is_err());
        assert!(second.is_err());
        assert_eq!(calls.counts(), (1, 1, 0));
        assert_eq!(
            one_click_cache_options().negative_ttl,
            Duration::from_secs(300)
        );
    }

    #[tokio::test]
    async fn one_click_response_http_200_returns_components() {
        let body = include_bytes!("../test-data/undoc-one-click.json").to_vec();
        let (response, server) =
            fetch_test_http_response(reqwest::StatusCode::OK, TestHttpBody::Chunked(vec![body]))
                .await
                .expect("loopback response");
        let fetched = one_click_fetch_from(Ok(response)).await;
        server.join().unwrap().unwrap();

        assert!(!fetched.unauthorized);
        assert_eq!(
            fetched.result.expect("a 200 list must parse").len(),
            sample_one_clicks().len()
        );
    }

    #[tokio::test]
    async fn one_click_response_http_500_is_not_unauthorized() {
        let body = b"{}".to_vec();
        let (response, server) = fetch_test_http_response(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            TestHttpBody::Chunked(vec![body]),
        )
        .await
        .expect("loopback response");
        let fetched = one_click_fetch_from(Ok(response)).await;
        server.join().unwrap().unwrap();

        assert!(!fetched.unauthorized);
        assert!(fetched.result.is_err());
    }

    /// A 200 body that is otherwise a valid list but carries an embedded 401
    /// must still fail, so the stale list is served instead of an empty one.
    #[tokio::test]
    async fn one_click_response_well_formed_embedded_401_is_an_error() {
        let body = br#"{"data":{"components":[]},"message":"token invalid","status":401}"#.to_vec();
        let (response, server) =
            fetch_test_http_response(reqwest::StatusCode::OK, TestHttpBody::Chunked(vec![body]))
                .await
                .expect("loopback response");
        let fetched = one_click_fetch_from(Ok(response)).await;
        server.join().unwrap().unwrap();

        assert!(!fetched.unauthorized);
        assert!(fetched.result.is_err());
    }

    #[tokio::test]
    async fn one_click_loopback_http_401_drops_the_login_and_keeps_the_stale_list() {
        let cache = fresh_cache();
        let seeded = seed_stale_one_clicks(&cache).await;
        let calls = OneClickCalls::new();
        let (response, server) = fetch_test_http_response(
            reqwest::StatusCode::UNAUTHORIZED,
            TestHttpBody::Chunked(vec![b"{}".to_vec()]),
        )
        .await
        .expect("loopback response");
        let fetched = one_click_fetch_from(Ok(response)).await;
        server.join().unwrap().unwrap();

        let list = run_one_click_refresh(&cache, &calls, account_token(), || fetched)
            .await
            .expect("an HTTP 401 must fall back to the stale list");

        assert_eq!(list.len(), seeded);
        assert_eq!(calls.counts(), (1, 1, 1));
    }

    #[tokio::test]
    async fn one_click_http_401_without_prior_list_drops_the_login_and_is_negative_cached() {
        let cache = fresh_cache();
        let calls = OneClickCalls::new();

        let first = run_one_click_refresh(&cache, &calls, account_token(), || OneClickFetch {
            unauthorized: true,
            result: Err(anyhow::anyhow!("HTTP 401 Unauthorized")),
        })
        .await;
        let second = run_one_click_refresh(&cache, &calls, account_token(), || {
            unreachable!("a negative-cached failure must not refetch")
        })
        .await;

        assert!(first.is_err());
        assert!(second.is_err());
        assert_eq!(calls.counts(), (1, 1, 1));
    }

    #[tokio::test]
    async fn one_click_login_failure_is_flattened_and_labelled() {
        let cache = fresh_cache();
        let calls = OneClickCalls::new();
        let login_err = anyhow::Error::from(NoCacheError(anyhow::anyhow!(
            "Govee login returned HTTP 503"
        )));

        let err = run_one_click_refresh(&cache, &calls, Err(login_err), || {
            unreachable!("fetch must not run without a token")
        })
        .await
        .expect_err("a login failure without a prior list must fail");
        let second = run_one_click_refresh(&cache, &calls, account_token(), || {
            unreachable!("the flattened failure must be negative-cached")
        })
        .await;

        assert!(err.downcast_ref::<NoCacheError>().is_none());
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("Govee account login for Tap-to-Run failed"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Govee login returned HTTP 503"),
            "{rendered}"
        );
        assert!(second.is_err());
        assert_eq!(calls.counts(), (1, 0, 0));
    }

    #[test]
    fn issue36() {
        let resp: OneClickResponse =
            from_json(include_str!("../test-data/undoc-one-click-issue36.json")).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    #[test]
    fn light_effect_library() {
        let resp: LightEffectLibraryResponse =
            from_json(include_str!("../test-data/light-effect-library-h6072.json")).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    #[test]
    fn issue_14() {
        let resp: DevicesResponse = from_json(include_str!("../test-data/issue14.json")).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    #[test]
    fn issue_21() {
        let resp: DevicesResponse =
            from_json(include_str!("../test-data/undoc-device-list-issue-21.json")).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    // --- 2FA login support ---

    #[test]
    fn login_body_omits_code_when_unset() {
        let api = GoveeUndocumentedApi::new("a@b.com", "pw");
        let body = api.build_login_body();
        assert_eq!(body["email"], "a@b.com");
        assert_eq!(body["password"], "pw");
        assert_eq!(
            body["client"], api.client_id,
            "client field must equal the deterministic client_id derived from email"
        );
        assert!(
            body.get("code").is_none(),
            "code field must be absent when self.code is None: {body}"
        );
    }

    #[test]
    fn login_body_includes_code_when_set() {
        let api = GoveeUndocumentedApi::new("a@b.com", "pw").with_code(Some("123456".to_string()));
        let body = api.build_login_body();
        assert_eq!(body["code"], "123456");
    }

    #[test]
    fn login_body_omits_code_when_explicit_none() {
        let api = GoveeUndocumentedApi::new("a@b.com", "pw").with_code(None);
        let body = api.build_login_body();
        assert!(body.get("code").is_none());
    }

    #[test]
    fn verification_request_has_expected_endpoint_client_id_and_body() {
        let api = GoveeUndocumentedApi::new("a@b.com", Uuid::new_v4().to_string())
            .with_api_base_for_test(SERVER);
        let request = api
            .build_2fa_request(&reqwest::Client::new())
            .build()
            .expect("build verification request");

        assert_eq!(request.method(), Method::POST);
        assert_eq!(
            request.url().as_str(),
            "https://app2.govee.com/account/rest/account/v1/verification"
        );
        assert_eq!(
            request
                .headers()
                .get("clientId")
                .expect("clientId header")
                .to_str()
                .expect("clientId is valid header text"),
            api.client_id
        );

        let body_bytes = request
            .body()
            .and_then(|body| body.as_bytes())
            .expect("JSON request body");
        let body: JsonValue =
            serde_json::from_slice(body_bytes).expect("parse verification request body");
        assert_eq!(body, json!({"type": 8, "email": "a@b.com"}));
    }

    #[test]
    fn classify_454() {
        assert_eq!(
            classify_login_status(br#"{"status":454,"message":"need 2FA"}"#),
            Some(454)
        );
    }

    #[test]
    fn classify_455() {
        assert_eq!(classify_login_status(br#"{"status":455}"#), Some(455));
    }

    #[test]
    fn classify_200() {
        assert_eq!(
            classify_login_status(br#"{"status":200,"client":{}}"#),
            Some(200)
        );
    }

    #[test]
    fn classify_non_json_returns_none() {
        assert_eq!(classify_login_status(b"<html>Bad Gateway</html>"), None);
    }

    #[test]
    fn classify_missing_status_returns_none() {
        assert_eq!(classify_login_status(br#"{"message":"hi"}"#), None);
    }

    #[test]
    fn verification_response_accepts_api_status_200() {
        validate_2fa_verification_response(br#"{"status":200}"#)
            .expect("status 200 must be accepted");
    }

    #[test]
    fn verification_response_rejects_non_200_api_status() {
        let err = validate_2fa_verification_response(br#"{"status":500,"message":"no"}"#)
            .expect_err("non-200 API status must fail");
        assert!(format!("{err:#}").contains("status 500"));
        assert!(
            err.downcast_ref::<VerificationDeliveryUnknown>().is_some(),
            "Govee answered, so delivery is unproven, not disproven: {err:#}"
        );
    }

    #[test]
    fn verification_response_rejects_missing_or_non_numeric_api_status() {
        for body in [
            br#"{"message":"ok"}"#.as_slice(),
            br#"{"status":"200"}"#.as_slice(),
            b"<html>unexpected response</html>".as_slice(),
        ] {
            let err = validate_2fa_verification_response(body)
                .expect_err("invalid verification response must fail");
            assert!(format!("{err:#}").contains("no numeric status"));
            assert!(
                err.downcast_ref::<VerificationDeliveryUnknown>().is_some(),
                "an unreadable response must claim the suppression window: {err:#}"
            );
        }
    }

    /// The rendered error reaches log::warn! verbatim, and the request that
    /// produced the body carried the account email. Truncation bounds length,
    /// not content, so it is not a redaction.
    #[test]
    fn verification_body_is_withheld_from_logged_errors_by_default() {
        let body = br#"{"status":500,"message":"no account for user@example.com"}"#;
        let described = describe_verification_body(body);
        assert!(
            !described.contains("user@example.com"),
            "the account email must not reach a log line: {described}"
        );
        assert!(
            described.contains(&format!("{} bytes", body.len())),
            "the byte count must survive for diagnostics: {described}"
        );
        assert!(
            described.contains("GOVEE_LOG_SENSITIVE_DATA"),
            "the opt-in must be discoverable from the log line: {described}"
        );
    }

    /// Asserts on the composed message, not just the leaf helper, so reverting
    /// the call site to interpolate the body directly fails here.
    #[test]
    fn http_failure_message_withholds_the_response_body() {
        let url =
            reqwest::Url::parse("https://app2.govee.com/account/rest/account/v1/verification")
                .expect("static url must parse");
        let body = br#"{"status":500,"message":"no account for user@example.com"}"#;
        let msg = verification_http_failure_message(&url, reqwest::StatusCode::BAD_GATEWAY, body);
        assert!(
            !msg.contains("user@example.com"),
            "the account email must not reach the logged error: {msg}"
        );
        assert!(msg.contains("502"), "the status must survive: {msg}");
        assert!(
            msg.contains(&format!("{} bytes", body.len())),
            "the byte count must survive: {msg}"
        );
    }

    #[test]
    fn verification_body_cap_counts_accumulated_bytes() {
        assert!(!exceeds_verification_body_cap(
            0,
            MAX_VERIFICATION_BODY_BYTES
        ));
        assert!(exceeds_verification_body_cap(
            0,
            MAX_VERIFICATION_BODY_BYTES + 1
        ));
        // The chunked case the Content-Length check cannot see: many small
        // chunks, each far under the cap, that only overflow in aggregate.
        assert!(!exceeds_verification_body_cap(
            MAX_VERIFICATION_BODY_BYTES - 1,
            1
        ));
        assert!(exceeds_verification_body_cap(
            MAX_VERIFICATION_BODY_BYTES,
            1
        ));
        assert!(
            exceeds_verification_body_cap(usize::MAX, 1),
            "must not wrap"
        );
    }

    #[tokio::test]
    async fn repeated_454_retries_request_one_code_per_account() {
        let cache = fresh_cache();
        let requests = AtomicUsize::new(0);
        let api = GoveeUndocumentedApi::new("a@b.com", "pw");

        for _ in 0..2 {
            let request = api.request_2fa_code_cached(&cache, async {
                requests.fetch_add(1, Ordering::SeqCst);
                Ok::<(), anyhow::Error>(())
            });
            let err = api
                .handle_2fa_status(&cache, 454, request)
                .await
                .expect("verification request succeeds")
                .expect("454 produces a user-facing error");
            assert!(format!("{}", err.0).contains("requested a code by email"));
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "repeated 454 retries must not send duplicate emails"
        );

        let other_api = GoveeUndocumentedApi::new("other@example.com", "pw");
        let request = other_api.request_2fa_code_cached(&cache, async {
            requests.fetch_add(1, Ordering::SeqCst);
            Ok::<(), anyhow::Error>(())
        });
        other_api
            .handle_2fa_status(&cache, 454, request)
            .await
            .expect("second account verification request succeeds")
            .expect("454 produces a user-facing error");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "a different account must use a different request cache entry"
        );
    }

    #[tokio::test]
    async fn configured_code_paths_do_not_request_another_code() {
        let cache = fresh_cache();
        let requests = AtomicUsize::new(0);
        let api = GoveeUndocumentedApi::new("a@b.com", "pw").with_code(Some("1234".to_string()));

        for status in [454, 455] {
            let err = api
                .handle_2fa_status(&cache, status, async {
                    requests.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), anyhow::Error>(())
                })
                .await
                .expect("configured-code status handling succeeds")
                .expect("2FA status produces a user-facing error");
            assert!(format!("{}", err.0).contains("Clear govee_2fa_code"));
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "a rejected configured code must not trigger a replacement email"
        );
    }

    #[tokio::test]
    async fn rejected_configured_code_allows_one_fresh_request_for_454_and_455() {
        for rejected_status in [454, 455] {
            let cache = fresh_cache();
            let requests = AtomicUsize::new(0);
            let unexpected_requests = AtomicUsize::new(0);
            let no_code_api = GoveeUndocumentedApi::new("a@b.com", "pw");

            let initial_request = no_code_api.request_2fa_code_cached(&cache, async {
                requests.fetch_add(1, Ordering::SeqCst);
                Ok::<(), anyhow::Error>(())
            });
            no_code_api
                .handle_2fa_status(&cache, 454, initial_request)
                .await
                .expect("initial verification request succeeds")
                .expect("454 produces a user-facing error");
            assert_eq!(requests.load(Ordering::SeqCst), 1);

            let configured_api =
                GoveeUndocumentedApi::new("a@b.com", "pw").with_code(Some("1234".to_string()));
            configured_api
                .handle_2fa_status(&cache, rejected_status, async {
                    unexpected_requests.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), anyhow::Error>(())
                })
                .await
                .expect("rejected configured-code handling succeeds")
                .expect("rejected 2FA status produces a user-facing error");
            assert_eq!(
                unexpected_requests.load(Ordering::SeqCst),
                0,
                "a rejected login must not send a replacement email"
            );

            for _ in 0..2 {
                let fresh_request = no_code_api.request_2fa_code_cached(&cache, async {
                    requests.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), anyhow::Error>(())
                });
                no_code_api
                    .handle_2fa_status(&cache, 454, fresh_request)
                    .await
                    .expect("fresh verification request succeeds")
                    .expect("454 produces a user-facing error");
                assert_eq!(
                    requests.load(Ordering::SeqCst),
                    2,
                    "first no-code retry must send once; second must use the cache"
                );
            }
        }
    }

    #[tokio::test]
    async fn statuses_other_than_454_do_not_request_a_code() {
        let cache = fresh_cache();
        let requests = AtomicUsize::new(0);
        let api = GoveeUndocumentedApi::new("a@b.com", "pw");

        for status in [200, 455, 500] {
            api.handle_2fa_status(&cache, status, async {
                requests.fetch_add(1, Ordering::SeqCst);
                Ok::<(), anyhow::Error>(())
            })
            .await
            .expect("status handling succeeds");
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "only status 454 without a configured code may request an email"
        );
    }

    #[tokio::test]
    async fn failed_verification_request_still_reports_actionable_2fa_guidance() {
        let cache = fresh_cache();
        let requests = AtomicUsize::new(0);
        let api = GoveeUndocumentedApi::new("a@b.com", "pw");

        let request = api.request_2fa_code_cached(&cache, async {
            requests.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(anyhow::anyhow!("simulated verification request failure"))
        });
        let err = api
            .handle_2fa_status(&cache, 454, request)
            .await
            .expect("a failed code request must not abort 2FA reporting")
            .expect("454 produces a user-facing error");
        let msg = format!("{}", err.0);
        assert!(
            msg.contains("govee_2fa_code"),
            "the user must still be told which setting to fill in: {msg}"
        );
        assert!(
            msg.contains("could not request a code by email"),
            "the user must be told that the email request failed: {msg}"
        );
        assert!(
            !msg.contains("Govee2MQTT requested a code by email"),
            "a failed request must not be reported as successful: {msg}"
        );
        assert!(
            msg.contains("15 minutes"),
            "the code-entry window must remain actionable after a retry succeeds: {msg}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // A proven failure lands in the negative cache, so an outage is not
        // re-hammered on every login.
        let retry = api.request_2fa_code_cached(&cache, async {
            requests.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(anyhow::anyhow!("simulated verification request failure"))
        });
        api.handle_2fa_status(&cache, 454, retry)
            .await
            .expect("a failed code request must not abort 2FA reporting")
            .expect("454 produces a user-facing error");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "a proven request failure must be negatively cached, not retried at once"
        );
    }

    /// A request whose outcome we never learned (timeout, unreadable response)
    /// must claim the suppression window anyway. Retrying would put a second
    /// code in the user's inbox on every restart, and only the newest works.
    #[tokio::test]
    async fn unknown_delivery_outcome_claims_the_suppression_window() {
        let cache = fresh_cache();
        let requests = AtomicUsize::new(0);
        let api = GoveeUndocumentedApi::new("a@b.com", "pw");

        for _ in 0..2 {
            let request = api.request_2fa_code_cached(&cache, async {
                requests.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>(VerificationDeliveryUnknown("simulated timeout".to_string()).into())
            });
            let err = api
                .handle_2fa_status(&cache, 454, request)
                .await
                .expect("an unknown outcome must not abort 2FA reporting")
                .expect("454 produces a user-facing error");
            assert!(
                format!("{}", err.0).contains("requested a code by email"),
                "an unknown delivery outcome must retain the suppression-window guidance"
            );
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "an unknown outcome must suppress the next request like a success"
        );
    }

    /// F13: the defensive wrap in handle_2fa_status is only reachable when a
    /// caller passes a future that did not already go through
    /// request_2fa_code_cached. Exercise it directly so a future caller cannot
    /// silently lose the guidance.
    #[tokio::test]
    async fn raw_request_error_still_yields_the_2fa_message() {
        let cache = fresh_cache();
        let api = GoveeUndocumentedApi::new("a@b.com", "pw");

        let err = api
            .handle_2fa_status(&cache, 454, async {
                Err::<(), _>(anyhow::anyhow!("unwrapped transport failure"))
            })
            .await
            .expect("a raw request error must not abort 2FA reporting")
            .expect("454 produces a user-facing error");
        let msg = format!("{}", err.0);
        assert!(msg.contains("govee_2fa_code"));
        assert!(msg.contains("could not request a code by email"));
        assert!(!msg.contains("Govee2MQTT requested a code by email"));
    }

    #[test]
    fn oversized_response_bodies_are_truncated_before_logging() {
        let body = vec![b'x'; 4096];
        let quoted = truncate_body_for_diagnostics(&body);
        assert!(
            quoted.len() < 700,
            "body must be truncated: {} chars",
            quoted.len()
        );
        assert!(quoted.contains("4096 bytes total"));
        assert_eq!(truncate_body_for_diagnostics(b"short"), "short");
    }

    #[test]
    fn verification_cache_key_ignores_email_case() {
        let lower = GoveeUndocumentedApi::new("user@example.com", "pw");
        let upper = GoveeUndocumentedApi::new("User@Example.com", "pw");
        assert_eq!(
            lower.verification_request_cache_key(),
            upper.verification_request_cache_key(),
            "case variants of one account must share a suppression window"
        );
        assert_ne!(
            lower.client_id, upper.client_id,
            "client_id derivation must stay untouched -- it is Govee's device identity"
        );
        // The key lands in the on-disk cache and in error messages.
        let key = lower.verification_request_cache_key();
        assert!(
            !key.contains("user@") && !key.contains("example.com"),
            "the cache key must not carry the account address in plain text: {key}"
        );
    }

    /// Load-bearing test for the cache-bypass contract: a NoCacheError wrapped
    /// in anyhow::Error MUST round-trip through downcast_ref. cache_get relies
    /// on this exact path to decide whether to skip the negative-cache write.
    #[test]
    fn no_cache_error_downcasts_via_anyhow() {
        let err: anyhow::Error = NoCacheError(anyhow::anyhow!("transient")).into();
        assert!(
            err.downcast_ref::<NoCacheError>().is_some(),
            "NoCacheError must downcast back from anyhow::Error or cache_get cannot detect it"
        );
        assert!(format!("{err:#}").contains("transient"));
    }

    /// Plain anyhow::Error must NOT downcast to NoCacheError. Guards against a
    /// future refactor that accidentally makes everything bypass the cache.
    #[test]
    fn plain_anyhow_error_does_not_downcast_to_no_cache_error() {
        let err: anyhow::Error = anyhow::anyhow!("not a 2FA error");
        assert!(err.downcast_ref::<NoCacheError>().is_none());
    }

    // --- code normalization (R1/R2: whitespace, empty string from CLI/HA) ---

    #[test]
    fn normalize_strips_surrounding_whitespace() {
        assert_eq!(
            normalize_2fa_code(Some("  123456  ".to_string())),
            Some("123456".to_string())
        );
    }

    #[test]
    fn normalize_strips_trailing_newline_from_email_paste() {
        assert_eq!(
            normalize_2fa_code(Some("123456\n".to_string())),
            Some("123456".to_string())
        );
    }

    #[test]
    fn normalize_treats_empty_string_as_none() {
        assert_eq!(normalize_2fa_code(Some(String::new())), None);
    }

    #[test]
    fn normalize_treats_whitespace_only_as_none() {
        assert_eq!(normalize_2fa_code(Some("  \t \n".to_string())), None);
    }

    #[test]
    fn normalize_passes_none_through() {
        assert_eq!(normalize_2fa_code(None), None);
    }

    #[test]
    fn with_code_normalizes_input() {
        let api =
            GoveeUndocumentedApi::new("a@b.com", "pw").with_code(Some("  654321\n".to_string()));
        let body = api.build_login_body();
        assert_eq!(
            body["code"], "654321",
            "with_code must trim whitespace before storing"
        );
    }

    #[test]
    fn with_code_empty_string_does_not_set_code_field() {
        let api = GoveeUndocumentedApi::new("a@b.com", "pw").with_code(Some(String::new()));
        let body = api.build_login_body();
        assert!(
            body.get("code").is_none(),
            "with_code(Some(\"\")) must not set code field; got {body}"
        );
    }

    #[test]
    fn code_is_cleared_after_successful_login_impl() {
        let api = GoveeUndocumentedApi::new("a@b.com", "pw").with_code(Some("123456".into()));
        // Simulate what login_account_impl does on success:
        *api.code.lock().unwrap() = None;
        let body = api.build_login_body();
        assert!(
            body.get("code").is_none(),
            "code must be absent after clearing"
        );
    }

    // --- 2FA error helper (build_2fa_error) ---

    #[test]
    fn build_2fa_error_returns_none_for_success_status() {
        assert!(build_2fa_error(200, false).is_none());
        assert!(build_2fa_error(200, true).is_none());
    }

    #[test]
    fn build_2fa_error_returns_none_for_unrelated_status() {
        assert!(build_2fa_error(401, false).is_none());
        assert!(build_2fa_error(500, true).is_none());
    }

    #[test]
    fn build_2fa_error_454_no_code_confirms_email_request() {
        let err = build_2fa_error(454, false).expect("454 with no code must produce error");
        let msg = format!("{}", err.0);
        assert!(
            msg.contains("requested a code by email"),
            "message must confirm the email request: {msg}"
        );
        assert!(
            !msg.contains("mobile app"),
            "trusted mobile-app login does not request an email: {msg}"
        );
        assert!(
            msg.contains("govee_2fa_code"),
            "user must see the config field name: {msg}"
        );
        assert!(
            msg.contains("15 minutes"),
            "user must see the validity window: {msg}"
        );
    }

    #[test]
    fn build_2fa_error_454_with_code_mentions_expired() {
        let err = build_2fa_error(454, true).expect("454 with code must produce error");
        let msg = format!("{}", err.0);
        assert!(
            msg.contains("expired") || msg.contains("incorrect"),
            "user must understand the code itself was rejected: {msg}"
        );
        assert!(
            msg.contains("Clear govee_2fa_code") && msg.contains("restart without a code"),
            "user must be told how to trigger a fresh request: {msg}"
        );
    }

    #[test]
    fn build_2fa_error_454_messages_differ_by_code_state() {
        let no_code_msg = format!("{}", build_2fa_error(454, false).unwrap().0);
        let with_code_msg = format!("{}", build_2fa_error(454, true).unwrap().0);
        assert_ne!(
            no_code_msg, with_code_msg,
            "454 message must distinguish 'no code yet' from 'code rejected'"
        );
    }

    #[test]
    fn build_2fa_error_455_mentions_invalid_or_expired() {
        let err = build_2fa_error(455, true).expect("455 must produce error");
        let msg = format!("{}", err.0);
        assert!(
            msg.contains("invalid") || msg.contains("expired"),
            "455 message must explain the rejection: {msg}"
        );
        assert!(
            msg.contains("455"),
            "user must see the status code for log searches: {msg}"
        );
    }

    /// 454/455 errors MUST flow through cache_get without being negative-cached.
    /// This is the contract that lets users retry inside the 15-min window.
    #[test]
    fn build_2fa_error_results_downcast_to_no_cache_error_via_anyhow() {
        for (status, code_was_set) in [
            (454_u64, false),
            (454_u64, true),
            (455_u64, false),
            (455_u64, true),
        ] {
            let err = build_2fa_error(status, code_was_set).expect("must produce error");
            let any_err: anyhow::Error = err.into();
            assert!(
                any_err.downcast_ref::<NoCacheError>().is_some(),
                "status {status} error must round-trip as NoCacheError so cache_get bypasses negative cache"
            );
            assert_eq!(
                classify_2fa_login_error(&any_err),
                Some((status, code_was_set)),
                "the live-test probe must see only status and code state"
            );
        }
    }

    #[test]
    fn unrelated_no_cache_error_is_not_classified_as_two_factor() {
        let err: anyhow::Error = NoCacheError(anyhow::anyhow!("transient transport error")).into();
        assert_eq!(classify_2fa_login_error(&err), None);
    }

    // --- HTTP error classification (P2.1: 5xx must bypass negative cache) ---

    #[test]
    fn http_500_classifies_as_no_cache_error() {
        let err = classify_login_http_error(500, "internal".to_string());
        assert!(
            err.downcast_ref::<NoCacheError>().is_some(),
            "5xx must bypass negative cache so transient gateway issues don't slow retries"
        );
    }

    #[test]
    fn http_503_classifies_as_no_cache_error() {
        let err = classify_login_http_error(503, "unavailable".to_string());
        assert!(err.downcast_ref::<NoCacheError>().is_some());
    }

    #[test]
    fn http_599_classifies_as_no_cache_error() {
        // Boundary: highest 5xx still bypasses cache.
        let err = classify_login_http_error(599, "edge".to_string());
        assert!(err.downcast_ref::<NoCacheError>().is_some());
    }

    #[test]
    fn http_403_classifies_as_plain_error_for_short_negative_caching() {
        let err = classify_login_http_error(403, "forbidden".to_string());
        assert!(
            err.downcast_ref::<NoCacheError>().is_none(),
            "4xx is deterministic — short negative cache is fine and avoids hammering"
        );
    }

    #[test]
    fn http_400_classifies_as_plain_error() {
        let err = classify_login_http_error(400, "bad request".to_string());
        assert!(err.downcast_ref::<NoCacheError>().is_none());
    }

    #[test]
    fn http_499_classifies_as_plain_error_just_below_5xx_boundary() {
        // Boundary: highest non-5xx stays on the plain path.
        let err = classify_login_http_error(499, "client closed".to_string());
        assert!(err.downcast_ref::<NoCacheError>().is_none());
    }

    #[test]
    fn http_error_message_propagates_through_classify() {
        let err = classify_login_http_error(502, "bad gateway upstream".to_string());
        assert!(format!("{err:#}").contains("bad gateway upstream"));
    }

    #[test]
    fn login_http_error_withholds_echoed_credentials_by_default() {
        let url = reqwest::Url::parse("https://app2.govee.com/account/rest/account/v1/login")
            .expect("test URL must parse");
        let body = br#"{"email":"EMAIL_SENTINEL@example.com","password":"PASSWORD_SENTINEL"}"#;
        let message = login_http_failure_message_with_policy(
            &url,
            reqwest::StatusCode::UNAUTHORIZED,
            body,
            false,
        );
        let error = classify_login_http_error(401, message);
        let rendered = format!("{error:#}");

        assert!(!rendered.contains("EMAIL_SENTINEL"), "{rendered}");
        assert!(!rendered.contains("PASSWORD_SENTINEL"), "{rendered}");
        assert!(rendered.contains(url.as_str()), "{rendered}");
        assert!(rendered.contains("status 401: Unauthorized"), "{rendered}");
        assert!(
            rendered.contains(&format!("Response body withheld ({} bytes)", body.len())),
            "{rendered}"
        );
    }

    #[test]
    fn login_parse_error_withholds_client_tokens_by_default() {
        let url = reqwest::Url::parse("https://app2.govee.com/account/rest/account/v1/login")
            .expect("test URL must parse");
        let body = br#"{
            "client": {
                "A": "A_SENTINEL",
                "B": "B_SENTINEL",
                "accountId": 42,
                "client": "CLIENT_SENTINEL",
                "isSavvyUser": false,
                "refreshToken": "REFRESH_TOKEN_SENTINEL",
                "token": "TOKEN_SENTINEL",
                "tokenExpireCycle": "PASSWORD_SENTINEL",
                "topic": "TOPIC_SENTINEL"
            },
            "message": "ok",
            "status": 200
        }"#;
        let error = parse_login_response_with_policy(&url, body, false)
            .err()
            .expect("string token expiry must fail to deserialize as u32");
        let rendered = format!("{error:#}");

        for secret in [
            "A_SENTINEL",
            "B_SENTINEL",
            "CLIENT_SENTINEL",
            "REFRESH_TOKEN_SENTINEL",
            "TOKEN_SENTINEL",
            "PASSWORD_SENTINEL",
            "TOPIC_SENTINEL",
        ] {
            assert!(!rendered.contains(secret), "leaked {secret}: {rendered}");
        }
        assert!(rendered.contains(url.as_str()), "{rendered}");
        assert!(
            rendered.contains("LoginResponse JSON Data error"),
            "{rendered}"
        );
        assert!(rendered.contains("line "), "{rendered}");
        assert!(rendered.contains("column "), "{rendered}");
        assert!(
            rendered.contains(&format!("Response body withheld ({} bytes)", body.len())),
            "{rendered}"
        );
    }

    #[test]
    fn login_response_still_parses_when_valid() {
        let url = reqwest::Url::parse("https://app2.govee.com/account/rest/account/v1/login")
            .expect("test URL must parse");
        let body = br#"{
            "client": {
                "A": "a",
                "B": "b",
                "accountId": 42,
                "client": "client-id",
                "isSavvyUser": false,
                "token": "access-token",
                "tokenExpireCycle": 3600,
                "topic": "account-topic"
            },
            "message": "ok",
            "status": 200
        }"#;

        let response = parse_login_response_with_policy(&url, body, false)
            .expect("valid login response must still parse");

        assert_eq!(&**response.client.token, "access-token");
        assert_eq!(response.client.token_expire_cycle, 3600);
    }

    #[test]
    fn login_body_cap_covers_declared_and_accumulated_lengths() {
        assert!(!declared_login_body_exceeds_cap(
            MAX_LOGIN_BODY_BYTES as u64
        ));
        assert!(declared_login_body_exceeds_cap(
            MAX_LOGIN_BODY_BYTES as u64 + 1
        ));

        assert!(!exceeds_login_body_cap(0, MAX_LOGIN_BODY_BYTES));
        assert!(!exceeds_login_body_cap(MAX_LOGIN_BODY_BYTES - 1, 1));
        assert!(exceeds_login_body_cap(MAX_LOGIN_BODY_BYTES - 1, 2));
        assert!(exceeds_login_body_cap(usize::MAX, 1));
    }

    #[tokio::test]
    async fn login_reader_accepts_chunked_body_at_limit() -> anyhow::Result<()> {
        let first_len = MAX_LOGIN_BODY_BYTES / 2;
        let chunks = vec![
            vec![b'a'; first_len],
            vec![b'b'; MAX_LOGIN_BODY_BYTES - first_len],
        ];
        let (response, server) =
            fetch_test_http_response(reqwest::StatusCode::OK, TestHttpBody::Chunked(chunks))
                .await?;

        let result = read_login_response_body(response).await;
        server
            .join()
            .map_err(|_| anyhow::anyhow!("loopback HTTP fixture panicked"))??;
        let (url, status, body) = result.context("accepting a chunked body at the cap")?;

        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(body.len(), MAX_LOGIN_BODY_BYTES);
        assert_eq!(url.path(), "/login");
        Ok(())
    }

    #[tokio::test]
    async fn login_reader_rejects_oversized_declared_5xx_as_no_cache_error() -> anyhow::Result<()> {
        let (response, server) = fetch_test_http_response(
            reqwest::StatusCode::BAD_GATEWAY,
            TestHttpBody::DeclaredLength(MAX_LOGIN_BODY_BYTES + 1),
        )
        .await?;

        let error = read_login_response_body(response)
            .await
            .expect_err("an oversized declared response must be rejected");
        server
            .join()
            .map_err(|_| anyhow::anyhow!("loopback HTTP fixture panicked"))??;
        let rendered = format!("{error:#}");

        assert!(error.downcast_ref::<NoCacheError>().is_some(), "{rendered}");
        assert!(rendered.contains("declared length"), "{rendered}");
        assert!(
            rendered.contains(&(MAX_LOGIN_BODY_BYTES + 1).to_string()),
            "{rendered}"
        );
        assert!(!rendered.contains("QUERY_SENTINEL"), "{rendered}");
        Ok(())
    }

    #[tokio::test]
    async fn login_reader_rejects_oversized_chunked_5xx_as_no_cache_error() -> anyhow::Result<()> {
        let first_len = MAX_LOGIN_BODY_BYTES / 2;
        let chunks = vec![
            vec![b'a'; first_len],
            vec![b'b'; MAX_LOGIN_BODY_BYTES - first_len],
            vec![b'c'],
        ];
        let (response, server) = fetch_test_http_response(
            reqwest::StatusCode::BAD_GATEWAY,
            TestHttpBody::Chunked(chunks),
        )
        .await?;

        let error = read_login_response_body(response)
            .await
            .expect_err("a chunked response crossing the cap must be rejected");
        server
            .join()
            .map_err(|_| anyhow::anyhow!("loopback HTTP fixture panicked"))??;
        let rendered = format!("{error:#}");

        assert!(error.downcast_ref::<NoCacheError>().is_some(), "{rendered}");
        assert!(
            rendered.contains("exceeded the 65536-byte limit"),
            "{rendered}"
        );
        assert!(!rendered.contains("QUERY_SENTINEL"), "{rendered}");
        Ok(())
    }

    #[test]
    fn login_http_redaction_preserves_transient_error_classification() {
        let url = reqwest::Url::parse("https://app2.govee.com/account/rest/account/v1/login")
            .expect("test URL must parse");
        let body = br#"{"password":"PASSWORD_SENTINEL"}"#;
        let message = login_http_failure_message_with_policy(
            &url,
            reqwest::StatusCode::BAD_GATEWAY,
            body,
            false,
        );
        let error = classify_login_http_error(502, message);
        let rendered = format!("{error:#}");

        assert!(error.downcast_ref::<NoCacheError>().is_some());
        assert!(!rendered.contains("PASSWORD_SENTINEL"), "{rendered}");
        assert!(rendered.contains("status 502: Bad Gateway"), "{rendered}");
    }

    // --- DRY refactor: opt_arg_or_env behavior preserved ---

    #[test]
    fn opt_arg_or_env_returns_field_when_set() {
        let field = Some("from-cli".to_string());
        let v = opt_arg_or_env(&field, "NEVER_LOOKED_UP_BECAUSE_FIELD_SET").unwrap();
        assert_eq!(v, Some("from-cli".to_string()));
    }

    #[test]
    fn opt_arg_or_env_returns_none_when_neither_set() {
        let field: Option<String> = None;
        // Use a name unlikely to collide with anything in the environment.
        let v = opt_arg_or_env(&field, "GOVEE_TEST_DEFINITELY_UNSET_VAR_XYZ123").unwrap();
        assert_eq!(v, None);
    }

    #[test]
    fn build_2fa_error_does_not_leak_email_or_response_body() {
        // Defensive contract: error messages are hardcoded strings, never
        // built from server response bodies. If a future refactor adds
        // {raw_body} interpolation here, this test fails as a tripwire.
        for (status, code_set) in [(454_u64, false), (454_u64, true), (455_u64, true)] {
            let msg = format!("{}", build_2fa_error(status, code_set).unwrap().0);
            assert!(
                !msg.contains("@") && !msg.contains("<html"),
                "2FA error message must not contain user email or HTML response body: {msg}"
            );
        }
    }

    // --- UndocApiArguments → api_client wiring ---

    #[test]
    fn api_client_threads_2fa_code_into_login_body() {
        let args = UndocApiArguments {
            govee_email: Some("a@b.com".to_string()),
            govee_password: Some("pw".to_string()),
            govee_2fa_code: Some("987654".to_string()),
            govee_iot_key: PathBuf::from("/tmp/k"),
            govee_iot_cert: PathBuf::from("/tmp/c"),
            amazon_root_ca: PathBuf::from("/tmp/ca"),
        };
        let client = args.api_client().expect("api_client builds");
        let body = client.build_login_body();
        assert_eq!(body["code"], "987654");
        assert_eq!(body["email"], "a@b.com");
    }

    #[test]
    fn api_client_with_no_2fa_code_omits_code_field() {
        let args = UndocApiArguments {
            govee_email: Some("a@b.com".to_string()),
            govee_password: Some("pw".to_string()),
            govee_2fa_code: None,
            govee_iot_key: PathBuf::from("/tmp/k"),
            govee_iot_cert: PathBuf::from("/tmp/c"),
            amazon_root_ca: PathBuf::from("/tmp/ca"),
        };
        let client = args.api_client().expect("api_client builds");
        let body = client.build_login_body();
        assert!(body.get("code").is_none());
    }

    #[test]
    fn api_client_normalizes_2fa_code_with_whitespace() {
        let args = UndocApiArguments {
            govee_email: Some("a@b.com".to_string()),
            govee_password: Some("pw".to_string()),
            govee_2fa_code: Some("  111222\n".to_string()),
            govee_iot_key: PathBuf::from("/tmp/k"),
            govee_iot_cert: PathBuf::from("/tmp/c"),
            amazon_root_ca: PathBuf::from("/tmp/ca"),
        };
        let client = args.api_client().expect("api_client builds");
        let body = client.build_login_body();
        assert_eq!(
            body["code"], "111222",
            "whitespace from email paste must be normalized end-to-end"
        );
    }

    /// Shaped like the H7180 account API entry captured in
    /// <https://github.com/homebridge-plugins/homebridge-govee/issues/684>:
    /// `deviceSettings` is JSON embedded in a string, with the IoT topic
    /// and secret code inside it. The unknown `cookMode` field stands in
    /// for the cooker-specific fields the typed parse would drop — they
    /// are the whole point of the raw dump and must survive redaction.
    #[test]
    fn device_list_redaction_reaches_embedded_json_and_keeps_unknown_fields() {
        let mut value = json!({
            "devices": [{
                "sku": "H7180",
                "goodsType": 152,
                "deviceExt": {
                    "deviceSettings":
                        "{\"topic\":\"GD/abc123\",\"secretCode\":\"sekrit\",\
                         \"cookMode\":3,\"versionSoft\":\"1.00.17\"}",
                    "lastDeviceData": "{\"online\":false}"
                }
            }]
        });

        redact_device_list_json(&mut value);

        let settings = &value["devices"][0]["deviceExt"]["deviceSettings"];
        assert_eq!(settings["topic"], "<redacted>");
        assert_eq!(settings["secretCode"], "<redacted>");
        assert_eq!(settings["cookMode"], 3);
        assert_eq!(settings["versionSoft"], "1.00.17");
        assert_eq!(
            value["devices"][0]["deviceExt"]["lastDeviceData"]["online"],
            false
        );
    }

    /// Only strings encoding a JSON object or array are expanded: version
    /// strings and numeric-looking strings must come through verbatim, or
    /// the dump would misrepresent what Govee actually sent.
    #[test]
    fn device_list_redaction_does_not_mangle_scalar_strings() {
        let mut value = json!({
            "versionHard": "1.02.00",
            "spec": "152",
            "message": "null"
        });

        redact_device_list_json(&mut value);

        assert_eq!(value["versionHard"], "1.02.00");
        assert_eq!(value["spec"], "152");
        assert_eq!(value["message"], "null");
    }

    /// A string that looks like embedded JSON but does not parse (eg: a
    /// truncated `deviceSettings`) cannot be searched for the topic and
    /// secret code, so it is withheld whole instead of printed as it is.
    #[test]
    fn device_list_redaction_withholds_embedded_json_that_does_not_parse() {
        let mut value = json!({
            "devices": [{
                "sku": "H7180",
                "deviceExt": {
                    "deviceSettings":
                        "{\"topic\":\"GD/abc123\",\"secretCode\":\"sekrit\",\"cookMode\":3",
                    "lastDeviceData": "[{\"topic\":\"GD/abc123\"",
                    "extResources": "{\"skuUrl\":\"https://example.invalid/a.png\"}"
                },
                "versionHard": "1.02.00"
            }]
        });

        redact_device_list_json(&mut value);

        let dumped = serde_json::to_string(&value).unwrap();
        assert!(!dumped.contains("GD/abc123"), "topic leaked: {dumped}");
        assert!(!dumped.contains("sekrit"), "secret code leaked: {dumped}");
        let ext = &value["devices"][0]["deviceExt"];
        assert_eq!(ext["deviceSettings"], "<redacted: malformed embedded JSON>");
        assert_eq!(ext["lastDeviceData"], "<redacted: malformed embedded JSON>");
        // Embedded JSON that does parse is still expanded and kept.
        assert_eq!(
            ext["extResources"]["skuUrl"],
            "https://example.invalid/a.png"
        );
        assert_eq!(value["devices"][0]["versionHard"], "1.02.00");
    }

    /// Embedded JSON is not only found under an object key: a string inside
    /// an array is expanded and redacted the same way.
    #[test]
    fn device_list_redaction_reaches_embedded_json_inside_arrays() {
        let mut value = json!({
            "rules": [
                "{\"topic\":\"GD/abc123\",\"keep\":1}",
                "{\"topic\":\"GD/abc123\""
            ]
        });

        redact_device_list_json(&mut value);

        assert_eq!(value["rules"][0]["topic"], "<redacted>");
        assert_eq!(value["rules"][0]["keep"], 1);
        assert_eq!(value["rules"][1], "<redacted: malformed embedded JSON>");
    }

    /// The Wi-Fi network name and the device and Wi-Fi MAC addresses
    /// identify the owner's network and hardware, so they are redacted
    /// like the IoT topic and secret code. SKUs and the fields the raw
    /// dump exists to capture stay in.
    #[test]
    fn device_list_redaction_covers_wifi_name_and_mac_addresses() {
        let mut value = json!({
            "devices": [{
                "sku": "H7180",
                "device": "AA:BB:AA:BB:CC:DD:00:1A",
                "deviceExt": {
                    "deviceSettings":
                        "{\"wifiName\":\"HomeNet\",\"address\":\"AA:BB:CC:DD:00:1A\",\
                         \"wifiMac\":\"AA:BB:CC:DD:EE:FF\",\"cookMode\":3,\
                         \"wifiSoftVersion\":\"2.05.08\"}"
                }
            }]
        });

        redact_device_list_json(&mut value);

        let dumped = serde_json::to_string(&value).unwrap();
        assert!(!dumped.contains("HomeNet"), "Wi-Fi name leaked: {dumped}");
        assert!(
            !dumped.contains("AA:BB:CC:DD:EE:FF"),
            "Wi-Fi MAC leaked: {dumped}"
        );
        let settings = &value["devices"][0]["deviceExt"]["deviceSettings"];
        assert_eq!(settings["wifiName"], "<redacted>");
        assert_eq!(settings["address"], "<redacted>");
        assert_eq!(settings["wifiMac"], "<redacted>");
        assert_eq!(settings["cookMode"], 3);
        assert_eq!(settings["wifiSoftVersion"], "2.05.08");
        assert_eq!(value["devices"][0]["sku"], "H7180");
    }

    /// The account device id embeds the device's BLE MAC address and the
    /// BLE name ends with the last bytes of the same address, so both are
    /// replaced. The replacement is a numbered placeholder rather than a
    /// fixed one: the same device gets the same number wherever its id or
    /// BLE name appears (the entry itself and the copy inside
    /// `deviceSettings`), and different devices get different numbers, so
    /// the dump can still be read entry by entry. An empty id has nothing
    /// to hide and is kept as it is.
    #[test]
    fn device_list_redaction_replaces_device_ids_and_ble_names_with_stable_placeholders() {
        let mut value = json!({
            "devices": [
                {
                    "sku": "H7180",
                    "device": "AA:BB:AA:BB:CC:DD:00:1A",
                    "deviceName": "Rice Cooker",
                    "groupId": 1001,
                    "deviceExt": {
                        "deviceSettings":
                            "{\"device\":\"AA:BB:AA:BB:CC:DD:00:1A\",\
                             \"bleName\":\"Govee_H7180_001A\",\"cookMode\":3}"
                    }
                },
                {
                    "sku": "H6072",
                    "device": "AA:BB:CC:DD:EE:FF:00:11",
                    "deviceName": "Floor Lamp",
                    "deviceExt": {
                        "deviceSettings":
                            "{\"device\":\"aa:bb:cc:dd:ee:ff:00:11\",\
                             \"bleName\":\"Govee_H6072_0011\"}"
                    }
                },
                {
                    "sku": "H6058",
                    "device": "",
                    "deviceName": "Table Lamp",
                    "deviceExt": {
                        "deviceSettings":
                            "{\"device\":\"\",\"bleName\":\"Govee_H6058_163C\"}"
                    }
                }
            ]
        });

        redact_device_list_json(&mut value);

        let dumped = serde_json::to_string(&value).unwrap();
        for leaked in [
            "AA:BB:AA:BB:CC:DD:00:1A",
            "AA:BB:CC:DD:EE:FF:00:11",
            "aa:bb:cc:dd:ee:ff:00:11",
            "Govee_H7180_001A",
            "Govee_H6072_0011",
            "Govee_H6058_163C",
            "001A",
            "0011",
            "163C",
        ] {
            assert!(!dumped.contains(leaked), "{leaked} leaked: {dumped}");
        }

        let first = &value["devices"][0];
        let second = &value["devices"][1];
        let third = &value["devices"][2];
        let first_settings = &first["deviceExt"]["deviceSettings"];
        let second_settings = &second["deviceExt"]["deviceSettings"];
        let third_settings = &third["deviceExt"]["deviceSettings"];

        // The same device matches itself, whatever the letter case of the
        // copy, and differs from the other device.
        assert!(first["device"].as_str().unwrap().starts_with("<redacted"));
        assert_eq!(first["device"], first_settings["device"]);
        assert_eq!(second["device"], second_settings["device"]);
        assert_ne!(first["device"], second["device"]);
        assert!(first_settings["bleName"]
            .as_str()
            .unwrap()
            .starts_with("<redacted"));
        assert_ne!(first_settings["bleName"], second_settings["bleName"]);
        assert_ne!(first_settings["bleName"], first["device"]);

        // An empty id has nothing to hide, and is not made to look like a
        // device shared with another entry.
        assert_eq!(third["device"], "");
        assert_eq!(third_settings["device"], "");
        assert!(third_settings["bleName"]
            .as_str()
            .unwrap()
            .starts_with("<redacted"));

        // Everything else the dump exists to capture stays in. The name and
        // the room are blanked (see the tests below).
        assert_eq!(first["sku"], "H7180");
        assert!(first["deviceName"]
            .as_str()
            .unwrap()
            .starts_with("<redacted: name "));
        assert!(first["groupId"]
            .as_str()
            .unwrap()
            .starts_with("<redacted: room "));
        assert_eq!(first_settings["cookMode"], 3);
    }

    /// The account's numeric `deviceId` is the same for a device in every
    /// response, so it identifies the device even though it holds no
    /// address. It gets a numbered placeholder too, the same number for the
    /// same device wherever it appears, and a different one per device.
    #[test]
    fn device_list_redaction_replaces_the_numeric_device_id() {
        let mut value = json!({
            "devices": [
                {
                    "sku": "H7180",
                    "deviceId": 10000001,
                    "device": "AA:BB:AA:BB:CC:DD:00:1A",
                    "deviceExt": {
                        "deviceSettings": "{\"deviceId\":10000001,\"cookMode\":3}"
                    }
                },
                {
                    "sku": "H6072",
                    "deviceId": 10000002,
                    "device": "AA:BB:CC:DD:EE:FF:00:11"
                },
                {
                    "sku": "H6058",
                    "deviceId": null,
                    "device": ""
                }
            ]
        });

        redact_device_list_json(&mut value);

        let dumped = serde_json::to_string(&value).unwrap();
        for leaked in ["10000001", "10000002"] {
            assert!(!dumped.contains(leaked), "{leaked} leaked: {dumped}");
        }

        let first = &value["devices"][0];
        let second = &value["devices"][1];
        let third = &value["devices"][2];
        assert!(first["deviceId"].as_str().unwrap().starts_with("<redacted"));
        assert_eq!(
            first["deviceId"],
            first["deviceExt"]["deviceSettings"]["deviceId"]
        );
        assert_ne!(first["deviceId"], second["deviceId"]);
        assert_eq!(third["deviceId"], JsonValue::Null);

        // The other fields of the entry are untouched.
        assert_eq!(first["sku"], "H7180");
        assert_eq!(first["deviceExt"]["deviceSettings"]["cookMode"], 3);
    }

    /// Every numbered placeholder in a document, by kind: `<redacted: room 3>`
    /// is number 3 of the kind `room`. It looks inside strings of embedded
    /// JSON too, though a dump has those expanded already.
    fn placeholder_series(value: &JsonValue) -> BTreeMap<String, BTreeSet<usize>> {
        fn walk(value: &JsonValue, found: &mut BTreeMap<String, BTreeSet<usize>>) {
            match value {
                JsonValue::Object(map) => map.values().for_each(|v| walk(v, found)),
                JsonValue::Array(items) => items.iter().for_each(|v| walk(v, found)),
                JsonValue::String(s) => {
                    let inner = s
                        .strip_prefix("<redacted: ")
                        .and_then(|s| s.strip_suffix('>'));
                    if let Some((kind, number)) = inner.and_then(|i| i.rsplit_once(' ')) {
                        if let Ok(number) = number.parse::<usize>() {
                            found.entry(kind.to_string()).or_default().insert(number);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut found = BTreeMap::new();
        walk(value, &mut found);
        found
    }

    /// Every series of placeholders in the document counts 1, 2, 3 and so on
    /// without a gap.
    fn assert_series_start_at_one(value: &JsonValue, what: &str) {
        let series = placeholder_series(value);
        assert!(!series.is_empty(), "{what}: no placeholders at all");
        for (kind, numbers) in series {
            assert_eq!(
                numbers.iter().copied().collect::<Vec<_>>(),
                (1..=numbers.len()).collect::<Vec<_>>(),
                "{what}: the {kind} placeholders do not run from 1 without a gap"
            );
        }
    }

    /// The text of every name in a raw document, and every non-zero room id,
    /// found the way the redaction finds them, embedded JSON included.
    fn names_and_rooms(value: &JsonValue, names: &mut Vec<String>, rooms: &mut Vec<String>) {
        match value {
            JsonValue::Object(map) => {
                for (key, child) in map {
                    let text = match child {
                        JsonValue::String(s) => s.clone(),
                        JsonValue::Number(n) => n.to_string(),
                        _ => String::new(),
                    };
                    if key == "groupId" {
                        if !text.is_empty() && text != "0" {
                            rooms.push(text);
                        }
                    } else if (key == "name" || key.ends_with("Name"))
                        && key != "wifiName"
                        && key != "bleName"
                        && !text.is_empty()
                    {
                        names.push(text);
                    }
                    names_and_rooms(child, names, rooms);
                }
            }
            JsonValue::Array(items) => items
                .iter()
                .for_each(|item| names_and_rooms(item, names, rooms)),
            JsonValue::String(s) if s.starts_with('{') || s.starts_with('[') => {
                if let Ok(embedded) = serde_json::from_str::<JsonValue>(s) {
                    names_and_rooms(&embedded, names, rooms);
                }
            }
            _ => {}
        }
    }

    const ACCOUNT_SAMPLES: [(&str, &str); 3] = [
        (
            "undoc-device-list.json",
            include_str!("../test-data/undoc-device-list.json"),
        ),
        (
            "undoc-device-list-issue-21.json",
            include_str!("../test-data/undoc-device-list-issue-21.json"),
        ),
        ("issue14.json", include_str!("../test-data/issue14.json")),
    ];

    /// Names are blanked wherever they sit: the `name` key of a sub-device,
    /// `deviceName` in the entry and in `deviceSettings`, `groupName`, and a
    /// made-up key that ends in `Name`. The same text gets the same number
    /// everywhere, different text a different one, and text that differs
    /// only in letter case counts as different. Empty, null and missing
    /// names stay as they are, and the Wi-Fi name and BLE name keep their own
    /// rules.
    #[test]
    fn device_list_redaction_replaces_names_with_numbered_placeholders() {
        let mut value = json!({
            "devices": [
                {
                    "sku": "H7180",
                    "deviceName": "Desk",
                    "roomName": "Desk",
                    "deviceExt": {
                        "deviceSettings":
                            "{\"deviceName\":\"Desk\",\"cookMode\":3,\
                             \"wifiName\":\"Desk\",\"bleName\":\"Desk\",\
                             \"subDevices\":{\"sub_0\":{\"name\":\"DESK\"},\
                             \"sub_1\":{\"name\":\"Lamp\"},\"sub_2\":{\"name\":\"\"}}}"
                    }
                },
                {
                    "sku": "H6072",
                    "deviceName": "desk",
                    "groupName": "Lamp"
                },
                {
                    "sku": "H6058",
                    "deviceName": "",
                    "otherName": null
                },
                {
                    "sku": "H6159"
                }
            ]
        });

        redact_device_list_json(&mut value);

        let dumped = serde_json::to_string(&value).unwrap();
        assert!(!dumped.contains("Desk"), "name leaked: {dumped}");
        assert!(!dumped.contains("DESK"), "name leaked: {dumped}");
        assert!(!dumped.contains("desk"), "name leaked: {dumped}");
        assert!(!dumped.contains("Lamp"), "name leaked: {dumped}");

        let first = &value["devices"][0];
        let settings = &first["deviceExt"]["deviceSettings"];
        let name = first["deviceName"].as_str().unwrap();
        assert!(name.starts_with("<redacted: name "), "{name}");
        // Same text, same number, wherever it sits and whatever the key.
        assert_eq!(first["deviceName"], first["roomName"]);
        assert_eq!(first["deviceName"], settings["deviceName"]);
        // Different text, or the same text in another letter case, differs.
        assert_ne!(first["deviceName"], settings["subDevices"]["sub_0"]["name"]);
        assert_ne!(first["deviceName"], value["devices"][1]["deviceName"]);
        assert_ne!(
            settings["subDevices"]["sub_0"]["name"],
            value["devices"][1]["deviceName"]
        );
        assert_ne!(settings["subDevices"]["sub_1"]["name"], first["deviceName"]);
        assert_eq!(
            settings["subDevices"]["sub_1"]["name"],
            value["devices"][1]["groupName"]
        );
        // The Wi-Fi name and the BLE name follow their own rules.
        assert_eq!(settings["wifiName"], "<redacted>");
        assert!(settings["bleName"]
            .as_str()
            .unwrap()
            .starts_with("<redacted: BLE name "));
        // Nothing to hide, nothing changed.
        assert_eq!(settings["subDevices"]["sub_2"]["name"], "");
        assert_eq!(value["devices"][2]["deviceName"], "");
        assert_eq!(value["devices"][2]["otherName"], JsonValue::Null);
        assert!(value["devices"][3].get("deviceName").is_none());
        // What the dump exists to capture is not a name.
        assert_eq!(first["sku"], "H7180");
        assert_eq!(settings["cookMode"], 3);
        assert_series_start_at_one(&value, "names");
    }

    /// `groupId` links a device to its entry in `groups`, so it gets a
    /// numbered placeholder, the same one on both sides. `0` (no room), an
    /// empty value, null and a missing key stay as they are.
    #[test]
    fn device_list_redaction_replaces_room_ids_and_keeps_zero_empty_and_missing() {
        let mut value = json!({
            "devices": [
                {"sku": "H7180", "groupId": 5685477},
                {"sku": "H6072", "groupId": 5685478},
                {"sku": "H6058", "groupId": 5685477},
                {"sku": "H6159", "groupId": "5685477"},
                {"sku": "H6199", "groupId": 0},
                {"sku": "H6200", "groupId": "0"},
                {"sku": "H6201", "groupId": ""},
                {"sku": "H6202", "groupId": null},
                {"sku": "H6203"}
            ],
            "groups": [
                {"groupId": 5685477, "groupName": "Bedroom"},
                {"groupId": 5685478, "groupName": "Family Room"}
            ]
        });

        redact_device_list_json(&mut value);

        let dumped = serde_json::to_string(&value).unwrap();
        for leaked in ["5685477", "5685478", "Bedroom", "Family Room"] {
            assert!(!dumped.contains(leaked), "{leaked} leaked: {dumped}");
        }

        let devices = &value["devices"];
        let groups = &value["groups"];
        let room = devices[0]["groupId"].as_str().unwrap();
        assert!(room.starts_with("<redacted: room "), "{room}");
        // A device points at the placeholder of its room entry, whether the
        // id was written as a number or as a string.
        assert_eq!(devices[0]["groupId"], groups[0]["groupId"]);
        assert_eq!(devices[1]["groupId"], groups[1]["groupId"]);
        assert_eq!(devices[2]["groupId"], groups[0]["groupId"]);
        assert_eq!(devices[3]["groupId"], groups[0]["groupId"]);
        assert_ne!(groups[0]["groupId"], groups[1]["groupId"]);
        assert_ne!(groups[0]["groupName"], groups[1]["groupName"]);
        // No room, empty, null and missing stay.
        assert_eq!(devices[4]["groupId"], 0);
        assert_eq!(devices[5]["groupId"], "0");
        assert_eq!(devices[6]["groupId"], "");
        assert_eq!(devices[7]["groupId"], JsonValue::Null);
        assert!(devices[8].get("groupId").is_none());
        assert_series_start_at_one(&value, "rooms");
    }

    /// The three account samples in `test-data` hold 161 device names, 8
    /// sub-device names and 16 room names, and room ids. None of them is in
    /// the dump, and a device with a room still points at the placeholder of
    /// the matching room entry.
    #[test]
    fn device_list_dump_of_the_samples_has_no_names_and_no_room_ids() {
        let mut with_room = 0;
        for (file, text) in ACCOUNT_SAMPLES {
            let raw: JsonValue = serde_json::from_str(text).unwrap();
            let (mut names, mut rooms) = (vec![], vec![]);
            names_and_rooms(&raw, &mut names, &mut rooms);
            assert!(!names.is_empty() && !rooms.is_empty(), "{file}: no data");

            let dump = build_device_list_dump(raw.clone(), None);
            let dumped = serde_json::to_string(&dump.json).unwrap();
            for name in &names {
                assert!(!dumped.contains(name.as_str()), "{file}: {name} leaked");
            }
            for room in &rooms {
                assert!(
                    !dumped.contains(room.as_str()),
                    "{file}: room {room} leaked"
                );
            }
            assert_eq!(dump.device_count, raw["devices"].as_array().unwrap().len());

            // Every device points at the placeholder of its room entry.
            let mut placeholder_of_room = HashMap::new();
            for (before, after) in raw["groups"]
                .as_array()
                .unwrap()
                .iter()
                .zip(dump.json["groups"].as_array().unwrap())
            {
                let placeholder = after["groupId"].as_str().unwrap();
                assert!(placeholder.starts_with("<redacted: room "), "{file}");
                assert!(after["groupName"]
                    .as_str()
                    .unwrap()
                    .starts_with("<redacted: name "));
                placeholder_of_room.insert(before["groupId"].to_string(), placeholder);
            }
            let distinct_placeholders = placeholder_of_room
                .values()
                .copied()
                .collect::<std::collections::HashSet<&str>>()
                .len();
            assert_eq!(
                distinct_placeholders,
                raw["groups"].as_array().unwrap().len(),
                "{file}: two rooms share a placeholder"
            );
            for (before, after) in raw["devices"]
                .as_array()
                .unwrap()
                .iter()
                .zip(dump.json["devices"].as_array().unwrap())
            {
                if before["groupId"] == 0 {
                    assert_eq!(after["groupId"], 0, "{file}");
                } else {
                    with_room += 1;
                    let expected = placeholder_of_room[&before["groupId"].to_string()];
                    assert_eq!(after["groupId"], expected, "{file}");
                }
            }
            assert_series_start_at_one(&dump.json, file);
        }
        // issue14.json has rooms but no device in one; the other two do.
        assert!(with_room > 0, "no sample device has a room");
    }

    /// With a SKU the dump holds only that model, matched without regard to
    /// letter case, and no `groups`. The filter runs before the redaction, so
    /// the numbers count only the printed devices: the 23 H5080 entries of
    /// the large sample number 1 to 23, not their place in the whole
    /// account.
    #[test]
    fn device_list_dump_with_a_sku_keeps_only_that_model_and_numbers_from_one() {
        let raw: JsonValue = serde_json::from_str(ACCOUNT_SAMPLES[1].1).unwrap();
        let in_account = |sku: &str| {
            raw["devices"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|d| d["sku"] == sku)
                .count()
        };
        assert_eq!(in_account("H5080"), 23);
        assert!(raw.get("groups").is_some());

        for spelling in ["H5080", "h5080"] {
            let dump = build_device_list_dump(raw.clone(), Some(spelling));
            let devices = dump.json["devices"].as_array().unwrap();
            assert_eq!(dump.device_count, 23, "{spelling}");
            assert_eq!(devices.len(), 23, "{spelling}");
            assert!(devices.iter().all(|d| d["sku"] == "H5080"), "{spelling}");
            assert!(dump.json.get("groups").is_none(), "{spelling}");
            // Everything else at the top level is kept.
            assert_eq!(dump.json["status"], raw["status"], "{spelling}");

            let series = placeholder_series(&dump.json);
            assert_eq!(
                series["device id"],
                (1..=23).collect::<BTreeSet<_>>(),
                "{spelling}: the ids are numbered over the whole account"
            );
            assert_series_start_at_one(&dump.json, spelling);
        }

        // Another model has its own numbers, again from 1.
        let h6008 = build_device_list_dump(raw.clone(), Some("H6008"));
        assert_eq!(h6008.device_count, in_account("H6008"));
        assert_series_start_at_one(&h6008.json, "H6008");
    }

    /// A SKU nobody has gives an empty list, a count of zero for the
    /// command's note on stderr, and no `groups`. Without a SKU the whole
    /// list stays, `groups` included.
    #[test]
    fn device_list_dump_reports_when_no_device_has_the_sku() {
        let raw: JsonValue = serde_json::from_str(ACCOUNT_SAMPLES[0].1).unwrap();

        let none = build_device_list_dump(raw.clone(), Some("H7180"));
        assert_eq!(none.device_count, 0);
        assert_eq!(none.json["devices"], json!([]));
        assert!(none.json.get("groups").is_none());

        let all = build_device_list_dump(raw.clone(), None);
        assert_eq!(all.device_count, 10);
        assert_eq!(all.json["groups"].as_array().unwrap().len(), 3);
    }

    /// A response body without a `devices` array is an error, not an
    /// account with no matching device. An empty array is still valid, and
    /// the error does not repeat the unredacted body.
    #[test]
    fn raw_device_list_needs_a_devices_array_which_may_be_empty() {
        for body in [
            json!({"status": 200, "message": "ok"}),
            json!({"message": "token abc123 expired"}),
            json!({"devices": null}),
            json!({"devices": {}}),
            json!({"devices": "none"}),
            json!([]),
            JsonValue::Null,
        ] {
            let err = require_devices_array(body.clone()).unwrap_err().to_string();
            assert_eq!(err, "the device list response has no devices array");
        }

        let empty = json!({"devices": []});
        assert_eq!(require_devices_array(empty.clone()).unwrap(), empty);
        let sample: JsonValue = serde_json::from_str(ACCOUNT_SAMPLES[0].1).unwrap();
        assert_eq!(require_devices_array(sample.clone()).unwrap(), sample);

        // An account with no devices passes the check and reports no match.
        let none = build_device_list_dump(require_devices_array(empty).unwrap(), Some("H7180"));
        assert_eq!(none.device_count, 0);
    }
}
