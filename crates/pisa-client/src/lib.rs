//! Async client for the pisa Lean server.
//!
//! ```no_run
//! # async fn demo() -> Result<(), pisa_client::Error> {
//! let client = pisa_client::Client::new("http://localhost:8000")?;
//!
//! let result = client.check("import Mathlib\ntheorem t : 2 + 2 = 4 := by norm_num").await?;
//! assert!(result.ok);
//!
//! let session = client.start_session("theorem t (n : Nat) : n + 0 = n := by sorry").await?;
//! let step = client.apply_tactic(&session.states[0].id, "simp").await?;
//! assert!(step.complete);
//! let verdict = client
//!     .check_session(&session.id, "theorem t (n : Nat) : n + 0 = n := by simp")
//!     .await?;
//! assert!(verdict.ok);
//!
//! // Keep accepted code as a module, and build on it without re-checking it.
//! let base = client.create_snapshot("import Mathlib\ndef double (n : Nat) := 2 * n").await?;
//! let base = base.snapshot.expect("kept");
//! let next = client.check(&format!("{}\nexample : double 2 = 4 := rfl", base.header)).await?;
//! assert!(next.ok);
//! // The snapshot keeps the module; deleting it lets the module go.
//! client.delete_snapshot(&base.id).await?;
//!
//! // A long check as a job, which outlives the request and its proxies.
//! let job = client.submit_check("import Mathlib\ntheorem t : 2 + 2 = 4 := by norm_num").await?;
//! let result = client.wait_job(&job).await?;
//! assert!(result.ok);
//!
//! let hits = client
//!     .search(&pisa_client::Query {
//!         description: Some("trace of a density matrix is one".into()),
//!         ..Default::default()
//!     })
//!     .await?
//!     .hits;
//! # Ok(()) }
//! ```

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::time::Duration;

use pisa_protocol::api::{
    ApplyTacticRequest, CheckBatchItem, CheckBatchRequest, CheckBatchResponse, CheckRequest,
    CheckSessionRequest, CreateSnapshotRequest, ErrorResponse, RebuildSnapshotsRequest,
    StartSessionRequest, UpdateSnapshotRequest, VerifySnapshotRequest,
};
use pisa_protocol::search::{
    FlagDescriptionRequest, FlagDescriptionResponse, GetDeclarationResponse, PutReferencesRequest,
    ReferencesResponse, ResolveRequest, ResolveResponse, SearchRequest, SearchResponse,
};
use reqwest::Url;
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use pisa_protocol::api::{
    self, AcceptPair, AcceptResponse, Allow, AmendedHoles, Amendment, Amends, ApplyTacticResponse,
    AtPosition, AuditAssumption, AuditComparison, AuditFork, AuditLink, AuditReview,
    AuditSnapshotsResponse, AuditSummary, AuditSwap, AuditTarget, AuditThrough, AuditUnlinked,
    AuditUnproved, AuditUnsettled, Change, CheckResult, CreateSnapshotResponse, Declaration,
    DeclarationChange, DeleteSnapshotResponse, Detail, Document, DocumentGoals, DocumentProbes,
    Environment, ErrorKind, Export, GoalsAt, GoalsMode, Health, HealthStatus, Inherited, JobKind,
    JobStatus, LeftOut, LeftOutReason, LinePos, ListAcceptancesResponse, ListDependentsResponse,
    ListEnvironmentsResponse, ListSnapshotsResponse, Message, NameRunRequest, NamedRun, PairError,
    PairErrorKind, Pos, ProbeAt, ProbeResult, ProofStatus, RebuildCreated, RebuildFailed,
    RebuildItem, RebuildReplaced, RebuildSkipped, RebuildSnapshotsResponse, RebuildSuperseded,
    Refusal, Refutation, Refutes, Replacement, Replaces, ResubmitItem, ResubmitSnapshotsResponse,
    ReviewDeclaration, ReviewOrigin, RunImport, Session, Severity, Snapshot, SnapshotDetail, Sorry,
    State, Superseded, TacticInfo, TermInfo, VerifyFailure, VerifySnapshotResponse,
};
pub use pisa_protocol::scope::Scope;
pub use pisa_protocol::search::{
    DeclarationDetail, Description, Flags, Format, Hit, Query, QueryResult, Reference,
    ReferenceRev, Resolution, SearchHealth, SnapshotScope, Suggestion,
};

const DEFAULT_TIMEOUT: u64 = 60;

/// How long each look at a job waits for it: well short of the 60 s at which
/// proxies cut requests off, which async requests are there to avoid.
const JOB_WAIT: Duration = Duration::from_secs(25);

/// How much longer than its wait a look at a job may take.
const JOB_SLACK: Duration = Duration::from_secs(30);

/// A request sent with `Prefer: respond-async`: its job, whose answer is a
/// `T`. Anyone with its id can read the answer or cancel it, so keep it
/// secret; the server keeps the answer for an hour after the job is done (a day
/// for a snapshot's create and a run's acceptance).
#[derive(Debug)]
pub struct Job<T> {
    pub id: String,
    pub kind: JobKind,
    answer: PhantomData<fn() -> T>,
}

impl<T> Job<T> {
    /// A job submitted earlier, e.g. by another process, by its id and kind.
    pub fn new(id: impl Into<String>, kind: JobKind) -> Self {
        Job {
            id: id.into(),
            kind,
            answer: PhantomData,
        }
    }
}

impl<T> Clone for Job<T> {
    fn clone(&self) -> Self {
        Job::new(self.id.clone(), self.kind)
    }
}

/// Where a job stands.
#[derive(Debug, Clone)]
pub enum JobPoll<T> {
    /// Queued or running.
    Pending(api::Job),
    /// Done: what its request would have answered.
    Done(T),
}

/// Options for [`Client::check_with`].
#[derive(Debug, Clone, Default)]
pub struct CheckOptions {
    /// Extra detail, e.g. [`Detail::Tactics`] for the goals before and after
    /// every tactic.
    pub detail: Vec<Detail>,
    /// Up to 64 positions to report on, in [`CheckResult::at`]: the tactic
    /// at each, and with [`Detail::Terms`] the term there and the type Lean
    /// expected it to have. Ask about them all in one check: each check
    /// elaborates the code again.
    pub at: Vec<Pos>,
    /// A snapshot, e.g. the spec the code is meant to replace, whose
    /// statements the code's must keep: a declaration of both with another
    /// kind or type is in [`CheckResult::changes`] and `reasons`, and the
    /// check isn't `ok`. [`Client::check_with`] only; a batch ignores it.
    pub against: Option<String>,
}

/// Options for [`Client::create_snapshot_with`].
#[derive(Debug, Clone, Default)]
pub struct CreateSnapshotOptions {
    /// Whether to run the kernel re-check, which runs by default for the code
    /// itself. `true` also re-checks the imports, so the snapshot ends
    /// `verified` or the check has an error. `false` skips it, but for
    /// module-system code, and the snapshot stays not `verified`.
    pub verify: Option<bool>,
    /// Labels for the new snapshot.
    pub labels: BTreeMap<String, String>,
    /// An idempotency key: a retried create with the same key returns the
    /// snapshot the first one made, as it is, ignoring the other options.
    pub key: Option<String>,
    /// The snapshot this code replaces. It is kept only if it keeps that
    /// snapshot's statements; otherwise the check is not `ok`, its `reasons`
    /// say what changed, and there is no snapshot. It must be a head, one
    /// that no snapshot replaces, unless `fork` is set.
    pub replaces: Option<Replaces>,
    /// Lets `replaces` name a snapshot that another replaces already, which
    /// forks the run. Otherwise the check's error is a `conflict`, and the
    /// response's `heads` are the snapshots to replace instead.
    pub fork: bool,
    /// A spec's holes: the definitions it leaves for the snapshots that
    /// replace it to change, which those inherit and may change without
    /// `allow`. Not with `replaces`; empty sends none.
    pub holes: Vec<String>,
    /// The spec this code, a spec of its own, amends, and why: the response's
    /// `amendment` says what changed. Not with `replaces`;
    /// [`resubmit_snapshots`](Client::resubmit_snapshots) carries the amended
    /// spec's run over.
    pub amends: Option<Amends>,
    /// A spec's target this code refutes, by proving `¬` its statement on
    /// the spec: the response's `refutation` names the theorem. Alone among
    /// `replaces`, `holes` and `amends`.
    pub refutes: Option<Refutes>,
    /// [`Detail::Declarations`] for every field of the check's declarations.
    pub detail: Vec<Detail>,
    /// A name for the run this snapshot starts, unique in its version, so
    /// that code can `import PisaRun.<name>`, which imports the run's head.
    /// Not with `replaces`. A name another run has is a `conflict` in the
    /// check's error, unless the create amends that run's spec, which takes
    /// the name over.
    pub name: Option<String>,
}

/// Options for [`Client::create_spec`].
#[derive(Debug, Clone, Default)]
pub struct SpecOptions {
    /// The definitions its proofs may fill; see
    /// [`CreateSnapshotOptions::holes`].
    pub holes: Vec<String>,
    /// The name of the run it starts; see [`CreateSnapshotOptions::name`].
    pub name: Option<String>,
    pub verify: Option<bool>,
    pub labels: BTreeMap<String, String>,
    pub key: Option<String>,
    pub detail: Vec<Detail>,
}

/// Options for [`Client::create_proof`].
#[derive(Debug, Clone, Default)]
pub struct ProofOptions {
    /// The definitions whose values it may change besides the spec's holes;
    /// see [`Allow`].
    pub allow: Vec<String>,
    /// Replace a snapshot that is replaced already, starting a branch; see
    /// [`CreateSnapshotOptions::fork`]. Then no conflict is followed.
    pub fork: bool,
    pub verify: Option<bool>,
    pub labels: BTreeMap<String, String>,
    pub key: Option<String>,
    pub detail: Vec<Detail>,
}

