//! HTTP API; types and conventions in `pisa_protocol::search`. `pisa-server`
//! serves it next to the rest of pisa's API, from [`Search`].

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use pisa_db::description_flags::DescriptionFlags;
use pisa_db::references::References;
use pisa_protocol::api::{ApiErrors, Error, ErrorKind, ErrorResponse};
use pisa_protocol::search::{
    FlagDescriptionRequest, FlagDescriptionResponse, GetDeclarationResponse, PutReferencesRequest,
    ReferencesResponse, ResolveRequest, ResolveResponse, SearchHealth, SearchRequest,
    SearchResponse, SnapshotScope,
};
use pisa_protocol::version::Versions;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use utoipa::IntoParams;

use crate::dense::Embedder;
use crate::engine::Lanes;
use crate::engine::{Engine, SNAPSHOT_LIBRARY, SearchError};
use crate::informal_store::description_hash;
use crate::llm::Llm;
use crate::qdrant::Qdrant;
use crate::query_describer::QueryDescriber;
use crate::symbols::{self, Symbols};
use crate::{indexer, informalize, references};

/// Most queries or names one request may carry.
const MAX_BATCH: usize = 64;

/// The longest reason a flag may give, in characters.
const MAX_REASON: usize = 2000;

/// The longest wait between tries to open the engine.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// How long a health check waits for Qdrant to answer, as a server's
/// `/health` waits for each read of the database: longer counts as no answer.
const QDRANT_HEALTH: Duration = Duration::from_secs(2);

/// How a server searches, if it does.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct SearchArgs {
    /// Qdrant's REST URL. Without it, the server doesn't search.
    #[arg(long = "qdrant", env = "PISA_SEARCH_QDRANT")]
    pub qdrant: Option<String>,
    /// The environment variable holding Qdrant's API key, if it needs one.
    #[arg(long = "qdrant-key-env", env = "PISA_SEARCH_QDRANT_KEY_ENV")]
    pub qdrant_key_env: Option<String>,
    /// The version whose loaded bundle to serve, the bundle's `env_id`;
    /// required with `--qdrant`.
    #[arg(long, env = "PISA_SEARCH_VERSION")]
    pub version: Option<String>,
    /// Symbol dictionary; defaults to the shipped search/symbols.toml.
    #[arg(long, env = "PISA_SEARCH_SYMBOLS")]
    pub symbols: Option<PathBuf>,
    /// Embedding server for queries (enables the dense lane); see `embed`.
    /// It also embeds snapshot declarations, so it must serve the model
    /// that embedded the bundle.
    #[arg(long, env = "PISA_SEARCH_EMBEDDER")]
    pub embedder: Option<String>,
    /// Whether to search the workers' snapshots, from the database's catalog.
    #[arg(long, env = "PISA_SEARCH_SNAPSHOTS", default_value_t = true, action = clap::ArgAction::Set)]
    pub snapshots: bool,
    /// The worker version whose snapshots to search (default: `--version`).
    #[arg(long, env = "PISA_SEARCH_SNAPSHOT_VERSION")]
    pub snapshot_version: Option<String>,
    /// Claude or OpenAI model that describes every snapshot declaration
    /// (needs ANTHROPIC_API_KEY or OPENAI_API_KEY); without one they are
    /// searched by name, signature and docstring.
    #[arg(long, env = "PISA_SEARCH_DESCRIBE_MODEL")]
    pub describe_model: Option<String>,
    /// LLM and embedding requests in flight for snapshots.
    #[arg(long, env = "PISA_SEARCH_DESCRIBE_CONCURRENCY", default_value_t = 8)]
    pub describe_concurrency: usize,
    /// Claude or OpenAI model that describes queries written in LaTeX or
    /// Lean in plain English before the dense lane embeds them (needs
    /// ANTHROPIC_API_KEY or OPENAI_API_KEY, and `--embedder`); without one
    /// they are embedded as written.
    #[arg(long, env = "PISA_SEARCH_QUERY_DESCRIBE_MODEL")]
    pub query_describe_model: Option<String>,
}

