//! Gemini on a personal Google AI Ultra plan, for apps in Google's eligible-apps pilot
//! (<https://aistudio.google.com/docs/google-ai-plan-in-other-apps>): sign-in with refresh tokens
//! bound to a device key (DPoP, RFC 9449), and the Interactions API's per-user quota endpoint.
//!
//! Google ties the sign-in to an approved app's OAuth client. Silo has none yet, so the user gives
//! one when signing in ([`save_client`]): it is kept in the state directory and, for refreshes,
//! with the credential it signed in. None ships in the code.
use super::convert;
use crate::{
    CallCx, Effort, ErrorClass, EventStream, LlmError, Model, ModelInfo, Reasoning, Request,
    auth::{
        Credential, CredentialSource,
        flows::{self, Callback, CodeGrant, CustomTokens, Cx, Port, Refresh, Rotation, SubscriptionSpec},
        now_ms,
        oauth::{self, Reply, TokenEncoding, TokenResponse},
    },
    http::{HttpClient, RetryPolicy, byte_stream_with_idle_timeout, classify_status, network, parse_duration, provider_message, wait_to_retry},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use reqwest::header::{HeaderMap, HeaderValue};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

pub const PROVIDER: &str = "google-ai-plan";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const QUOTA_SCOPE: &str = "https://www.googleapis.com/auth/generative-language.peruserquota";
const EXPIRED: &str = "Google sign-in expired. Sign in again.";

pub static SPEC: SubscriptionSpec = SubscriptionSpec {
    provider: PROVIDER,
    api_key: false,
    // The user's (`client`).
    client_id: "",
    client_secret: None,
    authorize: "https://accounts.google.com/o/oauth2/v2/auth",
    console: None,
    token: TOKEN_URL,
    scopes: &["openid", "email", "profile", QUOTA_SCOPE],
    // Without fresh consent Google may send no refresh token.
    params: &[("access_type", "offline"), ("prompt", "consent")],
    nonce: true,
    callbacks: &[Callback::Loopback { host: "127.0.0.1", port: Port::Any, path: "/oauth2callback" }],
    device: None,
    headers: None,
    exchange_encoding: TokenEncoding::Form,
    exchange_state: false,
    refresh: Refresh {
        encoding: TokenEncoding::Form,
        rotation: Rotation::Keep,
        rejected: flows::rejected_on_invalid_grant,
        rejected_message: Some(EXPIRED),
    },
    tokens: Some(CustomTokens {
        exchange: |cx, grant| {
            Box::pin(async move {
                let client = client(cx.dir).ok_or_else(no_client)?;
                client.at(TOKEN_URL).exchange(cx.client, &grant).await
            })
        },
        refresh: |cx: Cx<'_>, previous| {
            Box::pin(async move {
                let Credential::OAuth { extra, .. } = previous else { return Err(key_error()) };
                // The client that signed in: a refresh token works with no other.
                let client: UserClient = serde_json::from_value(extra["client"].clone()).map_err(|_| key_error())?;
                client.at(TOKEN_URL).refresh(cx.client, previous).await
            })
        },
    }),
    credential: flows::plain_credential,
    finish: None,
    plan: |_| Some("AI Ultra".into()),
};