/// Options for [`Client::amend_spec`].
#[derive(Debug, Clone, Default)]
pub struct AmendOptions {
    /// The new spec's holes; `None` keeps the amended spec's, and an empty
    /// list leaves none.
    pub holes: Option<Vec<String>>,
    /// A name for its run: only the one the amended spec's run has, which
    /// the new spec's run takes over anyway.
    pub name: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub key: Option<String>,
    pub detail: Vec<Detail>,
}

/// Options for [`Client::refute`].
#[derive(Debug, Clone, Default)]
pub struct RefuteOptions {
    pub labels: BTreeMap<String, String>,
    pub key: Option<String>,
    pub detail: Vec<Detail>,
}

/// How many heads [`Client::create_proof`] follows after a conflict.
const FOLLOW_HEADS: usize = 3;

/// Options for [`Client::delete_snapshot_with`].
#[derive(Debug, Clone, Default)]
pub struct DeleteSnapshotOptions {
    /// Delete the snapshots that replace the snapshot too, directly or
    /// through others, and splice nothing: a whole branch of a run goes. What
    /// the snapshot replaced is a head again if nothing else replaces it.
    pub with_replacers: bool,
}

/// Options for [`Client::audit_snapshots_against_with`].
#[derive(Debug, Clone, Default)]
pub struct AuditOptions {
    /// Definitions the heads may change besides the spec's holes.
    pub allow: Vec<String>,
    /// Also list, for each spec snapshot and head, what a reviewer reads:
    /// [`AuditSnapshotsResponse::review`].
    pub review: bool,
    /// With `review`, the most declarations the list holds over all its
    /// entries, 1 to 10,000; the server's 1,000 unless set.
    /// [`AuditSnapshotsResponse::review_left_out`] counts the rest.
    pub review_limit: Option<u32>,
}

/// Options for [`Client::export_run_with`].
#[derive(Debug, Clone, Default)]
pub struct ExportOptions {
    /// Definitions the heads may change besides the spec's holes, as for the
    /// audit.
    pub allow: Vec<String>,
    /// `palomar` for one pair of the run as a Palomar package, in
    /// `palomar/` of the tar.gz.
    pub profile: Option<String>,
    /// With `profile`, the pair to package, from 1 as `comparator/<n>.json`
    /// numbers them; needed unless the run has one pair.
    pub pair: Option<u32>,
    /// With `profile`, the challenge's module name; `Challenge` unless set.
    pub challenge_module: Option<String>,
    /// With `profile`, the solution's module name; `Solution` unless set.
    pub solution_module: Option<String>,
}

/// Options for [`Client::accept_run`].
#[derive(Debug, Clone)]
pub struct AcceptOptions {
    /// Definitions the heads may change besides the spec's holes, as for the
    /// audit.
    pub allow: Vec<String>,
    /// Also run the external kernels Lean bundles (true by default).
    pub paranoid: bool,
    /// Each pair's limit in seconds, for its exports and comparator; the
    /// server's default (600) unless set, not the client's timeout.
    pub timeout: Option<u64>,
}

impl Default for AcceptOptions {
    fn default() -> Self {
        AcceptOptions {
            allow: Vec::new(),
            paranoid: true,
            timeout: None,
        }
    }
}

/// Options for [`Client::document_goals`].
#[derive(Debug, Clone, Default)]
pub struct GoalsOptions {
    /// Answer only if the document is at this revision, else a `conflict`.
    pub revision: Option<u64>,
    /// The goals before the tactic at each position (the default), or after.
    pub mode: GoalsMode,
}

/// Options for [`Client::rebuild_snapshots`].
#[derive(Debug, Clone, Default)]
pub struct RebuildOptions {
    /// Only plan: create each item's `code` with its `labels`, `key` and
    /// `replaces`, a level at a time.
    pub dry_run: bool,
    /// Rebuild even though `to`, created without `replaces`, changes what
    /// `from` states.
    pub allow_changes: bool,
    /// Once every item is created, delete the old snapshots whose copies
    /// replace them, from the top down. `from` stays.
    pub retire: bool,
    /// The kernel re-check for each create; see
    /// [`CreateSnapshotOptions::verify`].
    pub verify: Option<bool>,
}

/// Options for [`Client::settle_run`].
#[derive(Debug, Clone, Default)]
pub struct SettleOptions {
    /// As the audit's `allow`.
    pub allow: Vec<String>,
    /// Only plan.
    pub dry_run: bool,
    /// The kernel re-check for each create; see
    /// [`CreateSnapshotOptions::verify`].
    pub verify: Option<bool>,
}

/// Options for [`Client::resubmit_snapshots`].
#[derive(Debug, Clone, Default)]
pub struct ResubmitOptions {
    /// Only plan: compare each head with the amending spec.
    pub dry_run: bool,
    /// The new snapshots' labels; by default each head's.
    pub labels: Option<BTreeMap<String, String>>,
    /// The kernel re-check for each create; see
    /// [`CreateSnapshotOptions::verify`].
    pub verify: Option<bool>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid server URL: {0}")]
    Url(String),
    /// The request was refused before it was sent, as one the server would
    /// misread, e.g. an audit against no snapshot.
    #[error("invalid request: {0}")]
    Invalid(String),
    /// The server could not be reached or sent something unreadable.
    #[error("request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// The server refused the request; `kind` says why. A submit that the
    /// server answered at once, not by queueing a job, is `internal` with the
    /// answer's status. Kinds `lean`, `policy`, `timeout`, `out_of_memory`,
    /// `crash`, `recursion_limit` and `heartbeat_limit` mean the input itself
    /// failed, which during proof search is an ordinary dead end. Kind
    /// `worker_lost` means the job was lost; the client sends it again only
    /// where that is safe, as for a check, and `resend_safe` says whether
    /// sending it again is, as the server said: `None` for any other kind.
    #[error("{kind:?} ({status}): {message}")]
    Server {
        status: u16,
        kind: ErrorKind,
        message: String,
        resend_safe: Option<bool>,
    },
}

impl Error {
    pub fn kind(&self) -> Option<ErrorKind> {
        match self {
            Error::Server { kind, .. } => Some(*kind),
            _ => None,
        }
    }
}

/// When and how often a client sends a request again: after a 429, which
/// says nothing ran, and, for a request that is safe to send twice, after a
/// 502, 503 or 504, or a connection that failed or dropped. Each wait is
/// random, up to twice the last one's bound, from `base_delay` to
/// `max_delay`, and at least the server's `Retry-After`. No attempt starts
/// later than `deadline` after the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Attempts in all, the first included: 1 sends each request once.
    pub attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub deadline: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            attempts: 4,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            deadline: Duration::from_secs(300),
        }
    }
}

impl RetryPolicy {
    /// Each request once, as it is.
    pub fn none() -> Self {
        RetryPolicy {
            attempts: 1,
            ..RetryPolicy::default()
        }
    }

    /// How long to wait before the next attempt, after `made` attempts and
    /// `elapsed` since the first, with the server's `retry_after`, if any;
    /// `None` when no attempt is left. `jitter`, in `[0, 1)`, picks the wait
    /// below its bound.
    fn delay(
        &self,
        made: u32,
        elapsed: Duration,
        retry_after: Option<Duration>,
        jitter: f64,
    ) -> Option<Duration> {
        if made >= self.attempts {
            return None;
        }
        let doubled = 2u32.saturating_pow(made.saturating_sub(1));
        let bound = self.max_delay.min(self.base_delay.saturating_mul(doubled));
        let wait = bound.mul_f64(jitter).max(retry_after.unwrap_or_default());
        (elapsed + wait <= self.deadline).then_some(wait)
    }
}

/// Whether a request may be sent again; see [`RetryPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Repeat {
    /// Sending it twice does what sending it once does: a read, a check, a
    /// tactic, or a create, which carries a key. Sent again after a 429, a
    /// 502, 503 or 504, or a connection that failed or dropped.
    Safe,
    /// Sent again only when nothing ran: after a 429, or a connection that
    /// never opened.
    Unsafe,
    /// Never sent again, as `/health`, whose 503 is an answer.
    Never,
}

/// A response, read whole.
struct Answer {
    status: reqwest::StatusCode,
    body: bytes::Bytes,
}

impl Answer {
    /// The error a non-2xx answer is.
    fn ok(self) -> Result<Self, Error> {
        match self.status.is_success() {
            true => Ok(self),
            false => Err(server_failure(
                self.status,
                &String::from_utf8_lossy(&self.body),
            )),
        }
    }

    /// The answer as JSON, or the error it is.
    fn json<T: DeserializeOwned>(self) -> Result<T, Error> {
        let answer = self.ok()?;
        serde_json::from_slice(&answer.body).map_err(|e| Error::Server {
            status: answer.status.as_u16(),
            kind: ErrorKind::Internal,
            message: format!("an answer that doesn't read: {e}"),
            resend_safe: None,
        })
    }
}

/// The HTTP client for a server, sending `headers` with each request: it
/// gives up connecting after 10 s, and notices a dead connection in about a
/// minute. It sets no limit on an answer, as a create may take minutes.
fn http_client(headers: reqwest::header::HeaderMap) -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(10))
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_keepalive_interval(Duration::from_secs(10))
        .tcp_keepalive_retries(3)
        .build()
        .map_err(|e| Error::Invalid(e.to_string()))
}

/// A random number in `[0, 1)`.
fn jitter() -> f64 {
    (uuid::Uuid::new_v4().as_u128() >> 75) as f64 / (1u64 << 53) as f64
}

/// A server's base URL and the HTTP client that talks to it.
#[derive(Debug, Clone)]
struct Endpoint {
    http: reqwest::Client,
    base: Url,
    retry: RetryPolicy,
    /// What every request sends: the scope and the client's own headers,
    /// which `http` was built with.
    headers: reqwest::header::HeaderMap,
}

impl Endpoint {
    fn new(base_url: &str) -> Result<Self, Error> {
        let base = Url::parse(base_url).map_err(|e| Error::Url(e.to_string()))?;
        let headers = reqwest::header::HeaderMap::new();
        Ok(Endpoint {
            http: http_client(headers.clone())?,
            base,
            retry: RetryPolicy::default(),
            headers,
        })
    }