/// Where snapshots to search come from, and how to describe them.
struct Snapshots {
    db: pisa_db::db::Db,
    /// The workers' version.
    version: String,
    llm: Option<(Llm, informalize::Config)>,
    concurrency: usize,
}

/// Search over a bundle loaded into Qdrant, and the snapshots in the
/// database. Its engine opens in the background: until Qdrant answers with
/// the bundle, requests get a 503.
pub struct Search {
    engine: OnceLock<Arc<Engine>>,
    env_id: String,
    /// How a request's version resolves, as the rest of the API does.
    versions: Versions,
    q: Qdrant,
    /// The model snapshot declarations are sent to, if any.
    describe_model: Option<String>,
    /// The model formal queries are sent to, if any.
    query_describe_model: Option<String>,
    /// Why the engine isn't open yet.
    waiting: Mutex<String>,
}

impl Search {
    /// Starts search as `args` say, with the snapshots, description flags
    /// and references in `db`, resolving requests' versions through
    /// `versions`; `None` if `args` name no Qdrant. Bad settings are errors
    /// now; Qdrant being down, or the bundle not loaded yet, only delays
    /// search.
    pub async fn start(
        args: SearchArgs,
        db: pisa_db::db::Db,
        versions: Versions,
    ) -> anyhow::Result<Option<Arc<Search>>> {
        // Compose passes unset variables as empty ones.
        let some = |s: Option<String>| s.filter(|s| !s.is_empty());
        let Some(url) = some(args.qdrant) else {
            return Ok(None);
        };
        let env_id = some(args.version)
            .ok_or_else(|| anyhow::anyhow!("searching needs --version with --qdrant"))?;
        let q = Qdrant::with_key_env(&url, some(args.qdrant_key_env).as_deref())?;
        let symbols = match args.symbols {
            Some(p) => Symbols::parse(&std::fs::read_to_string(p)?)?,
            None => Symbols::parse(symbols::DEFAULT)?,
        };
        let embedder = match some(args.embedder) {
            // Its blocking client mustn't be made on an async thread.
            Some(spec) => Some(tokio::task::spawn_blocking(move || Embedder::parse(&spec)).await??),
            None => None,
        };
        let llm = match some(args.describe_model) {
            Some(model) => Some((
                Llm::for_model(&model)?,
                informalize::Config {
                    model,
                    effort: "low".into(),
                    max_tokens: 4096,
                    concurrency: args.describe_concurrency,
                },
            )),
            None => None,
        };
        let describe_model = args
            .snapshots
            .then(|| llm.as_ref().map(|(_, config)| config.model.clone()))
            .flatten();
        // Without a dense lane there is nothing to describe queries for.
        let query_describer = match (some(args.query_describe_model), &embedder) {
            (Some(model), Some(_)) => Some(QueryDescriber::new(Llm::for_model(&model)?, &model)),
            (Some(_), None) => {
                tracing::warn!("--query-describe-model does nothing without --embedder");
                None
            }
            (None, _) => None,
        };
        let query_describe_model = query_describer.as_ref().map(|d| d.model().to_string());
        let flags = DescriptionFlags::new(db.clone());
        let references = References::new(db.clone());
        let snapshots = args.snapshots.then(|| Snapshots {
            version: some(args.snapshot_version).unwrap_or_else(|| env_id.clone()),
            db,
            llm,
            concurrency: args.describe_concurrency,
        });
        let search = Arc::new(Search {
            engine: OnceLock::new(),
            env_id,
            versions,
            q,
            describe_model,
            query_describe_model,
            waiting: Mutex::new("opening the engine".into()),
        });
        tokio::spawn((search.clone()).open(
            symbols,
            embedder,
            snapshots,
            flags,
            references,
            query_describer,
        ));
        Ok(Some(search))
    }