/// A P-256 key pair kept with the credential (`extra.dpop_key`, PKCS#8 in base64url).
struct DeviceKey {
    pair: EcdsaKeyPair,
    pkcs8: String,
}
fn key_error() -> LlmError {
    LlmError::new(ErrorClass::Auth, EXPIRED)
}
impl DeviceKey {
    fn generate() -> Result<Self, LlmError> {
        let document = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .map_err(|_| LlmError::new(ErrorClass::Other, "couldn't create a device key"))?;
        Self::load(&B64.encode(document.as_ref()))
    }
    fn load(pkcs8: &str) -> Result<Self, LlmError> {
        let bytes = B64.decode(pkcs8).map_err(|_| key_error())?;
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &bytes, &SystemRandom::new()).map_err(|_| key_error())?;
        Ok(Self { pair, pkcs8: pkcs8.into() })
    }
    /// A signed proof for a POST to `url`.
    fn proof(&self, url: &str, jti: &str, iat: u64, nonce: Option<&str>) -> Result<String, LlmError> {
        // An uncompressed point: 0x04, then x and y, 32 bytes each.
        let point = self.pair.public_key().as_ref();
        let jwk = json!({"kty":"EC","crv":"P-256","x":B64.encode(&point[1..33]),"y":B64.encode(&point[33..65])});
        let mut claims = json!({"jti":jti,"htm":"POST","htu":url,"iat":iat});
        if let Some(nonce) = nonce {
            claims["nonce"] = json!(nonce);
        }
        let header = json!({"typ":"dpop+jwt","alg":"ES256","jwk":jwk});
        let signing = format!("{}.{}", B64.encode(header.to_string()), B64.encode(claims.to_string()));
        let signature = self
            .pair
            .sign(&SystemRandom::new(), signing.as_bytes())
            .map_err(|_| LlmError::new(ErrorClass::Other, "couldn't sign with the device key"))?;
        Ok(format!("{signing}.{}", B64.encode(signature.as_ref())))
    }
}

/// The OAuth client and where it gets tokens.
struct Client<'a> {
    id: &'a str,
    secret: &'a str,
    token: &'a str,
}

/// The OAuth client the user gave (`<state>/google-ai-plan.json`, readable by them only).
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct UserClient {
    pub client_id: String,
    pub client_secret: String,
}
impl UserClient {
    fn at<'a>(&'a self, token: &'a str) -> Client<'a> {
        Client { id: &self.client_id, secret: &self.client_secret, token }
    }
}
const CLIENT_FILE: &str = "google-ai-plan.json";
fn no_client() -> LlmError {
    LlmError::new(ErrorClass::InvalidRequest, "Google AI Ultra needs a Google OAuth client ID and secret")
}
/// The saved client.
#[must_use]
pub fn client(dir: &Path) -> Option<UserClient> {
    serde_json::from_slice(&std::fs::read(dir.join(CLIENT_FILE)).ok()?).ok()
}
/// Save the client to sign in with. An empty `secret` keeps the saved one of the same id.
/// # Errors
/// An id that isn't Google's, a missing secret, or a failed write.
pub fn save_client(dir: &Path, id: &str, secret: &str) -> Result<(), LlmError> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let (id, secret) = (id.trim(), secret.trim());
    let invalid = |message: &str| LlmError::new(ErrorClass::InvalidRequest, message);
    if !id.ends_with(".apps.googleusercontent.com") || id.contains(char::is_whitespace) {
        return Err(invalid("A Google client ID ends in .apps.googleusercontent.com"));
    }
    if secret.is_empty() {
        return if client(dir).is_some_and(|c| c.client_id == id) { Ok(()) } else { Err(invalid("Enter the client secret")) };
    }
    let text = serde_json::to_vec(&UserClient { client_id: id.into(), client_secret: secret.into() }).unwrap_or_default();
    let write = || {
        std::fs::create_dir_all(dir)?;
        let temp = dir.join(format!(".{CLIENT_FILE}-{}.tmp", rand::random::<u64>()));
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?.write_all(&text)?;
        std::fs::rename(&temp, dir.join(CLIENT_FILE))
    };
    write().map_err(|e: std::io::Error| LlmError::new(ErrorClass::Other, format!("Google client: {e}")))
}

fn auth_error(message: &str) -> LlmError {
    LlmError::new(ErrorClass::Auth, message)
}
fn oauth_error(reply: &Reply) -> Option<String> {
    serde_json::from_str::<Value>(&reply.body).ok()?["error"].as_str().map(Into::into)
}
fn header<'a>(reply: &'a Reply, name: &str) -> Option<&'a str> {
    reply.headers.get(name)?.to_str().ok()
}
/// A failed token request. Only a dead grant is an auth error, so an outage never signs the user out.
fn token_failure(reply: &Reply) -> LlmError {
    match oauth_error(reply).as_deref() {
        Some("invalid_grant" | "unauthorized_client") => auth_error(EXPIRED),
        _ => {
            let error = reply.error();
            let class = if error.class == ErrorClass::Auth { ErrorClass::Other } else { error.class };
            LlmError { class, message: format!("Google sign-in failed: {}", provider_message(&reply.body)), ..error }
        }
    }
}