    /// Sends `headers` with every request from now on.
    fn set_headers(&mut self, headers: reqwest::header::HeaderMap) -> Result<(), Error> {
        self.http = http_client(headers.clone())?;
        self.headers = headers;
        Ok(())
    }

    fn url(&self, path: &str) -> Result<Url, Error> {
        // Path segments are pushed individually so keys are percent-encoded.
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| Error::Url(self.base.to_string()))?
            .pop_if_empty()
            .extend(path.split('/'));
        Ok(url)
    }

    /// Sends `req` and reads its answer whole, sending it again as the
    /// policy and `repeat` allow.
    async fn send(&self, req: reqwest::RequestBuilder, repeat: Repeat) -> Result<Answer, Error> {
        let started = tokio::time::Instant::now();
        let mut made = 0;
        loop {
            let attempt = req
                .try_clone()
                .ok_or_else(|| Error::Invalid("a request that can't be sent again".into()))?;
            made += 1;
            let (outcome, retry_after) = match attempt.send().await {
                Ok(r) => {
                    let status = r.status();
                    let retry_after = (r.headers().get(reqwest::header::RETRY_AFTER))
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse().ok())
                        .map(Duration::from_secs);
                    let body = r.bytes().await.map(|body| Answer { status, body });
                    (body, retry_after)
                }
                Err(e) => (Err(e), None),
            };
            let again = match (&outcome, repeat) {
                (_, Repeat::Never) => false,
                (Ok(a), _) if a.status == reqwest::StatusCode::TOO_MANY_REQUESTS => true,
                (Ok(a), Repeat::Safe) => matches!(a.status.as_u16(), 502..=504),
                (Ok(_), Repeat::Unsafe) => false,
                (Err(e), Repeat::Safe) => {
                    e.is_connect() || e.is_timeout() || e.is_request() || e.is_body()
                }
                (Err(e), Repeat::Unsafe) => e.is_connect(),
            };
            let wait = again
                .then(|| (self.retry).delay(made, started.elapsed(), retry_after, jitter()))
                .flatten();
            match wait {
                Some(wait) => tokio::time::sleep(wait).await,
                None => return Ok(outcome?),
            }
        }
    }

    async fn health(&self) -> Result<Health, Error> {
        let a = self.send(self.http.get(self.url("health")?), Repeat::Never);
        let a = a.await?;
        if a.status != reqwest::StatusCode::SERVICE_UNAVAILABLE {
            return a.json();
        }
        // A draining server answers 503 with its health: an answer, where a
        // 503 from anything else, such as a proxy, is an error.
        let text = String::from_utf8_lossy(&a.body);
        serde_json::from_str(&text).map_err(|_| server_failure(a.status, &text))
    }

    async fn get<T: DeserializeOwned>(&self, url: Url) -> Result<T, Error> {
        self.send(self.http.get(url), Repeat::Safe).await?.json()
    }

    async fn delete<T: DeserializeOwned>(&self, url: Url) -> Result<T, Error> {
        self.send(self.http.delete(url), Repeat::Unsafe)
            .await?
            .json()
    }

    /// A DELETE whose success has no body, such as a 204.
    async fn delete_empty(&self, url: Url) -> Result<(), Error> {
        self.send(self.http.delete(url), Repeat::Unsafe)
            .await?
            .ok()?;
        Ok(())
    }

    /// A GET whose answer isn't JSON, such as a tar.gz.
    async fn get_bytes(&self, url: Url) -> Result<Vec<u8>, Error> {
        let a = self.send(self.http.get(url), Repeat::Safe).await?;
        Ok(a.ok()?.body.to_vec())
    }

    async fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        repeat: Repeat,
    ) -> Result<T, Error> {
        self.post_to(self.url(path)?, body, repeat).await
    }

    /// POSTs `body`, if any, with `Prefer: respond-async`; returns the job
    /// the server queued. Any other success, i.e. an answer at once, is an
    /// [`Error::Server`] of kind [`ErrorKind::Internal`], as is an answer
    /// that isn't pisa's.
    async fn submit<B: Serialize, T>(
        &self,
        url: Url,
        body: Option<&B>,
        repeat: Repeat,
    ) -> Result<Job<T>, Error> {
        let mut req = self.http.post(url).header("prefer", "respond-async");
        if let Some(body) = body {
            req = req.json(body);
        }
        let a = self.send(req, repeat).await?.ok()?;
        if a.status != reqwest::StatusCode::ACCEPTED {
            return Err(Error::Server {
                status: a.status.as_u16(),
                kind: ErrorKind::Internal,
                message: "the server answered at once instead of queueing a job, as it does \
                    for a dry run"
                    .into(),
                resend_safe: None,
            });
        }
        let job: api::Job = a.json()?;
        Ok(Job::new(job.id, job.kind))
    }

    async fn post_to<B: Serialize, T: DeserializeOwned>(
        &self,
        url: Url,
        body: &B,
        repeat: Repeat,
    ) -> Result<T, Error> {
        self.send(self.http.post(url).json(body), repeat)
            .await?
            .json()
    }

    async fn patch<B: Serialize, T: DeserializeOwned>(
        &self,
        url: Url,
        body: &B,
    ) -> Result<T, Error> {
        let req = self.http.patch(url).json(body);
        self.send(req, Repeat::Unsafe).await?.json()
    }

    async fn put<B: Serialize, T: DeserializeOwned>(&self, url: Url, body: &B) -> Result<T, Error> {
        let req = self.http.put(url).json(body);
        self.send(req, Repeat::Unsafe).await?.json()
    }

    /// A PUT whose success has no body, such as a 204.
    async fn put_empty<B: Serialize>(&self, url: Url, body: &B) -> Result<(), Error> {
        let req = self.http.put(url).json(body);
        self.send(req, Repeat::Unsafe).await?.ok()?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Client {
    endpoint: Endpoint,
    version: Option<String>,
    timeout: u64,
}

impl Client {
    pub fn new(base_url: &str) -> Result<Self, Error> {
        Ok(Client {
            endpoint: Endpoint::new(base_url)?,
            version: None,
            timeout: DEFAULT_TIMEOUT,
        })
    }

    /// Checks, starts sessions, creates, lists, audits and searches against
    /// this worker pool version or alias instead of the server's default.
    /// Session, state and snapshot ids carry their own version, so calls that
    /// take one don't send it. Search answers for the version of its index
    /// and of its snapshots, and any other is [`ErrorKind::NotFound`].
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Sends every request in `scope`, as the `Pisa-Scope` header: what a
    /// request creates carries these labels, and what it names or reaches
    /// must, else it is [`ErrorKind::NotFound`]. Run names and idempotency
    /// keys are unique within a scope. An empty scope sends no header.
    pub fn with_scope(self, scope: &BTreeMap<String, String>) -> Result<Self, Error> {
        let scope = Scope::new(scope.clone()).map_err(Error::Invalid)?;
        self.with_scope_groups(&scope)
    }

    /// Sends every request in `scope`, which may hold several groups, some
    /// read-only (see [`Scope::parse`]). Otherwise as [`Client::with_scope`],
    /// which is one editable group: it replaces any earlier scope, and an
    /// empty scope sends no header.
    pub fn with_scope_groups(mut self, scope: &Scope) -> Result<Self, Error> {
        let mut headers = self.endpoint.headers.clone();
        headers.remove(pisa_protocol::scope::HEADER);
        if !scope.is_empty() {
            let value = reqwest::header::HeaderValue::from_str(&scope.header())
                .map_err(|e| Error::Invalid(format!("the scope can't be a header: {e}")))?;
            headers.insert(pisa_protocol::scope::HEADER, value);
        }
        self.endpoint.set_headers(headers)?;
        Ok(self)
    }

    /// Sends header `name` with `value` with every request, such as
    /// `authorization` with `Bearer <token>` for a gateway in front of the
    /// server that asks for one. Naming a header again replaces its value.
    /// Values are kept out of `Debug` output, as they may be credentials.
    pub fn with_header(mut self, name: &str, value: &str) -> Result<Self, Error> {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| Error::Invalid(format!("{name:?} can't be a header's name: {e}")))?;
        let mut value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|e| Error::Invalid(format!("the value of {name} can't be a header: {e}")))?;
        value.set_sensitive(true);
        let mut headers = self.endpoint.headers.clone();
        headers.insert(name, value);
        self.endpoint.set_headers(headers)?;
        Ok(self)
    }

    /// Sends requests again as `retry` says, instead of the default policy:
    /// [`RetryPolicy::none`] sends each once.
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.endpoint.retry = retry;
        self
    }

    /// Lean's time limit per request, in seconds (default 60).
    pub fn with_timeout(mut self, seconds: u64) -> Self {
        self.timeout = seconds;
        self
    }

    /// The server's health: whether it is up or draining, and its workers. A
    /// draining server's 503 is returned, not an error.
    pub async fn health(&self) -> Result<Health, Error> {
        self.endpoint.health().await
    }

    /// Checks one piece of code. `ok` is the verdict; a check that could not
    /// complete has `error` set rather than failing.
    pub async fn check(&self, code: &str) -> Result<CheckResult, Error> {
        self.check_with(code, &CheckOptions::default()).await
    }

    /// Like [`Client::check`], also returning what `options` asks for.
    pub async fn check_with(
        &self,
        code: &str,
        options: &CheckOptions,
    ) -> Result<CheckResult, Error> {
        let req = self.check_request(code, options);
        self.post("check", &req, Repeat::Safe).await
    }

    /// Like [`Client::check`], as a job: see [`Client::wait_job`].
    pub async fn submit_check(&self, code: &str) -> Result<Job<CheckResult>, Error> {
        self.submit_check_with(code, &CheckOptions::default()).await
    }

    /// Like [`Client::check_with`], as a job.
    pub async fn submit_check_with(
        &self,
        code: &str,
        options: &CheckOptions,
    ) -> Result<Job<CheckResult>, Error> {
        let req = self.check_request(code, options);
        self.endpoint
            .submit(self.endpoint.url("check")?, Some(&req), Repeat::Safe)
            .await
    }

    fn check_request(&self, code: &str, options: &CheckOptions) -> CheckRequest {
        CheckRequest {
            code: code.to_string(),
            version: self.version.clone(),
            timeout: self.timeout,
            detail: options.detail.clone(),
            at: options.at.clone(),
            against: options.against.clone(),
        }
    }

    /// Checks several pieces of code in one request, up to 128. Results come
    /// back in the order of `codes`; each one's failures are in its own
    /// `error`.
    pub async fn check_batch<I, C>(&self, codes: I) -> Result<Vec<CheckResult>, Error>
    where
        I: IntoIterator<Item = C>,
        C: AsRef<str>,
    {
        self.check_batch_with(codes, &CheckOptions::default()).await
    }

    /// Like [`Client::check_batch`], returning what `options` asks for with
    /// every piece of code, its positions in that code.
    pub async fn check_batch_with<I, C>(
        &self,
        codes: I,
        options: &CheckOptions,
    ) -> Result<Vec<CheckResult>, Error>
    where
        I: IntoIterator<Item = C>,
        C: AsRef<str>,
    {
        let req = CheckBatchRequest {
            items: codes
                .into_iter()
                .map(|code| CheckBatchItem {
                    code: code.as_ref().to_string(),
                })
                .collect(),
            version: self.version.clone(),
            timeout: self.timeout,
            detail: options.detail.clone(),
            at: options.at.clone(),
        };
        let resp: CheckBatchResponse = self.post("check/batch", &req, Repeat::Safe).await?;
        let mut results = resp.results;
        // An item no worker took in time, or whose worker was lost, is sent
        // again alone, as a 429 or a 503 of `/check` would be.
        let started = tokio::time::Instant::now();
        let retry_after = Duration::from_secs(api::RETRY_AFTER_SECS);
        for made in 1.. {
            let failed: Vec<usize> = (results.iter().enumerate())
                .filter(|(_, r)| {
                    (r.error.as_ref()).is_some_and(|e| {
                        matches!(
                            e.kind,
                            ErrorKind::Capacity | ErrorKind::Unavailable | ErrorKind::WorkerLost
                        )
                    })
                })
                .map(|(i, _)| i)
                .collect();
            let retry = self.endpoint.retry;
            let wait = retry.delay(made, started.elapsed(), Some(retry_after), jitter());
            let (false, Some(wait)) = (failed.is_empty(), wait) else {
                break;
            };
            tokio::time::sleep(wait).await;
            let again = CheckBatchRequest {
                items: failed.iter().map(|&i| req.items[i].clone()).collect(),
                ..req.clone()
            };
            let resp: CheckBatchResponse = self.post("check/batch", &again, Repeat::Safe).await?;
            for (i, r) in failed.into_iter().zip(resp.results) {
                results[i] = r;
            }
        }
        Ok(results)
    }

    /// Runs code containing `sorry` and returns one proof state per `sorry`.
    pub async fn start_session(&self, code: &str) -> Result<Session, Error> {
        self.post(
            "sessions",
            &self.start_session_request(code),
            Repeat::Unsafe,
        )
        .await
    }

    /// Like [`Client::start_session`], as a job.
    pub async fn submit_start_session(&self, code: &str) -> Result<Job<Session>, Error> {
        let req = self.start_session_request(code);
        self.endpoint
            .submit(self.endpoint.url("sessions")?, Some(&req), Repeat::Unsafe)
            .await
    }

    fn start_session_request(&self, code: &str) -> StartSessionRequest {
        StartSessionRequest {
            code: code.to_string(),
            version: self.version.clone(),
            timeout: self.timeout,
        }
    }

    /// Applies one tactic to a proof state. A tactic Lean rejects is an
    /// [`Error::Server`] of kind [`ErrorKind::Lean`].
    pub async fn apply_tactic(
        &self,
        state_id: &str,
        tactic: &str,
    ) -> Result<ApplyTacticResponse, Error> {
        self.post(
            &format!("states/{state_id}/tactic"),
            &self.apply_tactic_request(tactic),
            Repeat::Safe,
        )
        .await
    }

    /// Like [`Client::apply_tactic`], as a job.
    pub async fn submit_apply_tactic(
        &self,
        state_id: &str,
        tactic: &str,
    ) -> Result<Job<ApplyTacticResponse>, Error> {
        let url = self.endpoint.url(&format!("states/{state_id}/tactic"))?;
        let req = self.apply_tactic_request(tactic);
        self.endpoint.submit(url, Some(&req), Repeat::Safe).await
    }

    fn apply_tactic_request(&self, tactic: &str) -> ApplyTacticRequest {
        ApplyTacticRequest {
            tactic: tactic.to_string(),
            timeout: self.timeout,
        }
    }

    /// Re-checks a completed proof from scratch and confirms it proves the
    /// statements the session started from.
    pub async fn check_session(&self, session_id: &str, code: &str) -> Result<CheckResult, Error> {
        self.check_session_with(session_id, code, &[]).await
    }

    /// Like [`Client::check_session`], with [`Detail::Declarations`] for
    /// every field of the declarations.
    pub async fn check_session_with(
        &self,
        session_id: &str,
        code: &str,
        detail: &[Detail],
    ) -> Result<CheckResult, Error> {
        let req = self.check_session_request(code, detail);
        self.post(&format!("sessions/{session_id}/check"), &req, Repeat::Safe)
            .await
    }

    /// Like [`Client::check_session`], as a job.
    pub async fn submit_check_session(
        &self,
        session_id: &str,
        code: &str,
    ) -> Result<Job<CheckResult>, Error> {
        let url = self.endpoint.url(&format!("sessions/{session_id}/check"))?;
        let req = self.check_session_request(code, &[]);
        self.endpoint.submit(url, Some(&req), Repeat::Safe).await
    }

    /// Closes a session, and its states with it.
    pub async fn close_session(&self, session_id: &str) -> Result<(), Error> {
        let mut url = self.endpoint.url("sessions")?;
        url.path_segments_mut()
            .map_err(|_| Error::Url(session_id.to_string()))?
            .push(session_id);
        self.endpoint.delete_empty(url).await
    }

    fn check_session_request(&self, code: &str, detail: &[Detail]) -> CheckSessionRequest {
        CheckSessionRequest {
            code: code.to_string(),
            timeout: self.timeout,
            detail: detail.to_vec(),
        }
    }

    /// Checks code like [`check`](Self::check) and, unless Lean reports
    /// errors, keeps it as a module that later code can import, with a new
    /// snapshot that holds it until the snapshot is deleted. Start that code
    /// with the snapshot's `header` to reuse the Lean process that already
    /// has the module loaded. Code with `sorry` is kept, with that `status`.
    /// The kernel re-check runs on the code; see
    /// [`verify_snapshot`](Self::verify_snapshot) for its imports.
    pub async fn create_snapshot(&self, code: &str) -> Result<CreateSnapshotResponse, Error> {
        self.create_snapshot_with(code, &CreateSnapshotOptions::default())
            .await
    }

    /// Like [`create_snapshot`](Self::create_snapshot), with options.
    pub async fn create_snapshot_with(
        &self,
        code: &str,
        opts: &CreateSnapshotOptions,
    ) -> Result<CreateSnapshotResponse, Error> {
        self.post(
            "snapshots",
            &self.create_snapshot_request(code, opts),
            Repeat::Safe,
        )
        .await
    }

    /// Like [`Client::create_snapshot`], as a job.
    pub async fn submit_create_snapshot(
        &self,
        code: &str,
    ) -> Result<Job<CreateSnapshotResponse>, Error> {
        self.submit_create_snapshot_with(code, &CreateSnapshotOptions::default())
            .await
    }

    /// Like [`Client::create_snapshot_with`], as a job.
    pub async fn submit_create_snapshot_with(
        &self,
        code: &str,
        opts: &CreateSnapshotOptions,
    ) -> Result<Job<CreateSnapshotResponse>, Error> {
        let req = self.create_snapshot_request(code, opts);
        self.endpoint
            .submit(self.endpoint.url("snapshots")?, Some(&req), Repeat::Safe)
            .await
    }

    /// Keeps a spec: code with `sorry`s to prove, whose holes, the
    /// definitions it leaves open, its proofs may fill.
    pub async fn create_spec(
        &self,
        code: &str,
        opts: &SpecOptions,
    ) -> Result<CreateSnapshotResponse, Error> {
        let create = CreateSnapshotOptions {
            holes: opts.holes.clone(),
            name: opts.name.clone(),
            verify: opts.verify,
            labels: opts.labels.clone(),
            key: opts.key.clone(),
            detail: opts.detail.clone(),
            ..Default::default()
        };
        self.create_snapshot_with(code, &create).await
    }

    /// Keeps `code` as a proof that replaces snapshot `replaces_id`, a spec
    /// or a head of its run, keeping its statements. When that is replaced
    /// already, the answer is a `conflict` naming the run's `heads`; with one
    /// head, this sends the same code again replacing it, as code that
    /// imports runs by name resolves against the heads at each create, up to
    /// 3 times. It returns the last answer: kept, or refused with
    /// [`CreateSnapshotResponse::refused`] saying what to do next.
    pub async fn create_proof(
        &self,
        replaces_id: &str,
        code: &str,
        opts: &ProofOptions,
    ) -> Result<CreateSnapshotResponse, Error> {
        let allow = (!opts.allow.is_empty()).then(|| Allow {
            definitions: opts.allow.clone(),
        });
        let mut create = CreateSnapshotOptions {
            replaces: Some(Replaces {
                snapshot_id: replaces_id.to_string(),
                allow,
            }),
            fork: opts.fork,
            verify: opts.verify,
            labels: opts.labels.clone(),
            // One key for every attempt: one that keeps nothing doesn't use
            // it up.
            key: Some(opts.key.clone().unwrap_or_else(client_key)),
            detail: opts.detail.clone(),
            ..Default::default()
        };
        let mut tried = vec![replaces_id.to_string()];
        loop {
            let answer = self.create_snapshot_with(code, &create).await?;
            let head = match (answer.refusal(), answer.heads.as_slice()) {
                (Some(Refusal::Conflict), [head])
                    if !opts.fork && !tried.contains(head) && tried.len() <= FOLLOW_HEADS =>
                {
                    head.clone()
                }
                _ => return Ok(answer),
            };
            if let Some(replaces) = &mut create.replaces {
                replaces.snapshot_id = head.clone();
            }
            tried.push(head);
        }
    }

    /// Keeps `code` as a spec that amends spec `spec_id`, for `reason`, 1 to
    /// 4,096 characters: it supersedes it, and the amended spec's run takes
    /// no more proofs. Carry them over with [`Client::resubmit_snapshots`].
    pub async fn amend_spec(
        &self,
        spec_id: &str,
        reason: &str,
        code: &str,
        opts: &AmendOptions,
    ) -> Result<CreateSnapshotResponse, Error> {
        let create = CreateSnapshotOptions {
            amends: Some(Amends {
                snapshot_id: spec_id.to_string(),
                reason: reason.to_string(),
            }),
            name: opts.name.clone(),
            labels: opts.labels.clone(),
            key: opts.key.clone(),
            detail: opts.detail.clone(),
            ..Default::default()
        };
        let mut req = self.create_snapshot_request(code, &create);
        req.holes = opts.holes.clone();
        self.post("snapshots", &req, Repeat::Safe).await
    }

    /// Keeps `code` as the refutation of `target`, a theorem of spec
    /// `spec_id`: code that builds on the spec and proves the negation of
    /// the target's statement. A run with a refuted target isn't clean.
    pub async fn refute(
        &self,
        spec_id: &str,
        target: &str,
        code: &str,
        opts: &RefuteOptions,
    ) -> Result<CreateSnapshotResponse, Error> {
        let create = CreateSnapshotOptions {
            refutes: Some(Refutes {
                snapshot_id: spec_id.to_string(),
                target: target.to_string(),
            }),
            labels: opts.labels.clone(),
            key: opts.key.clone(),
            detail: opts.detail.clone(),
            ..Default::default()
        };
        self.create_snapshot_with(code, &create).await
    }

    fn create_snapshot_request(
        &self,
        code: &str,
        opts: &CreateSnapshotOptions,
    ) -> CreateSnapshotRequest {
        // A create that names a spec runs on the spec's version, which its id
        // carries: another is refused.
        let names_one = opts.replaces.is_some() || opts.amends.is_some() || opts.refutes.is_some();
        CreateSnapshotRequest {
            code: code.to_string(),
            version: if names_one {
                None
            } else {
                self.version.clone()
            },
            timeout: self.timeout,
            verify: opts.verify,
            labels: opts.labels.clone(),
            // A key of the client's, if the call has none, so that sending
            // the create again can't keep a second snapshot.
            key: Some(opts.key.clone().unwrap_or_else(client_key)),
            replaces: opts.replaces.clone(),
            fork: opts.fork,
            holes: (!opts.holes.is_empty()).then(|| opts.holes.clone()),
            amends: opts.amends.clone(),
            refutes: opts.refutes.clone(),
            detail: opts.detail.clone(),
            name: opts.name.clone(),
        }
    }

    /// Re-checks a snapshot's module and everything it imports through the
    /// kernel, imports first, skipping what already passed, with the client's
    /// timeout for each module. A module the kernel rejects, or that runs out
    /// of time, is reported in `failure`, not as an error.
    pub async fn verify_snapshot(&self, id: &str) -> Result<VerifySnapshotResponse, Error> {
        let req = self.verify_request(false);
        (self.endpoint)
            .post_to(self.verify_url(id)?, &req, Repeat::Safe)
            .await
    }

    /// Like [`Client::verify_snapshot`], but re-checks the modules that are
    /// verified already too, and describes their records again.
    pub async fn verify_snapshot_again(&self, id: &str) -> Result<VerifySnapshotResponse, Error> {
        let req = self.verify_request(true);
        (self.endpoint)
            .post_to(self.verify_url(id)?, &req, Repeat::Safe)
            .await
    }

    /// Like [`Client::verify_snapshot`], as a job.
    pub async fn submit_verify_snapshot(
        &self,
        id: &str,
    ) -> Result<Job<VerifySnapshotResponse>, Error> {
        let req = self.verify_request(false);
        self.endpoint
            .submit(self.verify_url(id)?, Some(&req), Repeat::Safe)
            .await
    }

    /// `POST /snapshots/{id}/verify`.
    fn verify_url(&self, id: &str) -> Result<Url, Error> {
        let mut url = self.snapshot_url(id)?;
        url.path_segments_mut()
            .map_err(|_| Error::Url(id.to_string()))?
            .push("verify");
        Ok(url)
    }

    /// A verify with this client's timeout for each module.
    fn verify_request(&self, again: bool) -> VerifySnapshotRequest {
        VerifySnapshotRequest {
            timeout: self.timeout,
            again,
        }
    }

    /// Where `job` stands, after waiting up to `wait` (at most 60 s) for it
    /// to finish. Done, it is what its request would have answered, errors
    /// included.
    pub async fn poll_job<T: DeserializeOwned>(
        &self,
        job: &Job<T>,
        wait: Duration,
    ) -> Result<JobPoll<T>, Error> {
        let mut url = self.job_url(&job.id)?;
        url.query_pairs_mut()
            .append_pair("wait", &wait.as_secs().to_string());
        // A look that outlives its wait is a dead connection.
        let req = self.endpoint.http.get(url).timeout(wait + JOB_SLACK);
        let a = self.endpoint.send(req, Repeat::Safe).await?;
        if a.status == reqwest::StatusCode::ACCEPTED {
            return Ok(JobPoll::Pending(a.json()?));
        }
        let done: api::GetJobResponse = a.json()?;
        let status = reqwest::StatusCode::from_u16(done.http_status)
            .unwrap_or(reqwest::StatusCode::INTERNAL_SERVER_ERROR);
        if !status.is_success() {
            return Err(server_failure(status, &done.body.to_string()));
        }
        serde_json::from_value(done.body)
            .map(JobPoll::Done)
            .map_err(|e| Error::Server {
                status: done.http_status,
                kind: ErrorKind::Internal,
                message: format!("a job's answer that doesn't read: {e}"),
                resend_safe: None,
            })
    }

    /// Waits for `job` to finish, however long it takes, and returns what
    /// its request would have answered. Each look is sent again as the
    /// client's [`RetryPolicy`] says.
    pub async fn wait_job<T: DeserializeOwned>(&self, job: &Job<T>) -> Result<T, Error> {
        loop {
            if let JobPoll::Done(answer) = self.poll_job(job, JOB_WAIT).await? {
                return Ok(answer);
            }
        }
    }

    /// Withdraws `job` if no worker has started it (`Cancelled`). A running
    /// check, session check, snapshot verify or acceptance is stopped by its
    /// worker (`Cancelling`): waiting for it then fails with a `NotFound`
    /// that says it was cancelled, unless it finished first. Any other job
    /// that is running, and one that is done, stays as it is; the status
    /// says which.
    pub async fn cancel_job<T>(&self, job: &Job<T>) -> Result<api::Job, Error> {
        self.endpoint.delete(self.job_url(&job.id)?).await
    }

    fn job_url(&self, id: &str) -> Result<Url, Error> {
        let mut url = self.endpoint.url("jobs")?;
        url.path_segments_mut()
            .map_err(|_| Error::Url(id.to_string()))?
            .push(id);
        Ok(url)
    }

    /// A snapshot with its module's code, check result and exports.
    pub async fn get_snapshot(&self, id: &str) -> Result<SnapshotDetail, Error> {
        self.get_snapshot_with(id, &[]).await
    }

    /// Like [`Client::get_snapshot`], with [`Detail::Declarations`] for every
    /// field of the check's declarations.
    pub async fn get_snapshot_with(
        &self,
        id: &str,
        detail: &[Detail],
    ) -> Result<SnapshotDetail, Error> {
        let mut url = self.snapshot_url(id)?;
        if detail.contains(&Detail::Declarations) {
            url.query_pairs_mut().append_pair("detail", "declarations");
        }
        self.endpoint.get(url).await
    }

    /// Snapshots newest first: those with every label in `labels` (up to
    /// 64), or all of them. With `heads`, only those that no other snapshot
    /// replaces. A page has up to `limit` (1 to 1000, default 100). Keep
    /// passing its `next` as `after` while it has one; a full page has one,
    /// and the page after it may be empty.
    pub async fn list_snapshots(
        &self,
        labels: &BTreeMap<String, String>,
        limit: Option<usize>,
        after: Option<&str>,
        heads: bool,
    ) -> Result<ListSnapshotsResponse, Error> {
        let mut url = self.endpoint.url("snapshots")?;
        add_labels(&mut url, labels);
        {
            let mut query = url.query_pairs_mut();
            if let Some(limit) = limit {
                query.append_pair("limit", &limit.to_string());
            }
            if let Some(after) = after {
                query.append_pair("after", after);
            }
            if heads {
                query.append_pair("heads", "true");
            }
            if let Some(v) = &self.version {
                query.append_pair("version", v);
            }
        }
        self.endpoint.get(url).await
    }

    /// The snapshots of every module that imports snapshot `id`'s, directly
    /// or through others, parents first: those with every label in `labels`,
    /// or all of them.
    pub async fn list_dependents(
        &self,
        id: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<ListDependentsResponse, Error> {
        let mut url = self.snapshot_url(id)?;
        url.path_segments_mut()
            .map_err(|_| Error::Url(id.to_string()))?
            .push("dependents");
        add_labels(&mut url, labels);
        self.endpoint.get(url).await
    }

    /// Rebuilds `from`'s dependents with every label in `labels` on `to`:
    /// the server plans the creates that copy their heads, by level, and
    /// unless `opts.dry_run` runs them, a level at a time, and with `retire`
    /// then deletes the old snapshots whose copies replace them, though not
    /// `from`. Sending it again replays the creates that are done. A run can
    /// take minutes;
    /// [`submit_rebuild_snapshots`](Self::submit_rebuild_snapshots) runs it
    /// as a job.
    pub async fn rebuild_snapshots(
        &self,
        from: &str,
        to: &str,
        labels: &BTreeMap<String, String>,
        opts: &RebuildOptions,
    ) -> Result<RebuildSnapshotsResponse, Error> {
        let req = self.rebuild_snapshots_request(from, to, labels, opts);
        self.post("snapshots/rebuild", &req, run_repeat(req.dry_run))
            .await
    }

    /// Like [`Client::rebuild_snapshots`], as a job. A dry run isn't one: the
    /// server answers it at once, which is an [`Error::Server`] of kind
    /// [`ErrorKind::Internal`] here, with status 200; use
    /// [`rebuild_snapshots`](Self::rebuild_snapshots) for one.
    pub async fn submit_rebuild_snapshots(
        &self,
        from: &str,
        to: &str,
        labels: &BTreeMap<String, String>,
        opts: &RebuildOptions,
    ) -> Result<Job<RebuildSnapshotsResponse>, Error> {
        let req = self.rebuild_snapshots_request(from, to, labels, opts);
        self.endpoint
            .submit(
                self.endpoint.url("snapshots/rebuild")?,
                Some(&req),
                Repeat::Unsafe,
            )
            .await
    }

    /// Carries the run of spec `from` over to `to`, the spec that amends it:
    /// the server compares each head of the run with `to`, and unless
    /// `opts.dry_run` creates each head that keeps `to`'s statements again,
    /// replacing `to`. Sending it again replays the creates that are done.
    /// [`submit_resubmit_snapshots`](Self::submit_resubmit_snapshots) runs it
    /// as a job.
    pub async fn resubmit_snapshots(
        &self,
        from: &str,
        to: &str,
        opts: &ResubmitOptions,
    ) -> Result<ResubmitSnapshotsResponse, Error> {
        let req = self.resubmit_request(from, to, opts);
        self.post("snapshots/resubmit", &req, run_repeat(req.dry_run))
            .await
    }

    /// Like [`Client::resubmit_snapshots`], as a job; a dry run isn't one,
    /// as for [`submit_rebuild_snapshots`](Self::submit_rebuild_snapshots).
    pub async fn submit_resubmit_snapshots(
        &self,
        from: &str,
        to: &str,
        opts: &ResubmitOptions,
    ) -> Result<Job<ResubmitSnapshotsResponse>, Error> {
        let req = self.resubmit_request(from, to, opts);
        self.endpoint
            .submit(
                self.endpoint.url("snapshots/resubmit")?,
                Some(&req),
                Repeat::Unsafe,
            )
            .await
    }

    /// Settles the run that spec snapshots `against` start: rebuilds each of
    /// its heads whose targets hold only through links onto the heads they
    /// are read through, in one plan, as the audit's `unsettled` lists them
    /// (under `opts.allow`). A head with blockers refuses the plan, with them
    /// in `changes`. [`submit_settle_run`](Self::submit_settle_run) runs it
    /// as a job.
    pub async fn settle_run<I, S>(
        &self,
        against: I,
        opts: &SettleOptions,
    ) -> Result<RebuildSnapshotsResponse, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let req = self.settle_request(against, opts);
        self.post("snapshots/settle", &req, run_repeat(req.dry_run))
            .await
    }

    /// Like [`Client::settle_run`], as a job; a dry run isn't one, as for
    /// [`submit_rebuild_snapshots`](Self::submit_rebuild_snapshots).
    pub async fn submit_settle_run<I, S>(
        &self,
        against: I,
        opts: &SettleOptions,
    ) -> Result<Job<RebuildSnapshotsResponse>, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let req = self.settle_request(against, opts);
        self.endpoint
            .submit(
                self.endpoint.url("snapshots/settle")?,
                Some(&req),
                Repeat::Unsafe,
            )
            .await
    }

    fn settle_request<I, S>(&self, against: I, opts: &SettleOptions) -> api::SettleRunRequest
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        api::SettleRunRequest {
            against: against
                .into_iter()
                .map(|s| s.as_ref().to_string())
                .collect(),
            allow: opts.allow.clone(),
            dry_run: opts.dry_run,
            verify: opts.verify,
            timeout: self.timeout,
        }
    }

    fn resubmit_request(
        &self,
        from: &str,
        to: &str,
        opts: &ResubmitOptions,
    ) -> api::ResubmitSnapshotsRequest {
        api::ResubmitSnapshotsRequest {
            from: from.to_string(),
            to: to.to_string(),
            dry_run: opts.dry_run,
            labels: opts.labels.clone(),
            verify: opts.verify,
            timeout: self.timeout,
        }
    }

    fn rebuild_snapshots_request(
        &self,
        from: &str,
        to: &str,
        labels: &BTreeMap<String, String>,
        opts: &RebuildOptions,
    ) -> RebuildSnapshotsRequest {
        RebuildSnapshotsRequest {
            from: from.to_string(),
            to: to.to_string(),
            labels: labels.clone(),
            dry_run: opts.dry_run,
            allow_changes: opts.allow_changes,
            retire: opts.retire,
            verify: opts.verify,
            timeout: self.timeout,
        }
    }

    /// What the snapshots with every label in `labels` rest on: their
    /// declarations by status, each assumption with what uses it, and what
    /// isn't proved; see [`AuditSnapshotsResponse`].
    pub async fn audit_snapshots(
        &self,
        labels: &BTreeMap<String, String>,
    ) -> Result<AuditSnapshotsResponse, Error> {
        let mut url = self.endpoint.url("snapshots/audit")?;
        add_labels(&mut url, labels);
        if let Some(v) = &self.version {
            url.query_pairs_mut().append_pair("version", v);
        }
        self.endpoint.get(url).await
    }

    /// Audits a run against its spec, the snapshots `against` names, all of
    /// one version: the heads it reaches through the snapshots that replace
    /// them, the forks on the way, each spec declaration's status on each
    /// head, the links that allowed changes, and whether the run is `clean`,
    /// with no definition changed but the spec's holes and those `allow`
    /// names; see
    /// [`AuditSnapshotsResponse`]. An empty `against` is an
    /// [`Error::Invalid`]: without ids, the server would audit by labels.
    pub async fn audit_snapshots_against<I, S>(
        &self,
        against: I,
        allow: &[&str],
    ) -> Result<AuditSnapshotsResponse, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let against: Vec<S> = against.into_iter().collect();
        if against.is_empty() {
            return Err(Error::Invalid(
                "against names no snapshot: audit a run against its spec snapshots, or a \
                 project by its labels"
                    .into(),
            ));
        }
        let mut url = self.endpoint.url("snapshots/audit")?;
        for id in against {
            url.query_pairs_mut().append_pair("against", id.as_ref());
        }
        for name in allow {
            url.query_pairs_mut().append_pair("allow", name);
        }
        self.endpoint.get(url).await
    }

    /// [`Client::audit_snapshots_against`] with `options`: with `review`, the
    /// audit lists for each spec snapshot and head what a reviewer reads.
    pub async fn audit_snapshots_against_with<I, S>(
        &self,
        against: I,
        options: &AuditOptions,
    ) -> Result<AuditSnapshotsResponse, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut url = self.run_url("snapshots/audit", against, &options.allow)?;
        if options.review {
            url.query_pairs_mut().append_pair("review", "true");
        }
        if let Some(n) = options.review_limit {
            url.query_pairs_mut()
                .append_pair("review_limit", &n.to_string());
        }
        self.endpoint.get(url).await
    }

    /// The run that spec snapshots `against` start, as a Lake project for
    /// `lake comparator`, in `pisa-run/` of a tar.gz: its bytes. `allow` is
    /// as for the audit.
    pub async fn export_run<I, S>(&self, against: I, allow: &[&str]) -> Result<Vec<u8>, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let allow: Vec<String> = allow.iter().map(|s| s.to_string()).collect();
        let url = self.run_url("snapshots/export", against, &allow)?;
        self.endpoint.get_bytes(url).await
    }

    /// [`Client::export_run`] with `options`: with `profile` `palomar`, one
    /// pair of the run as a Palomar package, in `palomar/` of the tar.gz. A
    /// pair the package can't hold is `bad_request`, naming why.
    pub async fn export_run_with<I, S>(
        &self,
        against: I,
        options: &ExportOptions,
    ) -> Result<Vec<u8>, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let url = self.export_url(against, options)?;
        self.endpoint.get_bytes(url).await
    }

    fn export_url<I, S>(&self, against: I, options: &ExportOptions) -> Result<Url, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut url = self.run_url("snapshots/export", against, &options.allow)?;
        let mut query = url.query_pairs_mut();
        if let Some(profile) = &options.profile {
            query.append_pair("profile", profile);
        }
        if let Some(pair) = options.pair {
            query.append_pair("pair", &pair.to_string());
        }
        if let Some(module) = &options.challenge_module {
            query.append_pair("challenge_module", module);
        }
        if let Some(module) = &options.solution_module {
            query.append_pair("solution_module", module);
        }
        drop(query);
        Ok(url)
    }

    /// Judges the run that spec snapshots `against` start: audits it and
    /// runs `lake comparator` on the pairs the audit compared, with
    /// `options.timeout` for each pair, and stores the result; see
    /// [`AcceptResponse`].
    pub async fn accept_run<I, S>(
        &self,
        against: I,
        options: &AcceptOptions,
    ) -> Result<AcceptResponse, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let body = self.accept_request(against, options)?;
        (self.endpoint)
            .post("snapshots/accept", &body, Repeat::Unsafe)
            .await
    }

    /// Like [`Client::accept_run`], as a job.
    pub async fn submit_accept_run<I, S>(
        &self,
        against: I,
        options: &AcceptOptions,
    ) -> Result<Job<AcceptResponse>, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let body = self.accept_request(against, options)?;
        let url = self.endpoint.url("snapshots/accept")?;
        self.endpoint.submit(url, Some(&body), Repeat::Unsafe).await
    }

    /// An acceptance [`Client::accept_run`] stored, by its id.
    pub async fn get_acceptance(&self, id: &str) -> Result<AcceptResponse, Error> {
        let mut url = self.endpoint.url("snapshots/accept")?;
        url.path_segments_mut()
            .map_err(|_| Error::Url(id.to_string()))?
            .push(id);
        self.endpoint.get(url).await
    }

    /// The run named `name`: its root, its heads, and, when they are on one
    /// module, what `import PisaRun.<name>` resolves to now.
    pub async fn get_run(&self, name: &str) -> Result<NamedRun, Error> {
        let mut url = self.named_run_url(name)?;
        if let Some(v) = &self.version {
            url.query_pairs_mut().append_pair("version", v);
        }
        self.endpoint.get(url).await
    }

    /// Names `name` the run snapshot `snapshot_id` is in, as a create's
    /// `name` names the run it starts: a name the run had goes, and one
    /// another run with snapshots has is a conflict. Returns the run.
    pub async fn name_run(&self, name: &str, snapshot_id: &str) -> Result<NamedRun, Error> {
        let req = NameRunRequest {
            snapshot_id: snapshot_id.to_string(),
        };
        self.endpoint.put(self.named_run_url(name)?, &req).await
    }

    fn named_run_url(&self, name: &str) -> Result<Url, Error> {
        let mut url = self.endpoint.url("runs")?;
        url.path_segments_mut()
            .map_err(|_| Error::Url(name.to_string()))?
            .push(name);
        Ok(url)
    }

    /// The acceptances that judged spec snapshot `spec`, newest first, at
    /// most 100; each says `stale` once the run's heads have moved on, its
    /// spec is amended, or a target is refuted.
    pub async fn list_acceptances(&self, spec: &str) -> Result<ListAcceptancesResponse, Error> {
        let mut url = self.endpoint.url("snapshots/accept")?;
        url.query_pairs_mut().append_pair("against", spec);
        self.endpoint.get(url).await
    }

    /// Every environment a worker has registered, by version: its toolchain,
    /// the packages it pins, its project's files, and its live `pool`, absent
    /// while it has none. A snapshot's or a check's `version` is one of them.
    pub async fn list_environments(&self) -> Result<ListEnvironmentsResponse, Error> {
        let url = self.endpoint.url("environments")?;
        self.endpoint.get(url).await
    }

    fn accept_request<I, S>(
        &self,
        against: I,
        options: &AcceptOptions,
    ) -> Result<api::AcceptRequest, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let against: Vec<String> = against
            .into_iter()
            .map(|s| s.as_ref().to_string())
            .collect();
        if against.is_empty() {
            return Err(Error::Invalid(
                "against names no snapshot: a run is named by its spec snapshots".into(),
            ));
        }
        Ok(api::AcceptRequest {
            against,
            allow: options.allow.clone(),
            paranoid: options.paranoid,
            timeout: options.timeout,
        })
    }

    /// `path`, with a run's spec snapshots and `allow` in its query. An empty
    /// `against` is an [`Error::Invalid`].
    fn run_url<I, S>(&self, path: &str, against: I, allow: &[String]) -> Result<Url, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut url = self.endpoint.url(path)?;
        let mut none = true;
        for id in against {
            url.query_pairs_mut().append_pair("against", id.as_ref());
            none = false;
        }
        if none {
            return Err(Error::Invalid(
                "against names no snapshot: a run is named by its spec snapshots".into(),
            ));
        }
        for name in allow {
            url.query_pairs_mut().append_pair("allow", name);
        }
        Ok(url)
    }

    /// Opens `code` as a document on Lean Beam, which keeps it elaborated for
    /// goals and probes until [`Client::close_document`] or until it expires.
    pub async fn open_document(&self, code: &str) -> Result<Document, Error> {
        let body = api::OpenDocumentRequest {
            code: code.to_string(),
            version: self.version.clone(),
            timeout: self.timeout,
        };
        self.endpoint.post("documents", &body, Repeat::Unsafe).await
    }

    /// Replaces a document's code, which is at `revision`; answers the next
    /// revision.
    pub async fn edit_document(
        &self,
        id: &str,
        revision: u64,
        code: &str,
    ) -> Result<Document, Error> {
        let body = api::EditDocumentRequest {
            code: code.to_string(),
            revision,
            timeout: self.timeout,
        };
        self.endpoint
            .patch(self.document_url(id, None)?, &body)
            .await
    }

    /// Closes a document and deletes its code.
    pub async fn close_document(&self, id: &str) -> Result<(), Error> {
        self.endpoint
            .delete_empty(self.document_url(id, None)?)
            .await
    }

    /// The goals at each of `at`, lines from 1; a position with only a line
    /// is the line's first tactic.
    pub async fn document_goals(
        &self,
        id: &str,
        at: &[LinePos],
        options: &GoalsOptions,
    ) -> Result<DocumentGoals, Error> {
        let body = api::DocumentGoalsRequest {
            revision: options.revision,
            at: at.to_vec(),
            mode: options.mode,
            timeout: self.timeout,
        };
        let url = self.document_url(id, Some("goals"))?;
        self.endpoint.post_to(url, &body, Repeat::Safe).await
    }

    /// Runs each of `candidates` at `at` on the document as it is, `revision`
    /// if given: nothing a candidate does stays.
    pub async fn probe_document(
        &self,
        id: &str,
        at: ProbeAt,
        candidates: &[&str],
        revision: Option<u64>,
    ) -> Result<DocumentProbes, Error> {
        let body = api::DocumentProbesRequest {
            revision,
            at,
            candidates: candidates.iter().map(|c| c.to_string()).collect(),
            timeout: self.timeout,
            budget: None,
        };
        let url = self.document_url(id, Some("probes"))?;
        self.endpoint.post_to(url, &body, Repeat::Safe).await
    }

    fn document_url(&self, id: &str, then: Option<&str>) -> Result<Url, Error> {
        let mut url = self.endpoint.url("documents")?;
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| Error::Url(id.to_string()))?;
        segments.push(id);
        if let Some(then) = then {
            segments.push(then);
        }
        drop(segments);
        Ok(url)
    }

    /// Changes a snapshot's labels: each label `labels` maps to `None` is
    /// removed, each it maps to `Some` is set, and the rest stay. Returns the
    /// snapshot.
    pub async fn update_snapshot(
        &self,
        id: &str,
        labels: &BTreeMap<String, Option<String>>,
    ) -> Result<Snapshot, Error> {
        let req = UpdateSnapshotRequest {
            labels: labels.clone(),
        };
        self.endpoint.patch(self.snapshot_url(id)?, &req).await
    }

    /// Deletes a snapshot. `removed` names the modules that went with it:
    /// its module, if no other snapshot or kept module needs it, and so on up
    /// its imports. The snapshots that replace it replace what it replaced
    /// instead; `deleted` lists the snapshot alone.
    pub async fn delete_snapshot(&self, id: &str) -> Result<DeleteSnapshotResponse, Error> {
        self.delete_snapshot_with(id, &DeleteSnapshotOptions::default())
            .await
    }

    /// Like [`delete_snapshot`](Self::delete_snapshot), with options. With
    /// [`with_replacers`](DeleteSnapshotOptions::with_replacers), `deleted`
    /// lists every snapshot that went, the asked one first.
    pub async fn delete_snapshot_with(
        &self,
        id: &str,
        opts: &DeleteSnapshotOptions,
    ) -> Result<DeleteSnapshotResponse, Error> {
        let mut url = self.snapshot_url(id)?;
        if opts.with_replacers {
            url.query_pairs_mut().append_pair("with_replacers", "true");
        }
        self.endpoint.delete(url).await
    }

    fn snapshot_url(&self, id: &str) -> Result<Url, Error> {
        let mut url = self.endpoint.url("snapshots")?;
        url.path_segments_mut()
            .map_err(|_| Error::Url(id.to_string()))?
            .push(id);
        Ok(url)
    }

    /// Searches declarations, as [`Query`] says. Unknown names and empty
    /// results are answers, not errors.
    pub async fn search(&self, query: &Query) -> Result<QueryResult, Error> {
        let mut results = self.search_batch(vec![query.clone()]).await?;
        Ok(results.pop().unwrap_or_default())
    }

    /// Runs up to 64 queries in one request; results come back in order.
    pub async fn search_batch(&self, queries: Vec<Query>) -> Result<Vec<QueryResult>, Error> {
        let req = SearchRequest {
            queries,
            version: self.version.clone(),
        };
        let resp: SearchResponse = self.post("search", &req, Repeat::Safe).await?;
        Ok(resp.results)
    }

    /// Says whether each name exists, following deprecations and suggesting
    /// close names for those that don't. Only the bundle's names: see
    /// [`Client::resolve_with`] for snapshots' too.
    pub async fn resolve<I, S>(&self, names: I) -> Result<Vec<Resolution>, Error>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.resolve_with(names, SnapshotScope::None).await
    }

    /// As [`Client::resolve`], also counting the declarations of the snapshot
    /// modules `snapshots` reaches within the client's scope, as a query's
    /// `snapshots` does.
    pub async fn resolve_with<I, S>(
        &self,
        names: I,
        snapshots: SnapshotScope,
    ) -> Result<Vec<Resolution>, Error>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let req = ResolveRequest {
            names: names.into_iter().map(Into::into).collect(),
            snapshots,
            version: self.version.clone(),
        };
        let resp: ResolveResponse = self.post("resolve", &req, Repeat::Safe).await?;
        Ok(resp.results)
    }

    /// One declaration with its description, dependencies and users: the
    /// one in snapshot module `module`, as a snapshot hit's `module` names
    /// it, if it has one, else the bundle's. An unknown name is
    /// [`ErrorKind::NotFound`], with a suggestion if any.
    pub async fn get_declaration(
        &self,
        name: &str,
        module: Option<&str>,
    ) -> Result<DeclarationDetail, Error> {
        let url = self.declaration_url(&[name], module)?;
        let resp: GetDeclarationResponse = self.endpoint.get(url).await?;
        Ok(resp.declaration)
    }

    /// Flags the description of declaration `name`, found as
    /// [`Client::get_declaration`] finds it, as wrong, e.g. for leaving out
    /// a hypothesis, and says why; returns how many flags that description
    /// has now. The flag carries no scope: it counts for every client. A
    /// declaration without a description is [`ErrorKind::NotFound`].
    pub async fn flag_description(
        &self,
        name: &str,
        reason: &str,
        module: Option<&str>,
    ) -> Result<u32, Error> {
        let url = self.declaration_url(&[name, "flags"], module)?;
        let req = FlagDescriptionRequest {
            reason: reason.into(),
        };
        let resp: FlagDescriptionResponse =
            self.endpoint.post_to(url, &req, Repeat::Unsafe).await?;
        Ok(resp.description_flags)
    }

    /// Keeps `references`, at most 64, of `library` for search to find, each
    /// in place of the one of its id: what pisa hasn't compiled, such as a
    /// registry's entries, which a [`Query`] finds with `references`. The
    /// library is the references' own, not one of declarations. A client
    /// with a scope may not: [`ErrorKind::Forbidden`].
    pub async fn put_references(
        &self,
        library: &str,
        references: Vec<Reference>,
    ) -> Result<(), Error> {
        let url = self.references_url(&[library])?;
        let req = PutReferencesRequest { references };
        self.endpoint.put_empty(url, &req).await
    }

    /// The id and revision of each reference kept for `library`, by id.
    pub async fn list_references(&self, library: &str) -> Result<Vec<ReferenceRev>, Error> {
        let url = self.references_url(&[library])?;
        let resp: ReferencesResponse = self.endpoint.get(url).await?;
        Ok(resp.references)
    }

    /// Forgets `library`'s reference `id`: search finds it no more. One that
    /// isn't kept is gone already. A client with a scope may not:
    /// [`ErrorKind::Forbidden`].
    pub async fn delete_reference(&self, library: &str, id: &str) -> Result<(), Error> {
        let url = self.references_url(&[library, id])?;
        self.endpoint.delete_empty(url).await
    }

    /// `/references/` and `segments`.
    fn references_url(&self, segments: &[&str]) -> Result<Url, Error> {
        let mut url = self.endpoint.url("references")?;
        url.path_segments_mut()
            .map_err(|_| Error::Url(segments.join("/")))?
            .extend(segments);
        Ok(url)
    }

    /// `/declarations/` and `segments`, with `module` and the version.
    fn declaration_url(&self, segments: &[&str], module: Option<&str>) -> Result<Url, Error> {
        let mut url = self.endpoint.url("declarations")?;
        url.path_segments_mut()
            .map_err(|_| Error::Url(segments.join("/")))?
            .extend(segments);
        if let Some(m) = module {
            url.query_pairs_mut().append_pair("module", m);
        }
        if let Some(v) = &self.version {
            url.query_pairs_mut().append_pair("version", v);
        }
        Ok(url)
    }

    async fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        repeat: Repeat,
    ) -> Result<T, Error> {
        self.endpoint.post(path, body, repeat).await
    }
}