    /// Search over `engine`, open already, whose snapshots are described by
    /// `describe_model`, if any.
    pub fn ready(
        engine: Arc<Engine>,
        versions: Versions,
        describe_model: Option<String>,
    ) -> Arc<Search> {
        let search = Search {
            env_id: engine.env_id().to_string(),
            versions,
            q: engine.q.clone(),
            // Without an embedder, a describer has nothing to describe for.
            query_describe_model: (engine.query_describer.as_ref())
                .filter(|_| engine.embedder.is_some())
                .map(|d| d.model().to_string()),
            engine: OnceLock::from(engine),
            describe_model,
            waiting: Mutex::new(String::new()),
        };
        Arc::new(search)
    }

    /// Opens the engine, trying again until it opens, then indexes the
    /// snapshots, if it searches them, and the references.
    async fn open(
        self: Arc<Self>,
        symbols: Symbols,
        embedder: Option<Embedder>,
        snapshots: Option<Snapshots>,
        flags: DescriptionFlags,
        references: References,
        query_describer: Option<QueryDescriber>,
    ) {
        let mut backoff = Duration::from_secs(1);
        let mut engine = loop {
            match Engine::open(
                self.q.clone(),
                &self.env_id,
                symbols.clone(),
                embedder.clone(),
            )
            .await
            {
                Ok(engine) => break engine,
                Err(e) => {
                    let why = e.to_string();
                    let mut waiting = self.waiting.lock().unwrap();
                    if *waiting != why {
                        tracing::warn!("search isn't ready: {why}");
                        *waiting = why;
                    }
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        };
        engine.snapshots = snapshots.as_ref().map(|s| s.version.clone());
        engine.description_flags = Some(flags);
        engine.references = Some(references);
        engine.query_describer = query_describer;
        let engine = Arc::new(engine);
        tokio::spawn(references::keep_in_step(engine.clone()));
        if let Some(s) = snapshots {
            tracing::info!(version = %s.version, "searching snapshots");
            // Snapshot vectors join the bundle's, so without those there are none.
            let embedder = embedder.filter(|_| engine.manifest.embedding_model.is_some());
            let how = indexer::Describe {
                llm: s.llm,
                embedder,
            };
            let indexer = indexer::Indexer::new(
                engine.clone(),
                s.db,
                s.version,
                how,
                s.concurrency,
                indexer::LEASE_TTL,
            );
            tokio::spawn(indexer.run());
        }
        tracing::info!(
            env_id = engine.env_id(),
            decls = engine.manifest.decls,
            snapshots = engine.snapshots.is_some(),
            query_describe_model = engine.query_describer.as_ref().map(|d| d.model()),
            "searching"
        );
        let _ = self.engine.set(engine);
    }

    fn engine(&self) -> Result<&Arc<Engine>, ApiError> {
        self.engine.get().ok_or_else(|| {
            let why = self.waiting.lock().unwrap().clone();
            ApiError::new(ErrorKind::Unavailable, format!("search isn't ready: {why}"))
        })
    }

    /// Search's state, for a server's `/health`, and whether it can serve.
    /// Qdrant gets [`QDRANT_HEALTH`] to answer.
    pub async fn health(&self) -> (bool, SearchHealth) {
        let qdrant = tokio::time::timeout(QDRANT_HEALTH, self.q.healthy())
            .await
            .unwrap_or_else(|_| {
                tracing::warn!("Qdrant took more than {QDRANT_HEALTH:?} to answer");
                false
            });
        let engine = self.engine.get();
        let ready = engine.is_some() && qdrant;
        let health = SearchHealth {
            ready,
            version: self.env_id.clone(),
            qdrant,
            leader: engine.is_some_and(|e| e.leader.load(std::sync::atomic::Ordering::Acquire)),
            describe_model: self.describe_model.clone(),
            query_describe_model: self.query_describe_model.clone(),
            error: engine
                .is_none()
                .then(|| self.waiting.lock().unwrap().clone()),
        };
        (ready, health)
    }
}

/// Search's OpenAPI document.
#[derive(utoipa::OpenApi)]
#[openapi(
    components(schemas(ErrorResponse)),
    paths(
        search_handler,
        resolve,
        get_declaration,
        flag_description,
        put_references,
        list_references,
        delete_reference
    )
)]
pub struct ApiDoc;

