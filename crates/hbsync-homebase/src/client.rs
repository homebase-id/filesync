//! Calls to an identity's V2 API as an authorized app client. JSON calls go inside the
//! shared-secret envelope (verified in odin-core `SharedSecretEncryptionMiddleware`): a GET's
//! query string becomes one `ss` parameter, even when empty; a JSON body becomes `{iv, data}`;
//! a response marked `X-SSE: 1` comes back the same way. Uploads (multipart) and payload
//! reads aren't (encrypted files carry their own encryption).

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::de::DeserializeOwned;
use ureq::Timeout;
use ureq::http::Response;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};

use crate::HomebaseError;
use crate::connections::{Call, Connections, REUSED_WITHIN, SharedConnector};
use crate::crypto::{Envelope, Key};
use crate::multipart::Multipart;
use crate::peer::PeerToken;
use crate::problem::{ApiError, Sender};
use crate::sends::Sends;
use crate::youauth::{Credentials, key16, login_of};

/// The largest JSON answer read (a page of the change feed is far below it).
const MAX_JSON: u64 = 256 * 1024 * 1024;

/// An agent for a few calls (a [`Client`] keeps its own: [`connections`]). No overall timeout
/// on a body: a large file takes as long as it takes, while [`IDLE`] ends one that stalls.
pub(crate) fn agent() -> ureq::Agent {
    agent_with(IDLE)
}

fn agent_with(idle: Duration) -> ureq::Agent {
    agent_on(DefaultConnector::new(), idle, REUSED_WITHIN)
}

/// A client's connections: its agents, each let go once unused for `reused_within`, connect
/// through one connector, which keeps the TLS setup and its sessions.
fn connections(reused_within: Duration) -> Connections {
    let connector = Arc::new(DefaultConnector::new());
    Connections::new(reused_within, move |reused_within| {
        agent_on(SharedConnector(Arc::clone(&connector)), IDLE, reused_within)
    })
}

/// An agent through `connector`, which reuses no connection idle longer than `reused_within`.
fn agent_on(
    connector: impl Connector<Out = Box<dyn Transport>>,
    idle: Duration,
    reused_within: Duration,
) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_send_request(Some(Duration::from_secs(60)))
        .timeout_recv_response(Some(ANSWER))
        // Bodies get an overall timeout no transfer reaches, so that their reads and writes
        // carry it (not `Global`) and `IdleTimeout` caps them.
        .timeout_send_body(Some(BODY))
        .timeout_recv_body(Some(BODY))
        // Well above the transfer workers (`TransferConfig::default`): a connection over the
        // limit is closed when it goes idle, and the next call pays a new TCP and TLS handshake.
        .max_idle_connections_per_host(16)
        .max_idle_connections(16)
        // What `Connections` counts on.
        .max_idle_age(reused_within)
        .user_agent(concat!("hbsync/", env!("CARGO_PKG_VERSION")))
        .build();
    ureq::Agent::with_parts(
        config,
        connector.chain(IdleTimeout(idle)),
        DefaultResolver::default(),
    )
}

/// The longest a request's answer may take once it is sent ([`answer_within`] for an upload).
const ANSWER: Duration = Duration::from_secs(300);

/// How long the answer to an upload of `body` bytes may take once they are sent: the server
/// stores them before it answers (**[verified]** odin-core: a copy on disk, 11 s per GiB on
/// frodo; to S3 in 16 MB parts one at a time, 22-43 MB/s by its own comment), so [`ANSWER`] and
/// a second more per 8 MiB, under 2 hours at 50 GiB. A wait too short would end a large upload
/// that went well, and a create would be sent again from the start (an update reads the header
/// first and stops); one too long only keeps a worker waiting on a server that died.
fn answer_within(body: u64) -> Duration {
    ANSWER + Duration::from_secs(body >> 23)
}

/// Longer than any body takes: a week.
const BODY: Duration = Duration::from_secs(7 * 24 * 3600);

/// The longest a request or response body may go without a byte: a connection that died
/// without a reset ends the call instead of blocking a worker forever.
const IDLE: Duration = Duration::from_secs(60);

/// Gives every connection an idle timeout while a body moves. ureq has only overall timeouts;
/// its transports take the time an overall one leaves as each read's or write's socket timeout,
/// so capping that time makes it an idle timeout.
#[derive(Debug)]
struct IdleTimeout(Duration);

impl<In: Transport> Connector<In> for IdleTimeout {
    type Out = Idle<In>;