/// How a rebuild, a settle or a resubmit may be sent again: a dry run is
/// a read; a run isn't sent twice at once.
fn run_repeat(dry_run: bool) -> Repeat {
    match dry_run {
        true => Repeat::Safe,
        false => Repeat::Unsafe,
    }
}

/// Adds a `label=key:value` filter to `url` for each of `labels`.
fn add_labels(url: &mut Url, labels: &BTreeMap<String, String>) {
    if labels.is_empty() {
        return;
    }
    let mut query = url.query_pairs_mut();
    for (key, value) in labels {
        query.append_pair("label", &format!("{key}:{value}"));
    }
}

/// The error for a non-2xx response with this body. A gateway's 502, 503 or
/// 504, whose body isn't pisa's, is [`ErrorKind::Unavailable`]: the server
/// behind it may answer later.
fn server_failure(status: reqwest::StatusCode, text: &str) -> Error {
    let (kind, message, resend_safe) = match serde_json::from_str::<ErrorResponse>(text) {
        Ok(e) => (e.error.kind, e.error.message, e.error.resend_safe),
        Err(_) if matches!(status.as_u16(), 502..=504) => {
            (ErrorKind::Unavailable, text.to_string(), None)
        }
        Err(_) => (ErrorKind::Internal, text.to_string(), None),
    };
    Error::Server {
        status: status.as_u16(),
        kind,
        message,
        resend_safe,
    }
}