impl Client<'_> {
    async fn post(&self, http: &reqwest::Client, fields: &[(&str, &str)], proof: &str) -> Result<Reply, LlmError> {
        let mut form: BTreeMap<String, String> = fields.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        form.extend([("client_id".into(), self.id.into()), ("client_secret".into(), self.secret.into())]);
        let mut headers = HeaderMap::new();
        headers.insert("dpop", HeaderValue::from_str(proof).map_err(|_| auth_error("invalid device proof"))?);
        oauth::post(http, self.token, &form, TokenEncoding::Form, &headers).await
    }

    async fn exchange(&self, http: &reqwest::Client, grant: &CodeGrant<'_>) -> Result<Credential, LlmError> {
        let key = DeviceKey::generate()?;
        // Google wants the code's hash as this proof's id.
        let jti = B64.encode(Sha256::digest(grant.code.as_bytes()));
        let proof = key.proof(self.token, &jti, now_ms() / 1000, None)?;
        let fields =
            [("grant_type", "authorization_code"), ("code", grant.code), ("code_verifier", grant.verifier), ("redirect_uri", grant.redirect)];
        let reply = self.post(http, &fields, &proof).await?;
        if !reply.status.is_success() {
            return Err(token_failure(&reply));
        }
        let token = oauth::parse_token(&reply.body)?;
        let refresh = token.refresh.clone().ok_or_else(|| auth_error("Google didn't return a refresh token. Sign in again."))?;
        if !token.raw["scope"].as_str().is_some_and(|s| s.split(' ').any(|s| s == QUOTA_SCOPE)) {
            return Err(auth_error("Google didn't grant access to your plan. Sign in again and approve access."));
        }
        let claims = self.identity(&token, grant.nonce).ok_or_else(|| auth_error("Google returned an unexpected identity. Sign in again."))?;
        let credential = Credential::OAuth {
            access: token.access.clone(),
            refresh,
            expires_at_ms: flows::expires_at_ms(&token),
            account_id: claims["sub"].as_str().map(Into::into),
            extra: json!({"email":claims["email"],"dpop_key":key.pkcs8,"client":{"client_id":self.id,"client_secret":self.secret}}),
        };
        // Refresh once now, so a bad key or proof fails here and not in an hour.
        self.refresh(http, &credential).await
    }

    /// The id token's claims, when they are for this client and sign-in. It came straight from
    /// Google over TLS, so its signature needs no check (OpenID Connect Core 3.1.3.7).
    fn identity(&self, token: &TokenResponse, nonce: &str) -> Option<Value> {
        let claims = flows::jwt_claims(token.id_token.as_deref()?)?;
        let issuer = matches!(claims["iss"].as_str(), Some("https://accounts.google.com" | "accounts.google.com"));
        let live = claims["exp"].as_u64()?.saturating_add(60) > now_ms() / 1000;
        (issuer && live && claims["aud"] == self.id && claims["nonce"] == nonce && claims["sub"].is_string()).then_some(claims)
    }

    async fn refresh(&self, http: &reqwest::Client, previous: &Credential) -> Result<Credential, LlmError> {
        let Credential::OAuth { refresh, account_id, extra, .. } = previous else { return Err(key_error()) };
        let key = DeviceKey::load(extra["dpop_key"].as_str().ok_or_else(key_error)?)?;
        let fields = [("grant_type", "refresh_token"), ("refresh_token", refresh.as_str())];
        let mut nonce = extra["dpop_nonce"].as_str().map(String::from);
        let mut server_time = None;
        let mut reply;
        let mut attempt = 0;
        loop {
            let iat = server_time.unwrap_or_else(|| now_ms() / 1000);
            reply = self.post(http, &fields, &key.proof(self.token, &oauth::random_state(), iat, nonce.as_deref())?).await?;
            attempt += 1;
            let fresh = header(&reply, "dpop-nonce").map(String::from);
            // Each is fixed once, in either order: a missing or old nonce, and a clock that is off.
            match oauth_error(&reply).as_deref() {
                Some("use_dpop_nonce") if attempt < 3 && fresh.is_some() && fresh != nonce => nonce = fresh,
                Some("invalid_dpop_proof") if attempt < 3 && server_time.is_none() => {
                    server_time = header(&reply, "date")
                        .and_then(|d| httpdate::parse_http_date(d).ok())
                        .and_then(|d| d.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs());
                    if server_time.is_none() {
                        break;
                    }
                }
                _ => {
                    nonce = fresh.or(nonce);
                    break;
                }
            }
        }
        if !reply.status.is_success() {
            return Err(token_failure(&reply));
        }
        let token = oauth::parse_token(&reply.body)?;
        let mut extra = extra.clone();
        extra["dpop_nonce"] = json!(nonce);
        Ok(Credential::OAuth {
            refresh: token.refresh.clone().unwrap_or_else(|| refresh.clone()),
            expires_at_ms: flows::expires_at_ms(&token),
            access: token.access,
            account_id: account_id.clone(),
            extra,
        })
    }
}