    fn connect(
        &self,
        _: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Idle<In>>, ureq::Error> {
        Ok(chained.map(|inner| Idle {
            inner,
            idle: self.0,
        }))
    }
}

#[derive(Debug)]
struct Idle<T> {
    inner: T,
    idle: Duration,
}

impl<T: Transport> Idle<T> {
    fn cap(&self, timeout: NextTimeout) -> NextTimeout {
        match timeout.reason {
            Timeout::SendBody | Timeout::RecvBody => NextTimeout {
                after: timeout.after.min(self.idle.into()),
                reason: timeout.reason,
            },
            _ => timeout,
        }
    }
}

impl<T: Transport> Transport for Idle<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let timeout = self.cap(timeout);
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let timeout = self.cap(timeout);
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

/// An authorized client of one identity. Cheap to clone; clones share the connection pool.
#[derive(Clone)]
pub struct Client {
    identity: String,
    /// The client auth token (CAT), base64.
    token: String,
    key: Key,
    /// The app's zero-knowledge key, if this login was handed one.
    zk_app_key: Option<Key>,
    /// [`Credentials::login_id`] of the credentials it was made with.
    login: String,
    connections: Arc<Connections>,
    /// A client of another identity's server, with the token it made for this identity's
    /// connection ([`Client::for_peer`]): a 403 there is that one's refusal.
    peer: bool,
    /// How often the notifications connected again ([`Client::connected`]), shared by its
    /// clones.
    connects: Arc<AtomicU64>,
    /// What this identity's server told of its sends to others ([`Sends`]), shared by its
    /// clones: the notifications tell, a write waits.
    sends: Arc<Sends>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// How a multipart upload is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadMethod {
    Post,
    Patch,
}

impl Client {
    pub fn new(credentials: &Credentials) -> Result<Self, HomebaseError> {
        Ok(Client {
            identity: credentials.identity.clone(),
            token: credentials.client_auth_token.clone(),
            key: credentials.shared_secret_key()?,
            zk_app_key: credentials.zk_key()?,
            login: credentials.login_id(),
            connections: Arc::new(connections(REUSED_WITHIN)),
            peer: false,
            connects: Arc::default(),
            sends: Arc::default(),
        })
    }

    /// A client of `sharer`'s server with the token it made for this identity's connection
    /// ([`PeerToken`]): keep one per sharer (its own connections, so they don't push this
    /// identity's out of a shared pool). There a 401 or 403 is that server's refusal of the
    /// token or the file, an [`HomebaseError::Api`], never this login's.
    pub fn for_peer(sharer: &str, token: &PeerToken) -> Result<Client, HomebaseError> {
        Ok(Client {
            identity: sharer.to_owned(),
            token: token.token.clone(),
            key: key16(&token.shared_secret, "a sharer's token's secret")?,
            zk_app_key: None,
            login: login_of(&token.shared_secret),
            connections: Arc::new(connections(REUSED_WITHIN)),
            peer: true,
            connects: Arc::default(),
            sends: Arc::default(),
        })
    }

    /// Whose a refusal of `path` would be: another identity's on their server
    /// ([`Client::for_peer`]); on this one's peer routes (`/api/v2/peer/...`, which ask another),
    /// a 403 is theirs (not reviewed, not a member, no longer connected; odin-core
    /// `PeerServiceBase`) unless its code says the app lacks the permission the route needs
    /// (`missingPermissionKey`: the caller looks, `drive::lacks_permission`), a 401 this
    /// login's; elsewhere this login's.
    fn whose(&self, path: &str) -> Whose {
        match (self.peer, path.starts_with("/api/v2/peer/")) {
            (true, _) => Whose::Theirs,
            (false, true) => Whose::TheirsIfForbidden,
            (false, false) => Whose::Mine,
        }
    }

    pub(crate) fn identity(&self) -> &str {
        &self.identity
    }

    /// A client of another identity's server ([`Client::for_peer`]).
    pub(crate) fn peer(&self) -> bool {
        self.peer
    }

    /// Which login it speaks for ([`Credentials::login_id`]).
    pub fn login_id(&self) -> &str {
        &self.login
    }

    /// The shared secret: the key of every envelope and of upload metadata.
    pub(crate) fn key(&self) -> &Key {
        &self.key
    }

    /// The notifications connected again: what the identity grants may have changed since.
    /// Making a drive private closes every connection granted it (odin-core), so the drive's
    /// key is read again after one ([`crate::HomebaseRemote`]).
    pub(crate) fn connected(&self) {
        self.connects.fetch_add(1, Ordering::SeqCst);
    }

    /// How often the notifications connected again.
    pub(crate) fn connects(&self) -> u64 {
        self.connects.load(Ordering::SeqCst)
    }