/// Search's routes, to serve next to others.
pub fn routes(search: Arc<Search>) -> Router {
    Router::new()
        .route("/search", post(search_handler))
        .route("/resolve", post(resolve))
        .route("/declarations/{name}", get(get_declaration))
        .route("/declarations/{name}/flags", post(flag_description))
        .route(
            "/references/{library}",
            put(put_references).get(list_references),
        )
        .route("/references/{library}/{id}", delete(delete_reference))
        .with_state(search)
}

/// Search's routes on their own, with a `/health` that is 503 while search
/// can't serve, and the API's 404s.
pub fn router(search: Arc<Search>) -> Router {
    let health = Router::new()
        .route("/health", get(health))
        .with_state(search.clone());
    routes(search)
        .merge(health)
        .fallback(|| async { ApiError::new(ErrorKind::NotFound, "no such endpoint") })
}

pub struct ApiError(Error);

impl ApiError {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        ApiError(Error::new(kind, message))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.0.kind.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry_after = self.0.kind.retry_after();
        let mut response = (status, Json(ErrorResponse { error: self.0 })).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, seconds.into());
        }
        response
    }
}

/// A JSON body whose rejections use the API's error shape.
pub struct Body<T>(T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(Body(v)),
            Err(r) => Err(ApiError::new(ErrorKind::BadRequest, r.body_text())),
        }
    }
}

impl Search {
    /// Fails unless `requested` names this search's index or snapshots.
    fn check_version(&self, engine: &Engine, requested: Option<&str>) -> Result<(), ApiError> {
        let snapshots = engine.snapshots.as_deref();
        check_version(&self.versions, engine.env_id(), snapshots, requested)
    }
}

/// Fails with `not_found` unless `requested`, through `versions`' aliases, is
/// the `index`'s version or the `snapshots`'. A request that names none gets
/// the index, whatever the default version.
fn check_version(
    versions: &Versions,
    index: &str,
    snapshots: Option<&str>,
    requested: Option<&str>,
) -> Result<(), ApiError> {
    let Some(requested) = requested else {
        return Ok(());
    };
    let version = versions.resolve(Some(requested));
    let covers = match snapshots {
        Some(s) if s != index => format!("{index}, and the snapshots of {s}"),
        _ => index.to_string(),
    };
    match version.as_deref() {
        Some(v) if v == index || Some(v) == snapshots => Ok(()),
        _ => Err(ApiError::new(
            ErrorKind::NotFound,
            format!(
                "no index for version {requested}: search covers {covers}. GET /health lists \
                 each pool with its toolchain and packages; on another, #check, #print and \
                 exact? find names"
            ),
        )),
    }
}

fn check_batch(n: usize) -> Result<(), ApiError> {
    if n > MAX_BATCH {
        return Err(ApiError::new(
            ErrorKind::BadRequest,
            format!("at most {MAX_BATCH} per request, got {n}"),
        ));
    }
    Ok(())
}

async fn health(State(search): State<Arc<Search>>) -> (StatusCode, Json<serde_json::Value>) {
    let (ready, health) = search.health().await;
    let mut body = json!(health);
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    body["status"] = if ready { "ok" } else { "unavailable" }.into();
    (status, Json(body))
}

fn unavailable(e: impl std::fmt::Display) -> ApiError {
    tracing::warn!("search backend failed: {e}");
    ApiError::new(
        ErrorKind::Unavailable,
        format!("search backend unavailable: {e}"),
    )
}