/// The plan has no server-side tools (Search grounding and the like need an API key).
pub(crate) fn base_caps() -> crate::Caps {
    crate::Caps { hosted_tools: Vec::new(), ..super::base_caps() }
}

/// `reasoning` as a thinking level `model` lists for the plan.
fn thinking_level(reasoning: Reasoning, model: &str) -> &'static str {
    let effort = match reasoning {
        Reasoning::Effort(effort) => effort,
        Reasoning::Budget(_) => match convert::thinking_level(reasoning) {
            "minimal" => Effort::Minimal,
            "low" => Effort::Low,
            "medium" => Effort::Medium,
            _ => Effort::High,
        },
    };
    let known = crate::catalog::efforts(PROVIDER, model);
    match if known.is_empty() { effort } else { effort.nearest(&known) } {
        Effort::None | Effort::Minimal => "minimal",
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        _ if known.contains(&Effort::Xhigh) => "xhigh",
        _ => "high",
    }
}

fn body(req: &Request) -> Result<Value, LlmError> {
    let mut body = convert::request(req)?;
    if let Some(reasoning) = req.reasoning {
        body["generation_config"]["thinking_level"] = json!(thinking_level(reasoning, &req.model));
    }
    Ok(body)
}

const UNAVAILABLE: &str =
    "This model or feature isn't available on the Google AI Ultra plan. Switch to another Gemini model or use a Gemini API key.";
const NOT_ELIGIBLE: &str = "This Google account has no eligible Google AI Ultra plan. Upgrade at https://ai.dev/ultra or use a Gemini API key.";
const ALLOWANCE: &str = "You've used this month's Google AI Ultra allowance for third-party apps, which all models share. \
     Use a Gemini API key (https://aistudio.google.com/apikey) or wait for it to reset.";
/// A wait at least this long is the allowance's reset, not a per-minute limit's.
const RESET: Duration = Duration::from_secs(300);

/// `Please retry in 5h18m24s`, as Google's messages put it.
fn retry_in(message: &str) -> Option<Duration> {
    let rest = &message[message.find("retry in ")? + "retry in ".len()..];
    let end = rest.find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | 'h' | 'm' | 's'))).unwrap_or(rest.len());
    parse_duration(rest[..end].trim_end_matches('.')).filter(|d| !d.is_zero())
}