    /// What this identity's server told of its sends to others.
    pub(crate) fn sends(&self) -> &Sends {
        &self.sends
    }

    /// The app's zero-knowledge key: it opens the drive's key on a private drive.
    pub(crate) fn zk_key(&self) -> Option<&Key> {
        self.zk_app_key.as_ref()
    }

    /// The client auth token, base64.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    fn url(&self, path: &str) -> String {
        format!("https://{}{path}", self.identity)
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    /// `GET {path}` with `query` encrypted into `ss`.
    pub(crate) fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, HomebaseError> {
        let url = self.sealed_url(path, query)?;
        let call = self.connections.call();
        let response = call
            .get(&url)
            .header("Authorization", &self.bearer())
            .call();
        self.decode(response, path)
    }

    /// `path`'s address with `query` encrypted into `ss` (a `GET`'s, a `DELETE`'s).
    fn sealed_url(&self, path: &str, query: &[(&str, &str)]) -> Result<String, HomebaseError> {
        let qs = crate::query(query);
        let ss = serde_json::to_string(&Envelope::seal(&self.key, qs.as_bytes())?)?;
        Ok(format!(
            "{}?{}",
            self.url(path),
            crate::query(&[("ss", &ss)])
        ))
    }

    /// `body` in an envelope (a `POST`'s, a `PUT`'s).
    fn sealed_body(&self, body: &serde_json::Value) -> Result<Envelope, HomebaseError> {
        Envelope::seal(&self.key, &serde_json::to_vec(body)?)
    }

    /// `POST {path}` with `body` in an envelope.
    pub fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T, HomebaseError> {
        let sealed = self.sealed_body(body)?;
        let call = self.connections.call();
        let response = call
            .post(self.url(path))
            .header("Authorization", &self.bearer())
            .send_json(&sealed);
        self.decode(response, path)
    }

    /// `PUT {path}` with `body` in an envelope: an answer without a body to read.
    pub(crate) fn put(&self, path: &str, body: &serde_json::Value) -> Result<(), HomebaseError> {
        let sealed = self.sealed_body(body)?;
        let call = self.connections.call();
        let response = call
            .put(self.url(path))
            .header("Authorization", &self.bearer())
            .send_json(&sealed);
        checked(response, path, self.whose(path)).map(drop)
    }

    /// `DELETE {path}`: an answer without a body to read.
    pub(crate) fn delete(&self, path: &str) -> Result<(), HomebaseError> {
        let url = self.sealed_url(path, &[])?;
        let call = self.connections.call();
        let response = call
            .delete(&url)
            .header("Authorization", &self.bearer())
            .call();
        checked(response, path, self.whose(path)).map(drop)
    }

    /// Sends a multipart form (plaintext; the parts carry their own encryption).
    pub(crate) fn upload<T: DeserializeOwned>(
        &self,
        method: UploadMethod,
        path: &str,
        form: Multipart<'_>,
    ) -> Result<T, HomebaseError> {
        let url = self.url(path);
        let call = self.connections.call();
        let (content_type, len) = (form.content_type(), form.content_length());
        let request = match method {
            UploadMethod::Post => call.post(&url),
            UploadMethod::Patch => call.patch(&url),
        }
        .config()
        .timeout_recv_response(Some(answer_within(len)))
        .build();
        let mut body = Recording {
            inner: form.into_reader(),
            failed: None,
        };
        let response = request
            .header("Authorization", &self.bearer())
            .header("Content-Type", &content_type)
            .header("Content-Length", &len.to_string())
            .send(ureq::SendBody::from_reader(&mut body));
        // The body's own read failed (the upload source): a local error, not the network's.
        if response.is_err()
            && let Some(e) = body.failed
        {
            return Err(HomebaseError::Io(e));
        }
        self.decode(response, path)
    }

    /// `GET {path}` with a `Range` of `start..=last`: what the response says about the payload,
    /// and its bytes to read (encrypted payloads come as ciphertext).
    pub fn fetch(&self, path: &str, start: u64, last: u64) -> Result<Fetched, HomebaseError> {
        let call = self.connections.call();
        let response = call
            .get(self.url(path))
            .header("Authorization", &self.bearer())
            .header("Range", &format!("bytes={start}-{last}"))
            .call();
        Fetched::new(call, response, path, start, last, self.whose(path))
    }

    fn decode<T: DeserializeOwned>(
        &self,
        response: Result<Response<ureq::Body>, ureq::Error>,
        what: &str,
    ) -> Result<T, HomebaseError> {
        let mut response = checked(response, what, self.whose(what))?;
        let encrypted = sealed(response.headers());
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_JSON)
            .read_to_vec()
            .map_err(|e| HomebaseError::Network(format!("{what}: {e}")))?;
        let plain = if encrypted {
            serde_json::from_slice::<Envelope>(&body)?.open(&self.key)?
        } else {
            body
        };
        Ok(serde_json::from_slice(&plain)?)
    }
}