#[utoipa::path(
    post, path = "/search", operation_id = "search", tag = "search",
    summary = "Search declarations",
    description = "Finds declarations of the index's libraries (Mathlib, Physlib and CSLib in the \
        default one), and snapshot declarations and references when asked for, from a description, LaTeX, a Lean pattern or goal, or a partial or misspelled name. \
        At most 64 queries; each gets a result, in order. A 404 on a server without search.",
    request_body = SearchRequest,
    responses((status = 200, description = "A result per query, in order", body = SearchResponse), ApiErrors),
)]
async fn search_handler(
    State(search): State<Arc<Search>>,
    Body(mut req): Body<SearchRequest>,
) -> Result<Json<SearchResponse>, ApiError> {
    let engine = search.engine()?;
    search.check_version(engine, req.version.as_deref())?;
    check_batch(req.queries.len())?;
    for q in &mut req.queries {
        engine
            .check_filters(q)
            .map_err(|e| ApiError::new(ErrorKind::BadRequest, e))?;
    }
    let results = match engine.search_batch(&req.queries, Lanes::ALL).await {
        Ok(results) => results,
        Err(SearchError::BadRequest(m)) => return Err(ApiError::new(ErrorKind::BadRequest, m)),
        Err(SearchError::Unavailable(e)) => return Err(unavailable(e)),
    };
    let version = engine.env_id().to_string();
    Ok(Json(SearchResponse { version, results }))
}

#[utoipa::path(
    post, path = "/resolve", operation_id = "resolve", tag = "search",
    summary = "Check names exist",
    description = "Whether each name exists, with close names for one that doesn't: the \
        bundle's names, and with `snapshots` those of the snapshots it reaches in the scope, \
        as a query's `snapshots` does.",
    request_body = ResolveRequest,
    responses((status = 200, description = "A resolution per name, in order", body = ResolveResponse), ApiErrors),
)]
async fn resolve(
    State(search): State<Arc<Search>>,
    Body(req): Body<ResolveRequest>,
) -> Result<Json<ResolveResponse>, ApiError> {
    let engine = search.engine()?;
    search.check_version(engine, req.version.as_deref())?;
    check_batch(req.names.len())?;
    let mut filters = pisa_protocol::search::Query {
        snapshots: req.snapshots.clone(),
        ..Default::default()
    };
    engine
        .check_filters(&mut filters)
        .map_err(|e| ApiError::new(ErrorKind::BadRequest, e))?;
    let results = match engine.resolve(&req.names, &req.snapshots).await {
        Ok(results) => results,
        Err(SearchError::BadRequest(m)) => return Err(ApiError::new(ErrorKind::BadRequest, m)),
        Err(SearchError::Unavailable(e)) => return Err(unavailable(e)),
    };
    let version = engine.env_id().to_string();
    Ok(Json(ResolveResponse { version, results }))
}

/// `GET /declarations/{name}`'s query.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct GetDeclarationQuery {
    /// A snapshot module to look in first.
    module: Option<String>,
    /// A version, or an alias of one: the index's, or its snapshots'. Any
    /// other is a 404.
    version: Option<String>,
}

#[utoipa::path(
    get, path = "/declarations/{name}", operation_id = "getDeclaration", tag = "search",
    summary = "A declaration's details",
    description = "Its signature, description, flags, dependencies and users: a snapshot's \
        declaration with a snapshot hit's `module`, else the bundle's.",
    params(("name" = String, Path, description = "The full name"), GetDeclarationQuery),
    responses((status = 200, description = "The declaration", body = GetDeclarationResponse), ApiErrors),
)]
async fn get_declaration(
    State(search): State<Arc<Search>>,
    Path(name): Path<String>,
    Query(q): Query<GetDeclarationQuery>,
) -> Result<Json<GetDeclarationResponse>, ApiError> {
    let engine = search.engine()?;
    search.check_version(engine, q.version.as_deref())?;
    match engine
        .detail(&name, q.module.as_deref())
        .await
        .map_err(unavailable)?
    {
        Some(declaration) => Ok(Json(GetDeclarationResponse {
            version: engine.env_id().to_string(),
            declaration,
        })),
        None => Err(unknown_declaration(engine, &name).await),
    }
}

/// A 404 for `name`, with the closest existing name.
async fn unknown_declaration(engine: &Engine, name: &str) -> ApiError {
    let r = match engine
        .resolve(&[name.to_string()], &SnapshotScope::None)
        .await
    {
        Ok(r) => r,
        Err(e) => return unavailable(e),
    };
    let hint = r
        .first()
        .and_then(|r| r.suggestions.first())
        .map(|s| format!("; did you mean {}?", s.name));
    ApiError::new(
        ErrorKind::NotFound,
        format!("unknown declaration {name}{}", hint.unwrap_or_default()),
    )
}