/// A key for a create that has none: `client:` and 32 hex digits.
fn client_key() -> String {
    format!("client:{}", uuid::Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_keep_base_path_and_encode_segments() {
        let c = Endpoint::new("http://h:8000/pisa/").unwrap();
        assert_eq!(
            c.url("check/batch").unwrap().as_str(),
            "http://h:8000/pisa/check/batch"
        );
        assert_eq!(
            c.url("states/v~h~a b/tactic").unwrap().as_str(),
            "http://h:8000/pisa/states/v~h~a%20b/tactic"
        );
        assert!(Client::new("not a url").is_err());
    }

    /// A create that names a spec runs on that spec's version, and an
    /// acceptance has its own time limits: neither takes the client's.
    #[test]
    fn a_spec_or_a_run_takes_none_of_the_clients_defaults() {
        let c = Client::new("http://h/")
            .unwrap()
            .with_version("a")
            .with_timeout(60);
        let named = [
            CreateSnapshotOptions {
                replaces: Some(Replaces {
                    snapshot_id: "b~x".into(),
                    allow: None,
                }),
                ..Default::default()
            },
            CreateSnapshotOptions {
                amends: Some(api::Amends {
                    snapshot_id: "b~x".into(),
                    reason: "r".into(),
                }),
                ..Default::default()
            },
            CreateSnapshotOptions {
                refutes: Some(api::Refutes {
                    snapshot_id: "b~x".into(),
                    target: "t".into(),
                }),
                ..Default::default()
            },
        ];
        for opts in &named {
            assert_eq!(
                c.create_snapshot_request("x", opts).version,
                None,
                "{opts:?}"
            );
        }
        let plain = c.create_snapshot_request("x", &CreateSnapshotOptions::default());
        assert_eq!(plain.version.as_deref(), Some("a"));
        let req = c
            .accept_request(["b~s"], &AcceptOptions::default())
            .unwrap();
        assert_eq!(req.timeout, None);
        let asked = AcceptOptions {
            timeout: Some(900),
            ..Default::default()
        };
        assert_eq!(
            c.accept_request(["b~s"], &asked).unwrap().timeout,
            Some(900)
        );
    }

    #[test]
    fn an_export_sends_the_profile_and_what_it_names() {
        let c = Client::new("http://h/").unwrap();
        let plain = c.export_url(["b~s"], &ExportOptions::default()).unwrap();
        assert_eq!(plain.query(), Some("against=b%7Es"));
        let palomar = ExportOptions {
            allow: vec!["g".into()],
            profile: Some("palomar".into()),
            pair: Some(2),
            challenge_module: Some("Erdos.Spec".into()),
            solution_module: Some("Erdos.Proof".into()),
        };
        let url = c.export_url(["b~s"], &palomar).unwrap();
        assert_eq!(
            url.query(),
            Some(
                "against=b%7Es&allow=g&profile=palomar&pair=2&challenge_module=Erdos.Spec\
                 &solution_module=Erdos.Proof"
            )
        );
    }

    #[test]
    fn a_create_carries_a_key_of_its_own_unless_given_one() {
        let c = Client::new("http://h/").unwrap();
        let key = |opts: &CreateSnapshotOptions| c.create_snapshot_request("x", opts).key.unwrap();
        let (a, b) = (
            key(&CreateSnapshotOptions::default()),
            key(&CreateSnapshotOptions::default()),
        );
        assert_ne!(a, b);
        let hex = a.strip_prefix("client:").unwrap();
        assert!(
            hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "{a}"
        );
        let given = CreateSnapshotOptions {
            key: Some("mine".into()),
            ..Default::default()
        };
        assert_eq!(key(&given), "mine");
    }

    #[test]
    fn a_retry_waits_longer_each_time_within_its_bounds() {
        let policy = RetryPolicy::default();
        let s = Duration::from_secs;
        let at_most = |made, jitter| policy.delay(made, s(0), None, jitter).unwrap();
        // Up to 1 s, then 2, 4…, never more than 30.
        assert_eq!(at_most(1, 0.5), Duration::from_millis(500));
        assert_eq!(at_most(2, 0.5), s(1));
        assert_eq!(at_most(3, 0.5), s(2));
        let long = RetryPolicy {
            attempts: 20,
            ..policy
        };
        assert_eq!(long.delay(12, s(0), None, 0.5), Some(s(15)));
        // The server's Retry-After is the least wait.
        assert_eq!(policy.delay(1, s(0), Some(s(2)), 0.5), Some(s(2)));
        // No attempt is left after the last, or past the deadline.
        assert_eq!(policy.delay(4, s(0), None, 0.5), None);
        assert_eq!(policy.delay(1, s(299), Some(s(2)), 0.5), None);
        assert_eq!(RetryPolicy::none().delay(1, s(0), None, 0.5), None);
        for _ in 0..100 {
            let j = jitter();
            assert!((0.0..1.0).contains(&j), "{j}");
        }
    }

    #[test]
    fn a_gateways_error_may_answer_later() {
        let failure = |status: u16, text: &str| {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            server_failure(status, text).kind()
        };
        assert_eq!(
            failure(502, "<html>bad gateway</html>"),
            Some(ErrorKind::Unavailable)
        );
        assert_eq!(failure(504, ""), Some(ErrorKind::Unavailable));
        assert_eq!(failure(500, "oops"), Some(ErrorKind::Internal));
        let pisa = r#"{"error": {"kind": "capacity", "message": "busy"}}"#;
        assert_eq!(failure(429, pisa), Some(ErrorKind::Capacity));
    }
}