/// A payload range being read ([`Client::fetch`]).
pub struct Fetched {
    /// The payload is encrypted (`PayloadEncrypted`).
    pub encrypted: bool,
    /// When encrypted: the key with this payload's IV, under the shared secret
    /// (`SharedSecretEncryptedHeader64`).
    pub key_header: Option<String>,
    /// The whole payload's size, as stored (`Content-Range`).
    pub size: u64,
    what: String,
    body: ureq::BodyReader<'static>,
    /// Keeps the agent while the body is read (after the body: its connection is back first).
    _call: Call,
}

/// The first and last byte and the whole size of a `Content-Range: bytes first-last/size`.
fn content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (range, size) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    Some((
        first.trim().parse().ok()?,
        last.trim().parse().ok()?,
        size.trim().parse().ok()?,
    ))
}

impl std::fmt::Debug for Fetched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fetched")
            .field("what", &self.what)
            .field("encrypted", &self.encrypted)
            .finish_non_exhaustive()
    }
}

impl Fetched {
    /// A ranged GET's response for `start..=last` of the payload at `path`, made as `call`,
    /// which the body keeps.
    fn new(
        call: Call,
        response: Result<Response<ureq::Body>, ureq::Error>,
        path: &str,
        start: u64,
        last: u64,
        whose: Whose,
    ) -> Result<Fetched, HomebaseError> {
        let response = checked(response, path, whose)?;

        // Anything but the range asked for (a proxy that ignored `Range`) must not reach the
        // sink: it would be written at the wrong offset.
        if response.status().as_u16() != 206 {
            return Err(HomebaseError::Protocol(format!(
                "{path}: asked for bytes {start}-{last}, got HTTP {}",
                response.status().as_u16()
            )));
        }
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let range = header("Content-Range");
        let size = range
            .as_deref()
            // The range asked for, cut short only at the payload's end.
            .and_then(content_range)
            .filter(|&(first, end, size)| first == start && end == last.min(size.saturating_sub(1)))
            .map(|(_, _, size)| size)
            .ok_or_else(|| {
                HomebaseError::Protocol(format!(
                    "{path}: asked for bytes {start}-{last}, got Content-Range {range:?}"
                ))
            })?;
        Ok(Fetched {
            encrypted: header("PayloadEncrypted").is_some_and(|v| v.eq_ignore_ascii_case("true")),
            key_header: header("SharedSecretEncryptedHeader64"),
            size,
            what: path.to_owned(),
            body: response
                .into_body()
                .into_with_config()
                .limit(u64::MAX)
                .reader(),
            _call: call,
        })
    }

    /// Copies the body into `sink`, at most `limit` bytes, and returns how many came. The body
    /// must end there: bytes past `limit` are an error. Reading it to its end gives the
    /// connection back to the pool (ureq keeps one only once a read has found the body's end).
    pub fn copy_to(&mut self, sink: &mut dyn Write, limit: u64) -> Result<u64, HomebaseError> {
        let mut buf = vec![0u8; limit.clamp(1, 64 * 1024) as usize];
        let mut written = 0u64;
        while written < limit {
            let want = (limit - written).min(buf.len() as u64) as usize;
            let n = self.read(&mut buf[..want])?;
            if n == 0 {
                return Ok(written);
            }
            sink.write_all(&buf[..n])?;
            written += n as u64;
        }
        // Everything asked for came: a failure to read the end only costs the connection.
        if self.read(&mut [0u8; 1]).is_ok_and(|n| n != 0) {
            return Err(HomebaseError::Protocol(format!(
                "{}: more than the {limit} bytes asked for",
                self.what
            )));
        }
        Ok(written)
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, HomebaseError> {
        loop {
            match self.body.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                result => {
                    return result
                        .map_err(|e| HomebaseError::Network(format!("{}: {e}", self.what)));
                }
            }
        }
    }
}

/// A plain JSON exchange (no envelope), for the YouAuth token call.
pub(crate) fn http_json<T: DeserializeOwned>(
    response: Result<Response<ureq::Body>, ureq::Error>,
    what: &str,
) -> Result<T, HomebaseError> {
    let mut response = checked(response, what, Whose::Mine)?;
    response
        .body_mut()
        .read_json()
        .map_err(|e| HomebaseError::Network(format!("{what}: {e}")))
}