#[utoipa::path(
    post, path = "/declarations/{name}/flags", operation_id = "flagDescription", tag = "search",
    summary = "Flag a declaration's description",
    description = "Says its description is wrong, e.g. that it leaves out a hypothesis. Hits \
        count the flags on their description in `flags.description_flags`, and a description \
        written again starts with none. The declaration is found as `GET /declarations/{name}` \
        finds it; one without a description is a 404. A flag ignores `Pisa-Scope`: it carries \
        no scope, so it is shared across scopes and counted in every client's hits. The scope \
        bounds only the snapshot module `module` may name. Each request adds a flag; nothing \
        records who made it.",
    params(("name" = String, Path, description = "The full name"), GetDeclarationQuery),
    request_body = FlagDescriptionRequest,
    responses((status = 200, description = "The flags on the description", body = FlagDescriptionResponse), ApiErrors),
)]
async fn flag_description(
    State(search): State<Arc<Search>>,
    Path(name): Path<String>,
    Query(q): Query<GetDeclarationQuery>,
    Body(req): Body<FlagDescriptionRequest>,
) -> Result<Json<FlagDescriptionResponse>, ApiError> {
    let engine = search.engine()?;
    search.check_version(engine, q.version.as_deref())?;
    let reason = req.reason.trim();
    if reason.is_empty() || reason.chars().count() > MAX_REASON {
        return Err(ApiError::new(
            ErrorKind::BadRequest,
            format!("a reason is 1 to {MAX_REASON} characters"),
        ));
    }
    let Some(flags) = &engine.description_flags else {
        return Err(ApiError::new(
            ErrorKind::Unavailable,
            "this server keeps no description flags",
        ));
    };
    let detail = engine
        .detail(&name, q.module.as_deref())
        .await
        .map_err(unavailable)?;
    let Some(detail) = detail else {
        return Err(unknown_declaration(engine, &name).await);
    };
    let Some(d) = detail.description else {
        return Err(ApiError::new(
            ErrorKind::NotFound,
            format!("{name} has no description; its summary, if any, is its docstring"),
        ));
    };
    let key = (
        name,
        description_hash(&d.title, &d.text, d.latex.as_deref()),
    );
    flags
        .add(&key.0, &key.1, reason)
        .await
        .map_err(|e| ApiError(e.into()))?;
    let counts = flags
        .counts(std::slice::from_ref(&key))
        .await
        .map_err(|e| ApiError(e.into()))?;
    Ok(Json(FlagDescriptionResponse {
        version: engine.env_id().to_string(),
        description_flags: counts.get(&key).copied().unwrap_or(0),
    }))
}

/// Fails within a scope: references are everyone's, so only a request that
/// no scope bounds changes them.
fn outside_scopes() -> Result<(), ApiError> {
    if pisa_db::scope::current().is_empty() {
        return Ok(());
    }
    Err(ApiError::new(
        ErrorKind::Forbidden,
        "references are changed outside any scope: send no Pisa-Scope",
    ))
}