/// Google's reply as an error in words that say what to do about it.
fn failure(status: reqwest::StatusCode, headers: &HeaderMap, text: &str) -> LlmError {
    let mut error = LlmError { message: provider_message(text), ..classify_status(status, headers, text) };
    let message = error.message.to_ascii_lowercase();
    let mut become_ = |class, message: &str| (error.class, error.message) = (class, message.into());
    match status.as_u16() {
        400 if message.contains("not supported for per-user quota") || message.contains("supported for this request") => {
            become_(ErrorClass::InvalidRequest, UNAVAILABLE);
        }
        402 => become_(ErrorClass::InvalidRequest, NOT_ELIGIBLE),
        403 => {
            // Scope and client problems are Silo's setup, not the user's plan: keep Google's words.
            let body = text.to_ascii_lowercase();
            if !["scope", "service_disabled", "serviceusage", "oauth client is not authorized"].iter().any(|w| body.contains(w)) {
                become_(ErrorClass::InvalidRequest, NOT_ELIGIBLE);
            }
        }
        429 => {
            let wait = error.retry_after.max(retry_in(&message));
            let body: Value = serde_json::from_str(text).unwrap_or_default();
            let violations: Vec<&Value> =
                body["error"]["details"].as_array().into_iter().flatten().filter_map(|d| d["violations"].as_array()).flatten().collect();
            let monthly =
                |v: &&&Value| v["quotaId"].as_str().is_some_and(|id| ["Month", "Per30Days", "Week", "PerDay"].iter().any(|p| id.contains(p)));
            let violation = violations.iter().find(monthly).or(violations.first());
            let long_window = message.contains("rate limit exceeded") && (message.contains("per month") || message.contains("per day"));
            let spent = (message.contains("reached your monthly") || message.contains("reached today's"))
                && (message.contains("allowance") || message.contains("limit"));
            let zero = violation.is_some_and(|v| v["quotaValue"] == "0" || v["quotaValue"] == 0);
            let upgrade = message.contains("please upgrade your tier") && wait.is_none();
            if (long_window && message.contains("(limit: 0 ")) || (!spent && (zero || upgrade)) {
                become_(ErrorClass::InvalidRequest, UNAVAILABLE);
                error.retry_after = None;
            } else if spent || long_window || violation.as_ref().is_some_and(monthly) || wait.is_some_and(|w| w >= RESET) {
                become_(ErrorClass::QuotaExhausted, ALLOWANCE);
                // Google may send a short default wait with the allowance: only a long one is its reset.
                error.retry_after = wait.filter(|w| *w >= RESET);
            } else {
                error.class = ErrorClass::RateLimited;
                error.retry_after = wait.or(Some(Duration::from_secs(15)));
            }
        }
        _ => {}
    }
    error
}