/// A reader passing on `inner`, keeping its first error (ureq gets a copy and reports only its own).
struct Recording<R> {
    inner: R,
    failed: Option<std::io::Error>,
}

impl<R: Read> Read for Recording<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf).map_err(|e| {
            let copy = std::io::Error::new(e.kind(), e.to_string());
            if e.kind() != std::io::ErrorKind::Interrupted {
                self.failed.get_or_insert(e);
            }
            copy
        })
    }
}

/// An answer's `Retry-After`, in seconds (the HTTP date form isn't read).
fn retry_after(headers: &ureq::http::HeaderMap) -> Option<Duration> {
    let seconds = headers
        .get("Retry-After")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds))
}

/// odin-core's header on every answer (`OdinVersionNumberMiddleware`).
const ODIN_VERSION: &str = "X-Odin-Version";

/// Whether an answer with `headers` is the identity's own: odin-core sets [`ODIN_VERSION`] on
/// every answer, a captive portal's login page or a proxy's has none. The header alone (an
/// identity's refusal may have no body): `ApiError::from_identity` asks for its body too.
pub(crate) fn has_odin_header(headers: &ureq::http::HeaderMap) -> bool {
    headers.contains_key(ODIN_VERSION)
}

/// Whether an answer of `status` refuses the credentials (401, 403): the identity's own only
/// ([`has_odin_header`]).
pub(crate) fn refuses(status: u16) -> bool {
    matches!(status, 401 | 403)
}

/// Why an answer of `status` to `what` that isn't the identity's is the network not there yet.
pub(crate) fn not_from_identity(what: &str, status: u16) -> String {
    format!("{what}: HTTP {status} not from the identity (a login page or a proxy in the way)")
}

/// Whether an answer is sealed under the shared secret (`X-SSE: 1`).
fn sealed(headers: &ureq::http::HeaderMap) -> bool {
    headers.get("X-SSE").is_some_and(|v| v.as_bytes() == b"1")
}

/// Whose a refusal (401, 403) is ([`Client::whose`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Whose {
    /// This login's: [`HomebaseError::Denied`] (but for the app's want of a permission key,
    /// which keeps its code: [`checked`]).
    Mine,
    /// A 403 another identity's, a 401 this login's.
    TheirsIfForbidden,
    /// Another identity's: an [`HomebaseError::Api`], with its code.
    Theirs,
}

impl Whose {
    /// Whether `status` refuses this login.
    fn refuses_me(self, status: u16) -> bool {
        refuses(status)
            && match self {
                Whose::Mine => true,
                Whose::TheirsIfForbidden => status == 401,
                Whose::Theirs => false,
            }
    }
}