#[utoipa::path(
    put, path = "/references/{library}", operation_id = "putReferences", tag = "search",
    summary = "Keep references",
    description = "Keeps what search finds that pisa hasn't compiled, such as a registry's \
        entries: each reference in place of the one of its `id` in the library, embedded and \
        indexed, for the queries that ask for `references`. At most 64, each with an `id`, a \
        `rev` and a `title`. The library is the \
        references' own: a library of declarations is a 400. pisa checks nothing about a \
        reference: it is its pusher's word. References are everyone's, in every scope, so a \
        request within a scope changes none: a 403.",
    params(("library" = String, Path, description = "The references' library, e.g. `palomar`")),
    request_body = PutReferencesRequest,
    responses(
        (status = 204, description = "Kept and indexed"),
        (status = 403, description = "`forbidden`: the request has a scope", body = ErrorResponse),
        ApiErrors,
    ),
)]
async fn put_references(
    State(search): State<Arc<Search>>,
    Path(library): Path<String>,
    Body(req): Body<PutReferencesRequest>,
) -> Result<StatusCode, ApiError> {
    outside_scopes()?;
    let engine = search.engine()?;
    check_batch(req.references.len())?;
    let mut compiled = (engine.manifest.libraries.keys().map(String::as_str))
        .chain(std::iter::once(SNAPSHOT_LIBRARY));
    if compiled.any(|l| l.eq_ignore_ascii_case(&library)) {
        return Err(ApiError::new(
            ErrorKind::BadRequest,
            format!("{library} is a library of declarations: references need one of their own"),
        ));
    }
    let blank = |r: &&pisa_protocol::search::Reference| {
        [&r.id, &r.rev, &r.title]
            .iter()
            .any(|f| f.trim().is_empty())
    };
    if let Some(r) = req.references.iter().find(blank) {
        return Err(ApiError::new(
            ErrorKind::BadRequest,
            format!(
                "a reference needs an id, a rev and a title; got id {:?}, rev {:?}, title {:?}",
                r.id, r.rev, r.title
            ),
        ));
    }
    // An id is a path segment where it is deleted, and no URL keeps these.
    if let Some(r) = (req.references.iter()).find(|r| matches!(r.id.as_str(), "." | "..")) {
        return Err(ApiError::new(
            ErrorKind::BadRequest,
            format!("a reference's id can't be {:?}", r.id),
        ));
    }
    references::put(engine, &library, req.references)
        .await
        .map_err(unavailable)?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get, path = "/references/{library}", operation_id = "listReferences", tag = "search",
    summary = "A library's references",
    description = "The `id` and `rev` of each reference kept for the library, by `id`, for \
        whoever pushes them to compare with what it has. None for a library that has none.",
    params(("library" = String, Path, description = "The references' library")),
    responses((status = 200, description = "The references", body = ReferencesResponse), ApiErrors),
)]
async fn list_references(
    State(search): State<Arc<Search>>,
    Path(library): Path<String>,
) -> Result<Json<ReferencesResponse>, ApiError> {
    let engine = search.engine()?;
    let references = references::list(engine, &library)
        .await
        .map_err(unavailable)?;
    Ok(Json(ReferencesResponse { references }))
}

#[utoipa::path(
    delete, path = "/references/{library}/{id}", operation_id = "deleteReference", tag = "search",
    summary = "Forget a reference",
    description = "Search finds it no more. One that isn't kept is gone already. A 403 within \
        a scope, as for `PUT /references/{library}`.",
    params(
        ("library" = String, Path, description = "The references' library"),
        ("id" = String, Path, description = "The reference's `id`"),
    ),
    responses(
        (status = 204, description = "Gone"),
        (status = 403, description = "`forbidden`: the request has a scope", body = ErrorResponse),
        ApiErrors,
    ),
)]
async fn delete_reference(
    State(search): State<Arc<Search>>,
    Path((library, id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    outside_scopes()?;
    let engine = search.engine()?;
    references::delete(engine, &library, &id)
        .await
        .map_err(unavailable)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn a_request_names_the_index_or_the_snapshots_version() {
        let versions = Versions {
            default: Some("pool".into()),
            aliases: HashMap::from([
                ("latest".into(), "index".into()),
                ("snaps".into(), "snapshots".into()),
            ]),
        };
        let check = |requested| check_version(&versions, "index", Some("snapshots"), requested);
        // No version is whatever the server has, the default pool's or not.
        for ok in [
            None,
            Some("index"),
            Some("snapshots"),
            Some("latest"),
            Some("snaps"),
        ] {
            assert!(check(ok).is_ok(), "{ok:?}");
        }
        for other in ["other", "pool"] {
            let ApiError(e) = check(Some(other)).unwrap_err();
            assert_eq!(e.kind, ErrorKind::NotFound);
            assert!(
                e.message.starts_with(&format!(
                    "no index for version {other}: search covers index, and the snapshots of \
                     snapshots. GET /health"
                )),
                "{}",
                e.message
            );
        }
        // Without snapshots, only the index's.
        assert!(check_version(&versions, "index", None, Some("snapshots")).is_err());
    }
}