#[derive(Clone)]
pub struct PlanConfig {
    /// API root, normally [`super::BASE_URL`].
    pub base_url: String,
    pub auth: CredentialSource,
    pub model: ModelInfo,
    pub http: HttpClient,
    pub retry: RetryPolicy,
    pub idle_timeout: Duration,
}
impl PlanConfig {
    #[must_use]
    pub fn new(model: ModelInfo, auth: CredentialSource, http: HttpClient) -> Self {
        Self {
            base_url: super::BASE_URL.into(),
            auth,
            model,
            http,
            // Failed requests count against the plan: two retries, and a per-minute limit's wait of up to a minute.
            retry: RetryPolicy { max_attempts: 3, base_delay: Duration::from_secs(2), max_delay: Duration::from_secs(60) },
            // Google asks clients to let a request on this endpoint run for up to an hour.
            idle_timeout: Duration::from_secs(3600),
        }
    }
}
pub struct PlanModel {
    config: PlanConfig,
}
impl PlanModel {
    #[must_use]
    pub fn new(config: PlanConfig) -> Self {
        Self { config }
    }
    async fn post(&self, body: &Value, token: &str) -> Result<reqwest::Response, LlmError> {
        let url = format!("{}/interactions:createPerUserQuota", self.config.base_url.trim_end_matches('/'));
        // Google attributes the traffic by a plain `<app>/<semver>`.
        let agent = concat!("silo/", env!("CARGO_PKG_VERSION"));
        let response = self.config.http.client().post(url).bearer_auth(token).header("user-agent", agent).json(body).send().await.map_err(network)?;
        if response.status().is_success() {
            return Ok(response);
        }
        let (status, headers) = (response.status(), response.headers().clone());
        let text = tokio::time::timeout(Duration::from_secs(30), response.text())
            .await
            .map_err(|_| LlmError::new(ErrorClass::Timeout, "error response body timed out"))?
            .map_err(network)?;
        Err(failure(status, &headers, &text))
    }
    async fn send(&self, body: &Value, credential: &Credential, cx: &CallCx) -> Result<reqwest::Response, LlmError> {
        let Credential::OAuth { access, .. } = credential else {
            return Err(auth_error("The Google AI Ultra plan needs a Google sign-in"));
        };
        let mut attempt = 0;
        loop {
            let result = tokio::select! {
                biased;
                () = cx.cancel.cancelled() => return Err(LlmError::new(ErrorClass::Cancelled, "request cancelled")),
                result = self.post(body, access) => result,
            };
            match result {
                Ok(response) => return Ok(response),
                Err(error) => wait_to_retry(&self.config.retry, attempt, error, cx).await?,
            }
            attempt += 1;
        }
    }
}
#[async_trait::async_trait]
impl Model for PlanModel {
    fn info(&self) -> &ModelInfo {
        &self.config.model
    }
    async fn stream(&self, mut req: Request, cx: CallCx) -> Result<EventStream, LlmError> {
        if req.model.is_empty() {
            req.model.clone_from(&self.config.model.id);
        }
        let body = body(&req)?;
        let credential = self.config.auth.current().await?;
        let response = match self.send(&body, &credential, &cx).await {
            Err(error) if error.status == Some(401) => {
                let fresh = self.config.auth.unauthorized(&credential).await?;
                self.send(&body, &fresh, &cx).await?
            }
            result => result?,
        };
        Ok(super::stream::stream(byte_stream_with_idle_timeout(response, self.config.idle_timeout, cx.cancel), req.model))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves one canned `(status, extra headers, body)` per connection and returns the raw requests.
    async fn serve(replies: Vec<(u16, &'static str, String)>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, headers, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                loop {
                    let mut buf = [0; 4096];
                    let read = socket.read(&mut buf).await.unwrap();
                    raw.extend_from_slice(&buf[..read]);
                    let text = String::from_utf8_lossy(&raw).into_owned();
                    let Some((head, rest)) = text.split_once("\r\n\r\n") else { continue };
                    let length = head.to_lowercase().lines().find_map(|l| l.strip_prefix("content-length: ")?.parse().ok()).unwrap_or(0);
                    if read == 0 || rest.len() >= length {
                        break;
                    }
                }
                seen.push(String::from_utf8_lossy(&raw).into_owned());
                let reply = format!("HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            seen
        });
        (base, task)
    }
    fn decode(part: &str) -> Value {
        serde_json::from_slice(&B64.decode(part).unwrap()).unwrap()
    }
    /// The proof a request carried: its claims, once the header and signature check out.
    fn proof(request: &str) -> Value {
        let line = request.lines().find(|l| l.to_lowercase().starts_with("dpop: ")).expect("a proof");
        let parts: Vec<&str> = line[6..].split('.').collect();
        let head = decode(parts[0]);
        assert_eq!((head["typ"].as_str(), head["alg"].as_str()), (Some("dpop+jwt"), Some("ES256")));
        assert_eq!(head["jwk"].as_object().unwrap().len(), 4, "the public members only");
        let mut point = vec![4];
        point.extend(B64.decode(head["jwk"]["x"].as_str().unwrap()).unwrap());
        point.extend(B64.decode(head["jwk"]["y"].as_str().unwrap()).unwrap());
        let signed = format!("{}.{}", parts[0], parts[1]);
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point).verify(signed.as_bytes(), &B64.decode(parts[2]).unwrap()).expect("a valid signature");
        decode(parts[1])
    }
    fn signed_in(nonce: &str, scope: &str) -> String {
        let claims =
            json!({"iss":"https://accounts.google.com","aud":"silo","exp":now_ms() / 1000 + 3600,"sub":"42","email":"ada@gmail.com","nonce":nonce});
        json!({"access_token":"a0","refresh_token":"r0","expires_in":3600,"scope":format!("openid {scope}"),
            "id_token":format!("h.{}.s", B64.encode(claims.to_string()))})
        .to_string()
    }
    const GRANT: CodeGrant<'static> = CodeGrant { code: "the-code", verifier: "ver", redirect: "http://127.0.0.1:1/oauth2callback", nonce: "n1" };

    #[tokio::test]
    async fn sign_in_binds_a_device_key_and_refreshes_through_nonce_and_clock_errors() {
        let (base, server) = serve(vec![
            (200, "", signed_in("n1", QUOTA_SCOPE)),
            (400, "DPoP-Nonce: fresh\r\n", r#"{"error":"use_dpop_nonce"}"#.into()),
            (400, "Date: Tue, 29 Dec 2026 12:00:00 GMT\r\n", r#"{"error":"invalid_dpop_proof"}"#.into()),
            (200, "DPoP-Nonce: next\r\n", r#"{"access_token":"a1","expires_in":3600}"#.into()),
        ])
        .await;
        let token = format!("{base}/token");
        let client = Client { id: "silo", secret: "s", token: &token };
        let credential = client.exchange(&reqwest::Client::new(), &GRANT).await.unwrap();
        let Credential::OAuth { access, refresh, account_id, extra, .. } = &credential else { panic!() };
        assert_eq!((access.as_str(), refresh.as_str(), account_id.as_deref()), ("a1", "r0", Some("42")));
        assert_eq!((extra["dpop_nonce"].as_str(), flows::email(extra).as_deref()), (Some("next"), Some("ada@gmail.com")));
        assert!(!format!("{credential:?}").contains(extra["dpop_key"].as_str().unwrap()), "the key stays out of logs");
        assert_eq!(extra["client"], json!({"client_id":"silo","client_secret":"s"}), "refreshes use the client that signed in");

        let seen = server.await.unwrap();
        let proofs: Vec<Value> = seen.iter().map(|r| proof(r)).collect();
        assert_eq!(proofs[0]["jti"], B64.encode(Sha256::digest(b"the-code")));
        assert!(proofs.iter().all(|p| p["htm"] == "POST" && p["htu"] == token.as_str()));
        assert!(proofs[1]["nonce"].is_null() && proofs[2]["nonce"] == "fresh" && proofs[3]["nonce"] == "fresh");
        assert_eq!(proofs[3]["iat"], 1_798_545_600, "Google's clock, after ours was refused");
        assert_ne!(proofs[1]["jti"], proofs[2]["jti"]);
        for field in ["grant_type=authorization_code", "code=the-code", "code_verifier=ver", "client_id=silo"] {
            assert!(seen[0].contains(field), "{field}");
        }
    }

    #[tokio::test]
    async fn sign_in_checks_identity_and_scope_and_only_a_dead_grant_signs_out() {
        let credential = Credential::OAuth {
            access: "a".into(),
            refresh: "r".into(),
            expires_at_ms: 0,
            account_id: None,
            extra: json!({"dpop_key":DeviceKey::generate().unwrap().pkcs8}),
        };
        let (base, _server) = serve(vec![
            (200, "", signed_in("someone-else", QUOTA_SCOPE)),
            (200, "", signed_in("n1", "email")),
            (400, "", r#"{"error":"invalid_grant"}"#.into()),
            (403, "", "blocked".into()),
        ])
        .await;
        let client = Client { id: "silo", secret: "s", token: &format!("{base}/token") };
        let http = reqwest::Client::new();
        assert!(client.exchange(&http, &GRANT).await.unwrap_err().message.contains("unexpected identity"));
        assert!(client.exchange(&http, &GRANT).await.unwrap_err().message.contains("approve access"));
        let error = client.refresh(&http, &credential).await.unwrap_err();
        assert_eq!((error.class, error.message.as_str()), (ErrorClass::Auth, EXPIRED));
        assert_eq!(client.refresh(&http, &credential).await.unwrap_err().class, ErrorClass::Other);
    }

    #[test]
    fn errors_say_what_to_do() {
        let fail = |status: u16, body: Value| failure(reqwest::StatusCode::from_u16(status).unwrap(), &HeaderMap::new(), &body.to_string());
        let error = |message: &str| json!({"error":{"message":message}});
        let quota =
            |id: &str, value: &str| json!({"error":{"message":"Quota exceeded","details":[{"violations":[{"quotaId":id,"quotaValue":value}]}]}});

        let burst = fail(429, quota("RequestsPerMinute", "10"));
        assert_eq!((burst.class, burst.retry_after), (ErrorClass::RateLimited, Some(Duration::from_secs(15))));
        assert_eq!(fail(429, error("Slow down. Please retry in 20s.")).retry_after, Some(Duration::from_secs(20)));
        let spent = fail(429, error("You've reached your monthly allowance. Please retry in 5h18m24s."));
        assert_eq!((spent.class, spent.retry_after), (ErrorClass::QuotaExhausted, Some(Duration::from_secs(19_104))));
        assert_eq!(fail(429, quota("TokensPerMonth", "100")).message, ALLOWANCE);
        assert_eq!(fail(429, quota("TokensPerMonth", "0")).message, UNAVAILABLE);
        assert_eq!(fail(403, error("Permission denied")).message, NOT_ELIGIBLE);
        assert_eq!(fail(403, error("Insufficient authentication scopes")).message, "Insufficient authentication scopes");
        assert_eq!(fail(400, error("Model not supported for per-user quota")).message, UNAVAILABLE);
        assert_eq!(fail(401, error("Expired")).class, ErrorClass::Auth);
    }

    #[test]
    fn plan_models_and_thinking_levels() {
        let catalog = crate::catalog::Catalog::global();
        let models = catalog.models(PROVIDER, Some(crate::auth::AuthMode::Subscription));
        assert_eq!(models.len(), 6);
        assert!(models.iter().all(|m| m.info.caps.hosted_tools.is_empty() && m.info.caps.context_window == 1_048_576));
        assert!(models.iter().all(|m| m.info.caps.tool_family == crate::ToolFamily::Gemini));
        assert_eq!(catalog.default_model(PROVIDER, crate::auth::AuthMode::Subscription).as_deref(), Some("gemini-helium"));
        let level = |effort, model| thinking_level(Reasoning::Effort(effort), model);
        assert_eq!((level(Effort::Minimal, "gemini-helium"), level(Effort::Xhigh, "gemini-helium")), ("minimal", "xhigh"));
        assert_eq!((level(Effort::Minimal, "gemini-4-carbon"), level(Effort::Xhigh, "gemini-4-carbon")), ("low", "high"));
    }

    #[tokio::test]
    async fn requests_use_the_plan_endpoint_with_a_bearer_token() {
        let events = [
            json!({"event_type":"interaction.created","interaction":{"id":"i","model":"gemini-helium"}}),
            json!({"event_type":"interaction.completed","interaction":{"id":"i","status":"completed"}}),
        ];
        let sse: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        let (base, server) = serve(vec![(200, "Content-Type: text/event-stream\r\n", sse)]).await;
        let info = crate::catalog::Catalog::global().info(PROVIDER, "gemini-helium", None).unwrap();
        let auth = CredentialSource::Static(Credential::OAuth {
            access: "tok".into(),
            refresh: "r".into(),
            expires_at_ms: u64::MAX,
            account_id: None,
            extra: Value::Null,
        });
        let model = PlanModel::new(PlanConfig { base_url: base, ..PlanConfig::new(info, auth, HttpClient::new().unwrap()) });
        let events: Vec<_> = model.stream(Request::default(), CallCx::default()).await.unwrap().collect().await;
        assert!(events.iter().all(Result::is_ok) && events.len() == 2, "{events:?}");
        let request = server.await.unwrap().remove(0);
        let lower = request.to_lowercase();
        assert!(request.starts_with("POST /interactions:createPerUserQuota "));
        assert!(lower.contains("authorization: bearer tok") && lower.contains("user-agent: silo/") && !lower.contains("x-goog-api-key"));
    }

    #[test]
    fn the_client_is_the_users_and_kept_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("otto-plan-{}", rand::random::<u64>()));
        let id = "1-a.apps.googleusercontent.com";
        assert!(client(&dir).is_none() && save_client(&dir, id, "").is_err() && save_client(&dir, "nope", "s").is_err());
        save_client(&dir, &format!(" {id} "), "s1\n").unwrap();
        save_client(&dir, id, "").unwrap();
        let saved = client(&dir).unwrap();
        assert_eq!((saved.client_id.as_str(), saved.client_secret.as_str()), (id, "s1"));
        assert!(save_client(&dir, "2-b.apps.googleusercontent.com", "").is_err(), "another client needs its own secret");
        assert_eq!(std::fs::metadata(dir.join(CLIENT_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(SPEC.client_id.is_empty() && SPEC.client_secret.is_none(), "none ships in the code");
    }
}