/// The response if it is a success; otherwise the error it carries.
fn checked(
    response: Result<Response<ureq::Body>, ureq::Error>,
    what: &str,
    whose: Whose,
) -> Result<Response<ureq::Body>, HomebaseError> {
    let mut response = response.map_err(|e| HomebaseError::Network(format!("{what}: {e}")))?;
    let status = response.status().as_u16();
    let odin = has_odin_header(response.headers());
    // Only the identity's own answer is one: a captive portal's page, a proxy's, or where a
    // redirect led has no `X-Odin-Version`, and a redirect not followed isn't an answer either.
    // The network isn't there yet: offline, not a refusal of each file, nor of the login (a
    // hotel's or a proxy's 401 or 403).
    let redirect = (300..400).contains(&status);
    let foreign = !odin && (status < 400 || refuses(status));
    if redirect || foreign {
        return Err(HomebaseError::Network(not_from_identity(what, status)));
    }
    if status < 400 {
        return Ok(response);
    }
    let sender = Sender {
        odin,
        sealed: sealed(response.headers()),
        retry_after: retry_after(response.headers()),
    };
    let body = response
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_vec()
        .unwrap_or_default();
    let error = ApiError::read(status, &body, sender);
    // The app's want of a permission key is no refusal of this login, on any route (a new
    // file for another identity is uploaded to one of this identity's own): logging in again
    // lifts nothing, an approval does. It keeps its code for whoever asked.
    let lacks_key = error.is("missingPermissionKey");
    Err(match status {
        s if whose.refuses_me(s) && !lacks_key => HomebaseError::Denied(format!("{what}: {error}")),
        _ => HomebaseError::Api {
            what: what.to_owned(),
            error,
        },
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    use super::{
        ANSWER, Fetched, REUSED_WITHIN, Whose, agent_with, answer_within, connections,
        content_range,
    };
    use crate::HomebaseError;
    use crate::connections::Connections;
    use crate::peer::PeerToken;

    /// A keep-alive server answering every request with `body` as bytes `0..len` of a payload
    /// (its `Content-Length` is the body's): the connections it accepted, once the client is done.
    fn ranges_server(
        body: &'static [u8],
        len: usize,
    ) -> std::io::Result<(String, std::thread::JoinHandle<usize>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/", listener.local_addr()?);
        let server = std::thread::spawn(move || {
            let mut accepted = 0;
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { break };
                accepted += 1;
                // A connection the client keeps without using it ends the test, not hangs it.
                let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n) = socket.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                    // A request is answered once its head is in.
                    if !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        continue;
                    }
                    if request.starts_with(b"GET /stop") {
                        return accepted;
                    }
                    request.clear();
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-{}/{}\r\n\
                         x-odin-version: test\r\ncontent-length: {}\r\n\r\n",
                        len - 1,
                        body.len().max(len),
                        body.len()
                    );
                    if socket.write_all(head.as_bytes()).is_err() || socket.write_all(body).is_err()
                    {
                        break;
                    }
                }
            }
            accepted
        });
        Ok((url, server))
    }

    /// A server answering one request with `head`: its URL, and its thread.
    fn answer_once(
        head: &'static [u8],
    ) -> std::io::Result<(String, std::thread::JoinHandle<std::io::Result<()>>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/", listener.local_addr()?);
        let server = std::thread::spawn(move || -> std::io::Result<()> {
            let (mut socket, _) = listener.accept()?;
            let _ = socket.read(&mut [0u8; 1024])?;
            socket.write_all(head)
        });
        Ok((url, server))
    }

    fn fetch(connections: &Connections, url: &str, len: u64) -> Result<Fetched, HomebaseError> {
        let call = connections.call();
        let response = call
            .get(url)
            .header("Range", &format!("bytes=0-{}", len - 1))
            .call();
        Fetched::new(call, response, "payload", 0, len - 1, Whose::Mine)
    }

    /// Stops `ranges_server`: the connections it accepted.
    fn stop(
        connections: &Connections,
        url: &str,
        server: std::thread::JoinHandle<usize>,
    ) -> Result<usize, Box<dyn std::error::Error>> {
        let _ = connections.call().get(format!("{url}stop")).call();
        Ok(server.join().map_err(|_| "server panicked")?)
    }

    /// Reading a payload to its end gives its connection back to the pool: many downloads, one
    /// connection.
    #[test]
    fn downloads_reuse_their_connection() -> Result<(), Box<dyn std::error::Error>> {
        const BODY: &[u8] = b"0123456789";
        const LEN: u64 = BODY.len() as u64;
        let (url, server) = ranges_server(BODY, BODY.len())?;
        let connections = connections(REUSED_WITHIN);
        for _ in 0..5 {
            let mut got = Vec::new();
            let n = fetch(&connections, &url, LEN)?.copy_to(&mut got, LEN)?;
            assert_eq!((n, got.as_slice()), (LEN, BODY));
        }
        assert_eq!(stop(&connections, &url, server)?, 1);
        Ok(())
    }

    /// Calls in a row share a connection; once none has run for a while, the agent goes with
    /// its connections, and the next call makes another.
    #[test]
    fn idle_connections_are_let_go() -> Result<(), Box<dyn std::error::Error>> {
        const BODY: &[u8] = b"0123456789";
        const LEN: u64 = BODY.len() as u64;
        let (url, server) = ranges_server(BODY, BODY.len())?;
        let connections = connections(Duration::from_millis(300));
        for _ in 0..3 {
            fetch(&connections, &url, LEN)?.copy_to(&mut Vec::new(), LEN)?;
        }
        let began = Instant::now();
        while connections.kept() {
            assert!(began.elapsed() < Duration::from_secs(5), "the agent stays");
            std::thread::sleep(Duration::from_millis(20));
        }
        // The first connection is closed: the server, which serves one at a time, takes the
        // next at once (not after its 5 s read timeout).
        let began = Instant::now();
        fetch(&connections, &url, LEN)?.copy_to(&mut Vec::new(), LEN)?;
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(stop(&connections, &url, server)?, 2);
        Ok(())
    }

    /// A body still being read keeps its agent, however long it takes: its connection comes
    /// back to the pool, and the next call reuses it.
    #[test]
    fn a_call_on_its_way_keeps_the_agent() -> Result<(), Box<dyn std::error::Error>> {
        const BODY: &[u8] = b"0123456789";
        const LEN: u64 = BODY.len() as u64;
        let (url, server) = ranges_server(BODY, BODY.len())?;
        let connections = connections(Duration::from_millis(500));
        let mut fetched = fetch(&connections, &url, LEN)?;
        std::thread::sleep(Duration::from_millis(1500));
        assert!(connections.kept());
        fetched.copy_to(&mut Vec::new(), LEN)?;
        drop(fetched);
        fetch(&connections, &url, LEN)?.copy_to(&mut Vec::new(), LEN)?;
        assert_eq!(stop(&connections, &url, server)?, 1);
        Ok(())
    }

    /// A body longer than the range asked for is refused, not cut short.
    #[test]
    fn bytes_past_the_range_are_an_error() -> Result<(), Box<dyn std::error::Error>> {
        let (url, server) = ranges_server(b"0123456789abc", 10)?;
        let connections = connections(REUSED_WITHIN);
        let mut got = Vec::new();
        let err = fetch(&connections, &url, 10)?.copy_to(&mut got, 10);
        assert!(
            matches!(&err, Err(HomebaseError::Protocol(why)) if why.contains("more than")),
            "{err:?}"
        );
        assert_eq!(got, b"0123456789");
        stop(&connections, &url, server)?;
        Ok(())
    }

    /// An answer that isn't the identity's (a captive portal's login page, a proxy's, its 401
    /// or 403 too), or a redirect, is the network not being there yet: offline, not a refusal.
    /// The identity's own 401 or 403 is one.
    #[test]
    fn an_answer_not_from_the_identity_is_offline() -> Result<(), Box<dyn std::error::Error>> {
        let heads: [(&[u8], bool); 6] = [
            (
                b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: 6\r\n\r\n<html>",
                false,
            ),
            (
                b"HTTP/1.1 304 Not Modified\r\nx-odin-version: test\r\ncontent-length: 0\r\n\r\n",
                false,
            ),
            (
                b"HTTP/1.1 403 Forbidden\r\ncontent-type: text/html\r\ncontent-length: 6\r\n\r\n<html>",
                false,
            ),
            (
                b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n",
                false,
            ),
            (
                b"HTTP/1.1 401 Unauthorized\r\nx-odin-version: test\r\ncontent-length: 0\r\n\r\n",
                true,
            ),
            (
                b"HTTP/1.1 403 Forbidden\r\nx-odin-version: test\r\ncontent-length: 0\r\n\r\n",
                true,
            ),
        ];
        for (head, refused) in heads {
            let (url, server) = answer_once(head)?;
            let got = fetch(&connections(REUSED_WITHIN), &url, 10);
            server.join().map_err(|_| "server panicked")??;
            match got {
                Err(e @ HomebaseError::Network(_)) if !refused => {
                    assert_eq!(e.class(), hbsync_remote::ErrorClass::Transient)
                }
                Err(HomebaseError::Denied(_)) if refused => {}
                other => panic!("{other:?}"),
            }
        }
        Ok(())
    }

    /// A refusal is this login's on its own routes, the other identity's on theirs (401 and
    /// 403) and, a 403 only, on this one's peer routes; theirs keeps its code.
    #[test]
    fn another_identitys_refusal_is_not_this_logins() -> Result<(), Box<dyn std::error::Error>> {
        let creds = crate::youauth::Credentials {
            identity: "a.example".into(),
            client_auth_token: "Y2F0".into(),
            shared_secret: "AAECAwQFBgcICQoLDA0ODw==".into(),
            zk_app_key: None,
        };
        let own = super::Client::new(&creds)?;
        let token: PeerToken = serde_json::from_value(serde_json::json!({
            "authenticationToken64": "dG9rZW4=", "sharedSecret": "AAAAAAAAAAAAAAAAAAAAAA==",
        }))?;
        let theirs = super::Client::for_peer("sam.example", &token)?;
        assert_eq!(own.whose("/api/v2/drives/x/files"), Whose::Mine);
        assert_eq!(
            own.whose("/api/v2/peer/notify/token"),
            Whose::TheirsIfForbidden
        );
        assert_eq!(theirs.whose("/api/v2/drives/x/files"), Whose::Theirs);
        // Its login: its own token's, not this identity's.
        assert_eq!(
            theirs.login_id(),
            crate::youauth::login_of("AAAAAAAAAAAAAAAAAAAAAA==")
        );
        assert_ne!(theirs.login_id(), own.login_id());
        let refused = |whose: Whose| [401, 403].map(|s| whose.refuses_me(s));
        assert_eq!(refused(Whose::Mine), [true, true]);
        assert_eq!(refused(Whose::TheirsIfForbidden), [true, false]);
        assert_eq!(refused(Whose::Theirs), [false, false]);

        // Theirs, as the identity answers it: its code kept.
        let head: &[u8] =
            b"HTTP/1.1 403 Forbidden\r\nx-odin-version: test\r\ncontent-type: application/json\r\n\
              content-length: 38\r\n\r\n{\"status\":403,\"errorCode\":\"notShared\"}";
        let (url, server) = answer_once(head)?;
        let call = connections(REUSED_WITHIN).call();
        let response = call.get(&url).header("Range", "bytes=0-9").call();
        let got = Fetched::new(call, response, "payload", 0, 9, Whose::Theirs);
        server.join().map_err(|_| "server panicked")??;
        match got {
            Err(HomebaseError::Api { error, .. }) => assert!(error.is("notShared"), "{error}"),
            other => panic!("{other:?}"),
        }
        Ok(())
    }

    /// A 403 that says the app lacks a permission key is not this login's refusal, on this
    /// identity's own routes either: it keeps its code. Another 403 there is the login's.
    #[test]
    fn a_missing_permission_key_is_not_the_logins_refusal() -> Result<(), Box<dyn std::error::Error>>
    {
        let refused = |head: &'static [u8]| -> Result<HomebaseError, Box<dyn std::error::Error>> {
            let (url, server) = answer_once(head)?;
            let call = connections(REUSED_WITHIN).call();
            let answer = super::checked(call.post(&url).send_empty(), "upload", Whose::Mine);
            server.join().map_err(|_| "server panicked")??;
            Ok(answer.err().ok_or("answered")?)
        };
        let lacking: &[u8] = b"HTTP/1.1 403 Forbidden\r\nx-odin-version: test\r\ncontent-type: application/json\r\n\
              content-length: 72\r\n\r\n{\"status\":403,\"errorCode\":\"missingPermissionKey\",\"permissionKeys\":[210]}";
        match refused(lacking)? {
            HomebaseError::Api { error, .. } => {
                assert!(error.is("missingPermissionKey"), "{error}");
                assert_eq!(error.status, 403);
            }
            other => panic!("{other:?}"),
        }
        let other: &[u8] =
            b"HTTP/1.1 403 Forbidden\r\nx-odin-version: test\r\ncontent-type: application/json\r\n\
              content-length: 40\r\n\r\n{\"status\":403,\"errorCode\":\"noErrorCode\"}";
        let answer = refused(other)?;
        assert!(matches!(answer, HomebaseError::Denied(_)), "{answer:?}");
        Ok(())
    }

    /// A body that stops coming ends the read after the idle time, though the call has no
    /// overall timeout.
    #[test]
    fn a_stalled_body_times_out() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/", listener.local_addr()?);
        let server = std::thread::spawn(move || -> std::io::Result<()> {
            let (mut socket, _) = listener.accept()?;
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request)?;
            // A body declared long: an HTTP filter on the way (a virus scanner's, on loopback
            // too) may hold one of 64 KiB or less back until it is whole, and the ten bytes
            // with it (#599: measured, ESET on Windows; from 128 KiB it streams).
            let head = b"HTTP/1.1 200 OK\r\ncontent-length: 131072\r\n\r\n0123456789";
            socket.write_all(head)?;
            socket.flush()?;
            // Alive, but sends nothing more.
            std::thread::sleep(Duration::from_millis(1500));
            Ok(())
        });
        let idle = Duration::from_millis(200);
        let began = Instant::now();
        let mut body = agent_with(idle).get(&url).call()?.into_body().into_reader();
        let mut got = Vec::new();
        let result = body.read_to_end(&mut got);
        let took = began.elapsed();
        assert!(result.is_err(), "read {} bytes", got.len());
        assert_eq!(got, b"0123456789");
        assert!(took >= idle && took < Duration::from_secs(1), "{took:?}");
        drop(body);
        server.join().map_err(|_| "server panicked")??;
        Ok(())
    }

    #[test]
    fn content_ranges_parse() {
        assert_eq!(content_range("bytes 16-47/112"), Some((16, 47, 112)));
        assert_eq!(content_range("bytes 0-0/1"), Some((0, 0, 1)));
        for bad in [
            "bytes */112",
            "bytes 16-47/*",
            "items 0-1/2",
            "bytes 16/112",
            "",
        ] {
            assert_eq!(content_range(bad), None, "{bad}");
        }
    }

    /// An upload's answer may take longer the larger it is: 6400 s more at 50 GiB.
    #[test]
    fn a_large_uploads_answer_may_take_longer() {
        assert_eq!(answer_within(1000), ANSWER);
        assert_eq!(answer_within(4 << 30), ANSWER + Duration::from_secs(512));
        assert_eq!(answer_within(50 << 30), ANSWER + Duration::from_secs(6400));
    }
}
